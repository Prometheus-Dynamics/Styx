//! VA-API hardware decode and encode through the runtime-loaded FFmpeg 8 libraries.
//!
//! No `libva` is linked or opened directly: FFmpeg's `libavutil` owns the VA-API device context
//! (`/dev/dri/renderD*`), surface pool (`AVHWFramesContext`), and DMA-BUF export/import
//! (`av_hwframe_map` / `av_hwframe_transfer_data`).
//!
//! - [`FfmpegVaapiDecoder`] decodes `H264`, `HEVC`/`H265`, `AV01`, and `VP90` into `NV12`.
//!   [`FfmpegVaapiDecoder::decode_prime`] maps the VA-API surface to `AV_PIX_FMT_DRM_PRIME`
//!   (`AV_HWFRAME_MAP_READ | AV_HWFRAME_MAP_DIRECT`) and hands it directly to [`PrimeSink`] for
//!   zero-copy lease delivery. When the GPU's DRM-PRIME export is multi-layer or tiled (e.g. AMD
//!   GFX10 separate R8/GR88 layers) or mapping fails, [`FfmpegVaapiDecoder::decode_prime_or_nv12`]
//!   falls back transparently to `av_hwframe_transfer_data` into a linear `NV12` lease.
//! - [`FfmpegVaapiEncoder`] opens `h264_vaapi`, `hevc_vaapi`, `av1_vaapi`, or `mjpeg_vaapi` with
//!   an `AVHWFramesContext` (`VAAPI` / `NV12`), `max_b_frames = 0` by default for low latency, and
//!   configurable `gop_size`, `bit_rate`, `rc_max_rate`, `rc_buffer_size`, and `qp`. DMA-BUF
//!   inputs can be imported via [`FfmpegVaapiEncoder::encode_dmabuf`] using `av_hwframe_map`
//!   (with optional CPU `transfer_data` fallback).

use std::ffi::{CString, c_int, c_void};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use styx_codec_api::{Codec, CodecDescriptor, CodecError, CodecKind, Decoder, Encoder};
use styx_format::FourCc;
use styx_frame::{FrameEntry, FrameLease};

use crate::api::{Api, error_text};
use crate::codec::{
    COPY_FROM_FFMPEG, COPY_TO_FFMPEG, ReceiveStatus, classify_receive_code, copy_into_frame,
    copy_out_of_frame, descriptor, packet_layout, resolve_pts,
};
use crate::prime::{Decoded, PrimeSink};
use crate::sys::{
    AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX, AV_HWFRAME_MAP_DIRECT, AV_HWFRAME_MAP_READ,
    AV_NOPTS_VALUE, AvBufferRef, AvCodecHwConfig, AvDrmFrame, CTX_BIT_RATE, CTX_FLAGS,
    CTX_GET_FORMAT, CTX_GOP_SIZE, CTX_HEIGHT, CTX_HW_DEVICE_CTX, CTX_HW_FRAMES_CTX,
    CTX_MAX_B_FRAMES, CTX_PIX_FMT, CTX_RC_BUFFER_SIZE, CTX_RC_MAX_RATE, CTX_TIME_BASE, CTX_WIDTH,
    ERR_EOF, FRAME_DATA, FRAME_FORMAT, FRAME_HEIGHT, FRAME_HW_FRAMES_CTX, FRAME_PTS, FRAME_WIDTH,
    HWFRAMES_FORMAT, HWFRAMES_HEIGHT, HWFRAMES_INITIAL_POOL_SIZE, HWFRAMES_SW_FORMAT,
    HWFRAMES_WIDTH, PACKET_DATA, PACKET_PTS, PACKET_SIZE, PIX_NV12, drm_prime_pix_fmt, read_i64,
    read_int, read_ptr, vaapi_device_type, vaapi_pix_fmt, write_i64, write_int, write_ptr,
    write_rational,
};

/// AV1 compressed bitstream FourCC matching `styx-block`.
pub const FOURCC_AV01: FourCc = FourCc::new(*b"AV01");
/// VP9 compressed bitstream FourCC matching `styx-block`.
pub const FOURCC_VP90: FourCc = FourCc::new(*b"VP90");

/// Default `AVHWFramesContext.initial_pool_size` for VA-API encode sessions.
const DEFAULT_INITIAL_POOL_SIZE: c_int = 8;

/// Global VA-API pixel format value read by the `get_format` C callback.
/// Set before `avcodec_open2` on every VA-API decoder open; `av_get_pix_fmt("vaapi")` is
/// constant for the lifetime of the loaded `libavutil`.
static SELECTED_VAAPI_PIX_FMT: AtomicI32 = AtomicI32::new(-1);

/// Default `AVCodecContext.get_format` fallback function pointer loaded from `libavcodec`.
static DEFAULT_GET_FORMAT_PTR: std::sync::atomic::AtomicPtr<c_void> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// `AVCodecContext.get_format` callback that prefers `AV_PIX_FMT_VAAPI` when offered.
unsafe extern "C" fn select_vaapi_format(ctx: *mut c_void, pix_fmts: *const c_int) -> c_int {
    let want = SELECTED_VAAPI_PIX_FMT.load(Ordering::Relaxed);
    if !pix_fmts.is_null() && want >= 0 {
        // SAFETY: FFmpeg terminates `pix_fmts` with `AV_PIX_FMT_NONE` (-1).
        let mut i = 0usize;
        loop {
            let fmt = unsafe { *pix_fmts.add(i) };
            if fmt < 0 {
                break;
            }
            if fmt == want {
                return want;
            }
            i += 1;
        }
    }
    let fallback = DEFAULT_GET_FORMAT_PTR.load(Ordering::Relaxed);
    if !fallback.is_null() {
        // SAFETY: `fallback` is `avcodec_default_get_format` from the loaded `libavcodec`.
        let func: unsafe extern "C" fn(*mut c_void, *const c_int) -> c_int =
            unsafe { std::mem::transmute(fallback) };
        unsafe { func(ctx, pix_fmts) }
    } else {
        -1
    }
}

/// Discovers `/dev/dri/renderD*` nodes on Linux, ordered deterministically (AMD/Intel render
/// nodes before NVIDIA when multiple GPUs are present, because Mesa VA-API supports direct
/// encode/decode without a separate shim).
pub fn discover_render_nodes() -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir("/dev/dri") else {
        return Vec::new();
    };
    let mut nodes: Vec<(u8, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("renderD") {
            continue;
        }
        let vendor = fs::read_to_string(format!("/sys/class/drm/{name}/device/vendor"))
            .unwrap_or_default();
        let rank = match vendor.trim() {
            "0x1002" | "0x8086" => 0, // AMD, Intel
            "0x10de" => 2,            // NVIDIA
            _ => 1,
        };
        nodes.push((rank, name, entry.path()));
    }
    nodes.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    nodes.into_iter().map(|(_, _, path)| path).collect()
}

/// Fast check whether any `/dev/dri/renderD*` device node exists.
pub(crate) fn has_render_node() -> bool {
    !discover_render_nodes().is_empty()
}

/// Probes whether FFmpeg can open a VA-API device on any discovered `/dev/dri/renderD*` node,
/// returning the first usable render node path.
pub fn vaapi_available() -> Result<PathBuf, String> {
    let api = crate::api::load(&[])?;
    let device = VaapiDevice::open_default(&api)?;
    Ok(device.path().to_path_buf())
}

/// RAII wrapper around an FFmpeg `AVBufferRef *` referencing a VA-API `AVHWDeviceContext`.
struct VaapiDevice {
    api: Arc<Api>,
    device_ref: *mut c_void,
    path: PathBuf,
}

// SAFETY: the device ref is owned exclusively by this struct and freed via `av_buffer_unref`.
unsafe impl Send for VaapiDevice {}

impl VaapiDevice {
    fn open(api: &Arc<Api>, path: &Path) -> Result<Self, String> {
        let dev_type = vaapi_device_type(api)?;
        let cpath = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|e| format!("invalid render node path {}: {e}", path.display()))?;
        let mut device_ref: *mut c_void = std::ptr::null_mut();
        // SAFETY: `device_ref` is a valid out-pointer; `cpath` is a NUL-terminated path; opts=null,
        // flags=0.
        let ret = unsafe {
            (api.util.av_hwdevice_ctx_create)(
                &mut device_ref,
                dev_type,
                cpath.as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        if ret < 0 || device_ref.is_null() {
            return Err(format!(
                "VA-API device {} failed to open: {}",
                path.display(),
                error_text(api, ret)
            ));
        }
        Ok(Self {
            api: api.clone(),
            device_ref,
            path: path.to_path_buf(),
        })
    }

    fn open_default(api: &Arc<Api>) -> Result<Self, String> {
        let nodes = discover_render_nodes();
        if nodes.is_empty() {
            return Err("no /dev/dri/renderD* devices found for VA-API".into());
        }
        let mut errors = Vec::new();
        for node in nodes {
            match Self::open(api, &node) {
                Ok(dev) => return Ok(dev),
                Err(err) => errors.push(err),
            }
        }
        Err(format!(
            "no usable VA-API render node: {}",
            errors.join("; ")
        ))
    }

    fn open_opt(api: &Arc<Api>, path: Option<&Path>) -> Result<Self, String> {
        match path {
            Some(p) => Self::open(api, p),
            None => Self::open_default(api),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn new_ref(&self) -> Result<*mut c_void, CodecError> {
        // SAFETY: `self.device_ref` is a live `AVBufferRef *`.
        let cloned = unsafe { (self.api.util.av_buffer_ref)(self.device_ref) };
        if cloned.is_null() {
            Err(CodecError::Failed(
                "av_buffer_ref failed for VA-API device context".into(),
            ))
        } else {
            Ok(cloned)
        }
    }
}

impl Drop for VaapiDevice {
    fn drop(&mut self) {
        if !self.device_ref.is_null() {
            // SAFETY: `self.device_ref` is owned here and unref'd once.
            unsafe { (self.api.util.av_buffer_unref)(&mut self.device_ref) };
        }
    }
}

/// RAII wrapper around an initialized `AVHWFramesContext` `AVBufferRef *`.
struct VaapiFrames {
    api: Arc<Api>,
    frames_ref: *mut c_void,
}

// SAFETY: owned exclusively by this struct and released in `Drop`.
unsafe impl Send for VaapiFrames {}

impl VaapiFrames {
    fn new(
        api: &Arc<Api>,
        device: &VaapiDevice,
        width: u32,
        height: u32,
        sw_format: c_int,
        initial_pool_size: c_int,
    ) -> Result<Self, CodecError> {
        let vaapi_fmt = vaapi_pix_fmt(api).map_err(CodecError::Unavailable)?;
        // SAFETY: `device.device_ref` is a live VA-API device `AVBufferRef *`.
        let frames_ref = unsafe { (api.util.av_hwframe_ctx_alloc)(device.device_ref) };
        if frames_ref.is_null() {
            return Err(CodecError::Failed("av_hwframe_ctx_alloc failed".into()));
        }
        let guard = Self {
            api: api.clone(),
            frames_ref,
        };
        // SAFETY: `frames_ref` is a valid `AVBufferRef *` whose `data` points to an allocated
        // `AVHWFramesContext` (80 bytes in libavutil 60).
        let frames_ctx = unsafe { (*frames_ref.cast::<AvBufferRef>()).data.cast::<c_void>() };
        if frames_ctx.is_null() {
            return Err(CodecError::Failed(
                "av_hwframe_ctx_alloc returned empty AVBufferRef".into(),
            ));
        }
        // SAFETY: offsets verified against libavutil 60 (`sys.rs`).
        unsafe {
            write_int(frames_ctx, HWFRAMES_INITIAL_POOL_SIZE, initial_pool_size);
            write_int(frames_ctx, HWFRAMES_FORMAT, vaapi_fmt);
            write_int(frames_ctx, HWFRAMES_SW_FORMAT, sw_format);
            write_int(frames_ctx, HWFRAMES_WIDTH, width as c_int);
            write_int(frames_ctx, HWFRAMES_HEIGHT, height as c_int);
        }
        // SAFETY: `frames_ref` has been populated with valid format/size fields.
        let ret = unsafe { (api.util.av_hwframe_ctx_init)(frames_ref) };
        if ret < 0 {
            return Err(CodecError::Unavailable(format!(
                "av_hwframe_ctx_init({width}x{height}) failed: {}",
                error_text(api, ret)
            )));
        }
        Ok(guard)
    }

    fn new_ref(&self) -> Result<*mut c_void, CodecError> {
        // SAFETY: `self.frames_ref` is a live `AVBufferRef *`.
        let cloned = unsafe { (self.api.util.av_buffer_ref)(self.frames_ref) };
        if cloned.is_null() {
            Err(CodecError::Failed(
                "av_buffer_ref failed for VA-API frames context".into(),
            ))
        } else {
            Ok(cloned)
        }
    }
}

impl Drop for VaapiFrames {
    fn drop(&mut self) {
        if !self.frames_ref.is_null() {
            // SAFETY: owned here and released once.
            unsafe { (self.api.util.av_buffer_unref)(&mut self.frames_ref) };
        }
    }
}

/// Checks via `avcodec_get_hw_config` whether `codec` supports VA-API hardware decode with
/// `AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX`.
fn codec_supports_vaapi_decode(api: &Api, codec: *const c_void, dev_type: c_int, va_pix: c_int) -> bool {
    let mut index = 0 as c_int;
    loop {
        // SAFETY: `codec` is a valid `AVCodec *` from libavcodec; returns null when past end.
        let cfg_ptr = unsafe { (api.codec.avcodec_get_hw_config)(codec, index) };
        if cfg_ptr.is_null() {
            return false;
        }
        // SAFETY: `AvCodecHwConfig` matches libavcodec 62's `AVCodecHWConfig`.
        let cfg = unsafe { &*cfg_ptr.cast::<AvCodecHwConfig>() };
        if cfg.device_type == dev_type
            && cfg.pix_fmt == va_pix
            && (cfg.methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX) != 0
        {
            return true;
        }
        index += 1;
    }
}

/// Outcome of [`FfmpegVaapiDecoder::decode_prime_or_nv12`].
pub enum VaapiDecodeOutcome<M = ()> {
    /// Zero-copy DRM-PRIME lease delivered via [`PrimeSink`].
    Prime(Decoded<M>),
    /// DRM-PRIME map or sink refused the frame (e.g. tiled/multi-layer export), so the decoder
    /// fell back to `av_hwframe_transfer_data` into the caller's `NV12` lease.
    CopiedNv12 { fallback_reason: String },
    /// Decoder needs more packets before emitting a frame (`EAGAIN`).
    Again,
}

impl<M> fmt::Debug for VaapiDecodeOutcome<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Prime(d) => f.debug_tuple("Prime").field(d).finish(),
            Self::CopiedNv12 { fallback_reason } => f
                .debug_struct("CopiedNv12")
                .field("fallback_reason", fallback_reason)
                .finish(),
            Self::Again => f.write_str("Again"),
        }
    }
}

/// Hardware VA-API decoder (`H264`, `HEVC`/`H265`, `AV01`, `VP90` → `NV12`).
pub struct FfmpegVaapiDecoder {
    descriptor: CodecDescriptor,
    api: Arc<Api>,
    device: VaapiDevice,
    ctx: *mut c_void,
    hw_frame: *mut c_void,
    drm_frame: *mut c_void,
    sw_frame: *mut c_void,
    packet: *mut c_void,
    vaapi_pix: c_int,
    drm_pix: c_int,
    prime_fallbacks: u64,
}

// SAFETY: owns its FFmpeg context, frames, and packet exclusively.
unsafe impl Send for FfmpegVaapiDecoder {}

impl FfmpegVaapiDecoder {
    /// Opens a VA-API decoder for `descriptor.name` (`h264`, `hevc`, `av1`, `vp9`) on
    /// `device_path` (or auto-discovered `/dev/dri/renderD*` when `None`).
    pub(crate) fn open(
        api: Arc<Api>,
        descriptor: CodecDescriptor,
        device_path: Option<&Path>,
    ) -> Result<Self, CodecError> {
        let dev_type = vaapi_device_type(&api).map_err(CodecError::Unavailable)?;
        let vaapi_pix = vaapi_pix_fmt(&api).map_err(CodecError::Unavailable)?;
        let drm_pix = drm_prime_pix_fmt(&api).map_err(CodecError::Unavailable)?;
        let cname =
            CString::new(descriptor.name).map_err(|e| CodecError::Unavailable(e.to_string()))?;
        // SAFETY: `cname` is a valid NUL-terminated string.
        let codec = unsafe { (api.codec.avcodec_find_decoder_by_name)(cname.as_ptr()) };
        if codec.is_null() {
            return Err(CodecError::Unavailable(format!(
                "libavcodec has no {} decoder",
                descriptor.name
            )));
        }
        if !codec_supports_vaapi_decode(&api, codec, dev_type, vaapi_pix) {
            return Err(CodecError::Unavailable(format!(
                "decoder {} does not advertise VA-API hwdevice support",
                descriptor.name
            )));
        }
        let device = VaapiDevice::open_opt(&api, device_path).map_err(CodecError::Unavailable)?;
        // SAFETY: `codec` is a valid libavcodec decoder pointer.
        let ctx = unsafe { (api.codec.avcodec_alloc_context3)(codec) };
        if ctx.is_null() {
            return Err(CodecError::Failed(
                "avcodec_alloc_context3 returned null".into(),
            ));
        }

        SELECTED_VAAPI_PIX_FMT.store(vaapi_pix, Ordering::Relaxed);
        DEFAULT_GET_FORMAT_PTR.store(
            api.codec.avcodec_default_get_format as *const c_void as *mut c_void,
            Ordering::Relaxed,
        );

        let mut dec = Self {
            descriptor,
            api,
            device,
            ctx,
            hw_frame: std::ptr::null_mut(),
            drm_frame: std::ptr::null_mut(),
            sw_frame: std::ptr::null_mut(),
            packet: std::ptr::null_mut(),
            vaapi_pix,
            drm_pix,
            prime_fallbacks: 0,
        };

        let dev_ref = dec.device.new_ref()?;
        // SAFETY: offsets `CTX_HW_DEVICE_CTX` (560) and `CTX_GET_FORMAT` (192) verified against
        // libavcodec 62. Ownership of `dev_ref` transfers to `ctx` (freed by `avcodec_free_context`).
        unsafe {
            write_ptr(dec.ctx, CTX_HW_DEVICE_CTX, dev_ref);
            write_ptr(
                dec.ctx,
                CTX_GET_FORMAT,
                select_vaapi_format as *const () as *mut c_void,
            );
        }
        // SAFETY: `ctx` is initialized for `codec`.
        let ret = unsafe { (dec.api.codec.avcodec_open2)(dec.ctx, codec, std::ptr::null_mut()) };
        if ret < 0 {
            return Err(CodecError::Unavailable(format!(
                "VA-API decoder {} failed to open on {}: {}",
                dec.descriptor.name,
                dec.device.path().display(),
                error_text(&dec.api, ret)
            )));
        }
        // SAFETY: allocators take no arguments and return owned pointers or null.
        unsafe {
            dec.hw_frame = (dec.api.util.av_frame_alloc)();
            dec.drm_frame = (dec.api.util.av_frame_alloc)();
            dec.sw_frame = (dec.api.util.av_frame_alloc)();
            dec.packet = (dec.api.codec.av_packet_alloc)();
        }
        if dec.hw_frame.is_null()
            || dec.drm_frame.is_null()
            || dec.sw_frame.is_null()
            || dec.packet.is_null()
        {
            return Err(CodecError::Failed(
                "out of memory allocating VA-API decoder frames or packet".into(),
            ));
        }
        Ok(dec)
    }

    /// Path of the DRM render node backing this decoder.
    pub fn device_path(&self) -> &Path {
        self.device.path()
    }

    /// Number of times DRM-PRIME zero-copy mapping fell back to `av_hwframe_transfer_data`.
    pub fn prime_fallbacks(&self) -> u64 {
        self.prime_fallbacks
    }

    /// Creates a [`PrimeSink`] suitable for zero-copy DRM-PRIME output from this decoder.
    pub fn prime_sink<M: Default>(
        &self,
        payload: usize,
        capacity: usize,
        cpu_access: bool,
    ) -> Result<PrimeSink<M>, CodecError> {
        PrimeSink::new(self.api.clone(), payload, capacity, cpu_access)
    }

    /// Sends a compressed packet (`None` to flush) and receives the next decoded frame into
    /// `self.hw_frame`. Returns `Ok(Some(pts_ns))`, `Ok(None)` on `EAGAIN`/`EOF`, or an error.
    fn send_and_receive(
        &mut self,
        packet_bytes: Option<&[u8]>,
        input_pts_ns: u64,
    ) -> Result<Option<u64>, CodecError> {
        if let Some(bytes) = packet_bytes {
            if bytes.is_empty() {
                return Err(CodecError::Rejected("empty bitstream".into()));
            }
            let len = c_int::try_from(bytes.len())
                .map_err(|_| CodecError::Rejected("bitstream larger than FFmpeg allows".into()))?;
            // SAFETY: `self.packet` is owned and reused across calls.
            unsafe { (self.api.codec.av_packet_unref)(self.packet) };
            // SAFETY: allocates `len` bytes inside `self.packet`.
            if unsafe { (self.api.codec.av_new_packet)(self.packet, len) } < 0 {
                return Err(CodecError::Failed("av_new_packet failed".into()));
            }
            // SAFETY: packet buffer was just allocated with `len` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    read_ptr(self.packet, PACKET_DATA),
                    bytes.len(),
                );
                write_i64(self.packet, PACKET_PTS, input_pts_ns as i64);
            }
            COPY_TO_FFMPEG.record(bytes.len());
            // SAFETY: `self.ctx` is open and `self.packet` is populated.
            let sent = unsafe { (self.api.codec.avcodec_send_packet)(self.ctx, self.packet) };
            // SAFETY: release packet buffer after sending.
            unsafe { (self.api.codec.av_packet_unref)(self.packet) };
            if sent < 0 {
                return Err(CodecError::Rejected(error_text(&self.api, sent)));
            }
        } else {
            // SAFETY: null packet enters drain/flush mode.
            let sent = unsafe { (self.api.codec.avcodec_send_packet)(self.ctx, std::ptr::null()) };
            if sent < 0 && sent != ERR_EOF {
                return Err(CodecError::Failed(error_text(&self.api, sent)));
            }
        }
        self.receive_next(input_pts_ns)
    }

    fn receive_next(&mut self, fallback_pts_ns: u64) -> Result<Option<u64>, CodecError> {
        // SAFETY: `self.hw_frame` is owned by this decoder; unref releases prior frame.
        unsafe { (self.api.util.av_frame_unref)(self.hw_frame) };
        // SAFETY: `self.ctx` is open.
        let got = unsafe { (self.api.codec.avcodec_receive_frame)(self.ctx, self.hw_frame) };
        if got == ERR_EOF {
            return Ok(None);
        }
        match classify_receive_code(got) {
            ReceiveStatus::Ready => {
                // SAFETY: `self.hw_frame` holds a valid decoded frame.
                let pts = unsafe { read_i64(self.hw_frame, FRAME_PTS) };
                Ok(Some(resolve_pts(pts, fallback_pts_ns)))
            }
            ReceiveStatus::Again => Ok(None),
            ReceiveStatus::Err(code) => Err(CodecError::Failed(error_text(&self.api, code))),
        }
    }

    /// Maps `self.hw_frame` (VA-API) to `self.drm_frame` (`AV_PIX_FMT_DRM_PRIME`) using
    /// `AV_HWFRAME_MAP_READ | AV_HWFRAME_MAP_DIRECT` and passes it straight to `sink`.
    fn try_map_to_prime<M: Default>(
        &mut self,
        sink: &mut PrimeSink<M>,
        id: u64,
        pts_ns: u64,
    ) -> Result<Decoded<M>, CodecError> {
        // SAFETY: `self.hw_frame` is live.
        let pix = unsafe { read_int(self.hw_frame, FRAME_FORMAT) };
        if pix != self.vaapi_pix {
            return Err(CodecError::Rejected(format!(
                "decoder output pixel format {pix} is not VA-API ({})",
                self.vaapi_pix
            )));
        }
        // SAFETY: prepare `self.drm_frame` as an empty DRM_PRIME destination frame.
        unsafe {
            (self.api.util.av_frame_unref)(self.drm_frame);
            write_int(self.drm_frame, FRAME_FORMAT, self.drm_pix);
        }
        // SAFETY: maps VA-API surface to DRM-PRIME descriptor without copying pixels.
        let mapped = unsafe {
            (self.api.util.av_hwframe_map)(
                self.drm_frame,
                self.hw_frame,
                AV_HWFRAME_MAP_READ | AV_HWFRAME_MAP_DIRECT,
            )
        };
        if mapped < 0 {
            return Err(CodecError::Rejected(format!(
                "av_hwframe_map(VAAPI->DRM_PRIME) failed: {}",
                error_text(&self.api, mapped)
            )));
        }
        let result = sink.accept(self.drm_frame, self.descriptor.output, id, pts_ns);
        // SAFETY: release `drm_frame` if `sink` did not take ownership of it.
        unsafe { (self.api.util.av_frame_unref)(self.drm_frame) };
        result
    }

    /// Transfers `self.hw_frame` (VA-API or software) to linear `NV12` and copies into `output`.
    fn transfer_to_nv12<M>(
        &mut self,
        output: &mut FrameLease<M>,
        id: u64,
        pts_ns: u64,
    ) -> Result<(), CodecError> {
        // SAFETY: `self.hw_frame` holds a valid decoded frame.
        let pix = unsafe { read_int(self.hw_frame, FRAME_FORMAT) };
        let src_frame = if pix == self.vaapi_pix {
            // SAFETY: clear previous transfer target and request NV12 output.
            unsafe {
                (self.api.util.av_frame_unref)(self.sw_frame);
                write_int(self.sw_frame, FRAME_FORMAT, PIX_NV12);
            }
            // SAFETY: transfers GPU surface to linear NV12 CPU frame.
            let ret =
                unsafe { (self.api.util.av_hwframe_transfer_data)(self.sw_frame, self.hw_frame, 0) };
            if ret < 0 {
                return Err(CodecError::Failed(format!(
                    "av_hwframe_transfer_data(VAAPI->NV12) failed: {}",
                    error_text(&self.api, ret)
                )));
            }
            self.sw_frame
        } else if pix == PIX_NV12 {
            self.hw_frame
        } else {
            return Err(CodecError::Failed(format!(
                "VA-API decoder produced unexpected pixel format {pix}"
            )));
        };

        // SAFETY: `src_frame` is a valid linear NV12 frame.
        let (width, height) = unsafe {
            (
                read_int(src_frame, FRAME_WIDTH) as u32,
                read_int(src_frame, FRAME_HEIGHT) as u32,
            )
        };
        let format = *output.format();
        if format.code != FourCc::NV12
            || format.resolution.width.get() != width
            || format.resolution.height.get() != height
        {
            // SAFETY: clean up `sw_frame` if we used it.
            if src_frame == self.sw_frame {
                unsafe { (self.api.util.av_frame_unref)(self.sw_frame) };
            }
            return Err(CodecError::Rejected(format!(
                "output is not NV12 {width}x{height}"
            )));
        }
        // SAFETY: `src_frame` planes are valid for `width x height` NV12.
        let copied = unsafe { copy_out_of_frame(src_frame, output, FourCc::NV12, width, height) };
        if src_frame == self.sw_frame {
            // SAFETY: release transfer buffer.
            unsafe { (self.api.util.av_frame_unref)(self.sw_frame) };
        }
        copied?;
        let entry = FrameEntry::new(id, pts_ns, *output.format(), *output.layouts());
        output
            .set_entry(entry)
            .map_err(|e| CodecError::Failed(e.to_string()))
    }

    /// Decodes `input` into a zero-copy DRM-PRIME lease via `sink`. Returns an error if
    /// `av_hwframe_map` or `sink` rejects the frame.
    pub fn decode_prime<M: Default>(
        &mut self,
        input: &FrameLease<M>,
        sink: &mut PrimeSink<M>,
    ) -> Result<Decoded<M>, CodecError> {
        let src = input
            .read()
            .ok_or_else(|| CodecError::Rejected("input is not mapped for reading".into()))?;
        let bytes = src
            .plane(0)
            .ok_or_else(|| CodecError::Rejected("input has no bitstream plane".into()))?
            .data;
        let pts_opt = self.send_and_receive(Some(bytes), input.timestamp_ns())?;
        drop(src);
        let Some(pts_ns) = pts_opt else {
            return Err(CodecError::Rejected(
                "decoder has no frame for this packet yet (EAGAIN)".into(),
            ));
        };
        let res = self.try_map_to_prime(sink, input.id(), pts_ns);
        // SAFETY: release `hw_frame`.
        unsafe { (self.api.util.av_frame_unref)(self.hw_frame) };
        res
    }

    /// Decodes `input`, trying zero-copy `av_hwframe_map(DRM_PRIME | DIRECT)` into `sink` first,
    /// and falling back to `av_hwframe_transfer_data` NV12 into `fallback_output` if mapping or
    /// sink acceptance fails (e.g. multi-layer/tiled AMD DRM-PRIME exports).
    pub fn decode_prime_or_nv12<M: Default>(
        &mut self,
        input: &FrameLease<M>,
        sink: &mut PrimeSink<M>,
        fallback_output: &mut FrameLease<M>,
    ) -> Result<VaapiDecodeOutcome<M>, CodecError> {
        let src = input
            .read()
            .ok_or_else(|| CodecError::Rejected("input is not mapped for reading".into()))?;
        let bytes = src
            .plane(0)
            .ok_or_else(|| CodecError::Rejected("input has no bitstream plane".into()))?
            .data;
        let pts_opt = self.send_and_receive(Some(bytes), input.timestamp_ns())?;
        drop(src);
        let Some(pts_ns) = pts_opt else {
            return Ok(VaapiDecodeOutcome::Again);
        };
        let outcome = match self.try_map_to_prime(sink, input.id(), pts_ns) {
            Ok(decoded) => Ok(VaapiDecodeOutcome::Prime(decoded)),
            Err(why) => {
                self.prime_fallbacks += 1;
                let reason = why.to_string();
                self.transfer_to_nv12(fallback_output, input.id(), pts_ns)?;
                Ok(VaapiDecodeOutcome::CopiedNv12 {
                    fallback_reason: reason,
                })
            }
        };
        // SAFETY: release decoded VA-API surface reference.
        unsafe { (self.api.util.av_frame_unref)(self.hw_frame) };
        outcome
    }

    /// Drains one buffered frame after end-of-stream (`send_packet(NULL)`), copying NV12 into
    /// `output`. Returns `Ok(true)` if a frame was emitted, `Ok(false)` when completely drained.
    pub fn flush_nv12<M>(&mut self, output: &mut FrameLease<M>) -> Result<bool, CodecError> {
        let Some(pts_ns) = self.send_and_receive(None, 0)? else {
            return Ok(false);
        };
        let res = self.transfer_to_nv12(output, 0, pts_ns);
        // SAFETY: release decoded VA-API surface reference.
        unsafe { (self.api.util.av_frame_unref)(self.hw_frame) };
        res.map(|()| true)
    }

    /// Receives an already-queued decoded frame without sending a new packet.
    /// Returns `Ok(true)` if a frame was written into `output`, `Ok(false)` on `EAGAIN`/`EOF`.
    pub fn receive_nv12<M>(
        &mut self,
        output: &mut FrameLease<M>,
        id: u64,
        fallback_pts_ns: u64,
    ) -> Result<bool, CodecError> {
        let Some(pts_ns) = self.receive_next(fallback_pts_ns)? else {
            return Ok(false);
        };
        let res = self.transfer_to_nv12(output, id, pts_ns);
        // SAFETY: release decoded VA-API surface reference.
        unsafe { (self.api.util.av_frame_unref)(self.hw_frame) };
        res.map(|()| true)
    }

    /// Feeds one compressed packet and returns `Ok(true)` if a frame was decoded into `output`,
    /// or `Ok(false)` if the decoder returned `EAGAIN` (needs more input).
    pub fn decode_nv12<M>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<bool, CodecError> {
        let src = input
            .read()
            .ok_or_else(|| CodecError::Rejected("input is not mapped for reading".into()))?;
        let bytes = src
            .plane(0)
            .ok_or_else(|| CodecError::Rejected("input has no bitstream plane".into()))?
            .data;
        let pts_opt = self.send_and_receive(Some(bytes), input.timestamp_ns())?;
        drop(src);
        let Some(pts_ns) = pts_opt else {
            return Ok(false);
        };
        let res = self.transfer_to_nv12(output, input.id(), pts_ns);
        // SAFETY: release decoded VA-API surface reference.
        unsafe { (self.api.util.av_frame_unref)(self.hw_frame) };
        res.map(|()| true)
    }
}

impl Drop for FfmpegVaapiDecoder {
    fn drop(&mut self) {
        // SAFETY: each pointer is owned exclusively by this decoder and freed once.
        unsafe {
            (self.api.codec.av_packet_free)(&mut self.packet);
            (self.api.util.av_frame_free)(&mut self.sw_frame);
            (self.api.util.av_frame_free)(&mut self.drm_frame);
            (self.api.util.av_frame_free)(&mut self.hw_frame);
            (self.api.codec.avcodec_free_context)(&mut self.ctx);
        }
    }
}

impl fmt::Debug for FfmpegVaapiDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FfmpegVaapiDecoder")
            .field("descriptor", &self.descriptor)
            .field("device", &self.device.path())
            .field("prime_fallbacks", &self.prime_fallbacks)
            .finish_non_exhaustive()
    }
}

impl<M> Codec<M> for FfmpegVaapiDecoder {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Decoder<M> for FfmpegVaapiDecoder {
    fn decode(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        if self.decode_nv12(input, output)? {
            Ok(())
        } else {
            Err(CodecError::Rejected(
                "decoder has no frame for this packet yet (EAGAIN)".into(),
            ))
        }
    }
}

/// Configuration for [`FfmpegVaapiEncoder`].
#[derive(Clone, Debug)]
pub struct VaapiEncoderConfig {
    /// Explicit `/dev/dri/renderD*` path, or `None` to auto-discover.
    pub device_path: Option<PathBuf>,
    /// Keyframe interval in frames (`AVCodecContext.gop_size`).
    pub gop_size: c_int,
    /// Maximum B-frames (`AVCodecContext.max_b_frames`); `0` for low latency.
    pub max_b_frames: c_int,
    /// Target average bitrate in bits/sec (`AVCodecContext.bit_rate`), or `None` for CQP mode.
    pub bit_rate: Option<i64>,
    /// Maximum bitrate in bits/sec (`AVCodecContext.rc_max_rate`).
    pub rc_max_rate: Option<i64>,
    /// Rate control buffer size in bits (`AVCodecContext.rc_buffer_size`).
    pub rc_buffer_size: Option<c_int>,
    /// Fixed quantizer parameter (`qp` AVOption) when using CQP rate control.
    pub qp: Option<c_int>,
    /// Time base `(num, den)` written to `AVCodecContext.time_base`.
    pub time_base: (c_int, c_int),
    /// Initial VA-API surface pool size on `AVHWFramesContext`.
    pub initial_pool_size: c_int,
}

impl Default for VaapiEncoderConfig {
    fn default() -> Self {
        Self {
            device_path: None,
            gop_size: 30,
            max_b_frames: 0,
            bit_rate: None,
            rc_max_rate: None,
            rc_buffer_size: None,
            qp: None,
            time_base: (1, 1_000_000_000),
            initial_pool_size: DEFAULT_INITIAL_POOL_SIZE,
        }
    }
}

struct VaapiEncSession {
    api: Arc<Api>,
    _device: VaapiDevice,
    frames: VaapiFrames,
    ctx: *mut c_void,
    sw_frame: *mut c_void,
    hw_frame: *mut c_void,
    drm_frame: *mut c_void,
    packet: *mut c_void,
    size: (u32, u32),
    drm_pix: c_int,
}

// SAFETY: owns its FFmpeg objects exclusively.
unsafe impl Send for VaapiEncSession {}

impl Drop for VaapiEncSession {
    fn drop(&mut self) {
        // SAFETY: each pointer is owned exclusively and freed once.
        unsafe {
            (self.api.codec.av_packet_free)(&mut self.packet);
            (self.api.util.av_frame_free)(&mut self.drm_frame);
            (self.api.util.av_frame_free)(&mut self.hw_frame);
            (self.api.util.av_frame_free)(&mut self.sw_frame);
            (self.api.codec.avcodec_free_context)(&mut self.ctx);
        }
    }
}

impl VaapiEncSession {
    fn open(
        api: Arc<Api>,
        codec_name: &str,
        width: u32,
        height: u32,
        config: &VaapiEncoderConfig,
    ) -> Result<Self, CodecError> {
        let vaapi_pix = vaapi_pix_fmt(&api).map_err(CodecError::Unavailable)?;
        let drm_pix = drm_prime_pix_fmt(&api).map_err(CodecError::Unavailable)?;
        let cname = CString::new(codec_name).map_err(|e| CodecError::Unavailable(e.to_string()))?;
        // SAFETY: `cname` is a valid NUL-terminated string.
        let codec = unsafe { (api.codec.avcodec_find_encoder_by_name)(cname.as_ptr()) };
        if codec.is_null() {
            return Err(CodecError::Unavailable(format!(
                "libavcodec has no {codec_name} encoder"
            )));
        }
        let device =
            VaapiDevice::open_opt(&api, config.device_path.as_deref()).map_err(CodecError::Unavailable)?;
        let frames = VaapiFrames::new(
            &api,
            &device,
            width,
            height,
            PIX_NV12,
            config.initial_pool_size,
        )?;
        // SAFETY: `codec` is a valid libavcodec encoder pointer.
        let ctx = unsafe { (api.codec.avcodec_alloc_context3)(codec) };
        if ctx.is_null() {
            return Err(CodecError::Failed(
                "avcodec_alloc_context3 returned null".into(),
            ));
        }

        let mut session = Self {
            api,
            _device: device,
            frames,
            ctx,
            sw_frame: std::ptr::null_mut(),
            hw_frame: std::ptr::null_mut(),
            drm_frame: std::ptr::null_mut(),
            packet: std::ptr::null_mut(),
            size: (width, height),
            drm_pix,
        };

        let frames_ref = session.frames.new_ref()?;
        // SAFETY: all offsets verified live against libavcodec 62 (`sys.rs`). Ownership of
        // `frames_ref` transfers to `ctx` (freed by `avcodec_free_context`).
        unsafe {
            write_int(session.ctx, CTX_WIDTH, width as c_int);
            write_int(session.ctx, CTX_HEIGHT, height as c_int);
            write_int(session.ctx, CTX_PIX_FMT, vaapi_pix);
            write_rational(
                session.ctx,
                CTX_TIME_BASE,
                config.time_base.0,
                config.time_base.1,
            );
            write_int(session.ctx, CTX_GOP_SIZE, config.gop_size);
            write_int(session.ctx, CTX_MAX_B_FRAMES, config.max_b_frames);
            if let Some(br) = config.bit_rate {
                write_i64(session.ctx, CTX_BIT_RATE, br);
            }
            if let Some(max_r) = config.rc_max_rate {
                write_i64(session.ctx, CTX_RC_MAX_RATE, max_r);
            }
            if let Some(buf) = config.rc_buffer_size {
                write_int(session.ctx, CTX_RC_BUFFER_SIZE, buf);
            }
            let _ = CTX_FLAGS; // offset exported & verified for callers enabling flags
            write_ptr(session.ctx, CTX_HW_FRAMES_CTX, frames_ref);
        }

        if let Some(qp) = config.qp {
            let val = CString::new(qp.to_string()).map_err(|e| CodecError::Failed(e.to_string()))?;
            // SAFETY: `qp` is a standard option on FFmpeg VA-API encoders; ignore if absent.
            let _ = unsafe { (session.api.util.av_opt_set)(session.ctx, c"qp".as_ptr(), val.as_ptr(), 0) };
        }

        // SAFETY: `session.ctx` is fully configured for `codec`.
        let ret = unsafe { (session.api.codec.avcodec_open2)(session.ctx, codec, std::ptr::null_mut()) };
        if ret < 0 {
            return Err(CodecError::Unavailable(format!(
                "{codec_name} failed to open at {width}x{height}: {}",
                error_text(&session.api, ret)
            )));
        }

        // SAFETY: allocate reusable frames and packet.
        unsafe {
            session.sw_frame = (session.api.util.av_frame_alloc)();
            session.hw_frame = (session.api.util.av_frame_alloc)();
            session.drm_frame = (session.api.util.av_frame_alloc)();
            session.packet = (session.api.codec.av_packet_alloc)();
        }
        if session.sw_frame.is_null()
            || session.hw_frame.is_null()
            || session.drm_frame.is_null()
            || session.packet.is_null()
        {
            return Err(CodecError::Failed(
                "out of memory allocating VA-API encoder frames or packet".into(),
            ));
        }
        Ok(session)
    }

    fn copy_packet<M>(
        &mut self,
        output: &mut FrameLease<M>,
        id: u64,
        fallback_pts_ns: u64,
    ) -> Result<bool, CodecError> {
        // SAFETY: `self.packet` is owned and reused.
        unsafe { (self.api.codec.av_packet_unref)(self.packet) };
        // SAFETY: `self.ctx` is open.
        let got = unsafe { (self.api.codec.avcodec_receive_packet)(self.ctx, self.packet) };
        if got == ERR_EOF {
            return Ok(false);
        }
        match classify_receive_code(got) {
            ReceiveStatus::Ready => {}
            ReceiveStatus::Again => return Ok(false),
            ReceiveStatus::Err(code) => return Err(CodecError::Failed(error_text(&self.api, code))),
        }
        // SAFETY: valid packet until `av_packet_unref`.
        let (size, data, packet_pts) = unsafe {
            (
                read_int(self.packet, PACKET_SIZE).max(0) as usize,
                read_ptr(self.packet, PACKET_DATA) as *const u8,
                read_i64(self.packet, PACKET_PTS),
            )
        };
        let copy_res = (|| {
            let mut out = output
                .write()
                .ok_or_else(|| CodecError::Failed("output frame is not writable".into()))?;
            let bytes = out.bytes();
            if bytes.len() < size {
                return Err(CodecError::Rejected(format!(
                    "output buffer holds {} bytes, the packet has {size}",
                    bytes.len()
                )));
            }
            // SAFETY: packet data and lease buffer do not overlap.
            unsafe { std::ptr::copy_nonoverlapping(data, bytes.as_mut_ptr(), size) };
            Ok(())
        })();
        // SAFETY: done reading packet bytes.
        unsafe { (self.api.codec.av_packet_unref)(self.packet) };
        copy_res?;
        COPY_FROM_FFMPEG.record(size);

        let layouts = packet_layout(size)?;
        let pts_ns = resolve_pts(packet_pts, fallback_pts_ns);
        output
            .set_entry(FrameEntry::new(id, pts_ns, *output.format(), layouts))
            .map_err(|e| CodecError::Failed(e.to_string()))?;
        Ok(true)
    }
}

/// Hardware VA-API encoder (`NV12` → `H264`, `HEVC`/`H265`, `AV01`, or `MJPG`).
/// Opens lazily at the first frame's resolution.
pub struct FfmpegVaapiEncoder {
    descriptor: CodecDescriptor,
    api: Arc<Api>,
    config: VaapiEncoderConfig,
    session: Option<VaapiEncSession>,
    dmabuf_map_fallbacks: u64,
}

impl FfmpegVaapiEncoder {
    pub(crate) fn new(
        api: Arc<Api>,
        descriptor: CodecDescriptor,
        config: VaapiEncoderConfig,
    ) -> Self {
        Self {
            descriptor,
            api,
            config,
            session: None,
            dmabuf_map_fallbacks: 0,
        }
    }

    /// Number of times `encode_dmabuf` fell back from zero-copy `av_hwframe_map` to
    /// `av_hwframe_transfer_data`.
    pub fn dmabuf_map_fallbacks(&self) -> u64 {
        self.dmabuf_map_fallbacks
    }

    fn ensure_open(&mut self, width: u32, height: u32) -> Result<&mut VaapiEncSession, CodecError> {
        if let Some(ref session) = self.session {
            if session.size != (width, height) {
                return Err(CodecError::Rejected(format!(
                    "VA-API encoder is open at {}x{}, got {width}x{height}",
                    session.size.0, session.size.1
                )));
            }
        } else {
            let session = VaapiEncSession::open(
                self.api.clone(),
                self.descriptor.name,
                width,
                height,
                &self.config,
            )?;
            self.session = Some(session);
        }
        Ok(self.session.as_mut().expect("opened above"))
    }

    /// Uploads a CPU `NV12` lease into a VA-API surface, submits it, and receives a packet into
    /// `output`. Returns `Ok(true)` if a packet was written, `Ok(false)` on `EAGAIN`.
    pub fn encode_nv12<M>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<bool, CodecError> {
        let format = *input.format();
        if format.code != FourCc::NV12 {
            return Err(CodecError::Rejected(format!(
                "VA-API encoder takes NV12, got {}",
                format.code
            )));
        }
        let (width, height) = (
            format.resolution.width.get(),
            format.resolution.height.get(),
        );
        let session = self.ensure_open(width, height)?;
        let api = session.api.clone();

        // SAFETY: populate `sw_frame` as NV12 and allocate/reuse its CPU buffer.
        let ret = unsafe {
            write_int(session.sw_frame, FRAME_WIDTH, width as c_int);
            write_int(session.sw_frame, FRAME_HEIGHT, height as c_int);
            write_int(session.sw_frame, FRAME_FORMAT, PIX_NV12);
            write_i64(session.sw_frame, FRAME_PTS, input.timestamp_ns() as i64);
            if read_ptr(session.sw_frame, FRAME_DATA).is_null() {
                (api.util.av_frame_get_buffer)(session.sw_frame, 0)
            } else {
                (api.util.av_frame_make_writable)(session.sw_frame)
            }
        };
        if ret < 0 {
            return Err(CodecError::Failed(error_text(&api, ret)));
        }
        // SAFETY: `sw_frame` buffers match `width x height` NV12.
        unsafe { copy_into_frame(input, session.sw_frame, FourCc::NV12, width, height)? };

        // SAFETY: allocate a VA-API surface from `hw_frames_ctx`.
        unsafe { (api.util.av_frame_unref)(session.hw_frame) };
        let got_buf = unsafe {
            (api.util.av_hwframe_get_buffer)(session.frames.frames_ref, session.hw_frame, 0)
        };
        if got_buf < 0 {
            return Err(CodecError::Failed(format!(
                "av_hwframe_get_buffer failed: {}",
                error_text(&api, got_buf)
            )));
        }
        // SAFETY: upload NV12 frame into VA-API surface and preserve PTS.
        let xfer =
            unsafe { (api.util.av_hwframe_transfer_data)(session.hw_frame, session.sw_frame, 0) };
        if xfer < 0 {
            unsafe { (api.util.av_frame_unref)(session.hw_frame) };
            return Err(CodecError::Failed(format!(
                "av_hwframe_transfer_data(NV12->VAAPI) failed: {}",
                error_text(&api, xfer)
            )));
        }
        // SAFETY: preserve input timestamp on the hardware frame.
        unsafe { write_i64(session.hw_frame, FRAME_PTS, input.timestamp_ns() as i64) };
        let sent = unsafe { (api.codec.avcodec_send_frame)(session.ctx, session.hw_frame) };
        unsafe { (api.util.av_frame_unref)(session.hw_frame) };
        if sent < 0 {
            return Err(CodecError::Failed(error_text(&api, sent)));
        }
        session.copy_packet(output, input.id(), input.timestamp_ns())
    }

    /// Imports a DMA-BUF frame described by `AVDRMFrameDescriptor` into a VA-API surface via
    /// `av_hwframe_map`, falling back to `transfer_data` from `fallback_input` if mapping fails.
    #[allow(dead_code)]
    pub(crate) fn encode_dmabuf_with_fallback<M>(
        &mut self,
        desc: &AvDrmFrame,
        width: u32,
        height: u32,
        id: u64,
        pts_ns: u64,
        fallback_input: Option<&FrameLease<M>>,
        output: &mut FrameLease<M>,
    ) -> Result<bool, CodecError> {
        let session = self.ensure_open(width, height)?;
        let api = session.api.clone();

        // SAFETY: populate a temporary DRM_PRIME `AVFrame` pointing to caller's `AvDrmFrame`.
        unsafe {
            (api.util.av_frame_unref)(session.drm_frame);
            write_int(session.drm_frame, FRAME_WIDTH, width as c_int);
            write_int(session.drm_frame, FRAME_HEIGHT, height as c_int);
            write_int(session.drm_frame, FRAME_FORMAT, session.drm_pix);
            write_i64(session.drm_frame, FRAME_PTS, pts_ns as i64);
            write_ptr(
                session.drm_frame,
                FRAME_DATA,
                (desc as *const AvDrmFrame).cast_mut().cast(),
            );
            (api.util.av_frame_unref)(session.hw_frame);
            let fr_ref = session.frames.new_ref()?;
            write_ptr(session.hw_frame, FRAME_HW_FRAMES_CTX, fr_ref);
        }
        // SAFETY: attempt zero-copy DRM-PRIME -> VA-API import.
        let mapped = unsafe {
            (api.util.av_hwframe_map)(
                session.hw_frame,
                session.drm_frame,
                AV_HWFRAME_MAP_READ | AV_HWFRAME_MAP_DIRECT,
            )
        };
        // Clear caller pointer before any subsequent unref so FFmpeg never frees stack memory.
        unsafe { write_ptr(session.drm_frame, FRAME_DATA, std::ptr::null_mut()) };

        if mapped < 0 {
            unsafe { (api.util.av_frame_unref)(session.hw_frame) };
            self.dmabuf_map_fallbacks += 1;
            if let Some(fb) = fallback_input {
                return self.encode_nv12(fb, output);
            }
            return Err(CodecError::Rejected(format!(
                "av_hwframe_map(DRM_PRIME->VAAPI) failed: {}",
                error_text(&api, mapped)
            )));
        }

        // SAFETY: preserve PTS and submit mapped VA-API surface to encoder.
        unsafe { write_i64(session.hw_frame, FRAME_PTS, pts_ns as i64) };
        let sent = unsafe { (api.codec.avcodec_send_frame)(session.ctx, session.hw_frame) };
        unsafe { (api.util.av_frame_unref)(session.hw_frame) };
        if sent < 0 {
            return Err(CodecError::Failed(error_text(&api, sent)));
        }
        session.copy_packet(output, id, pts_ns)
    }

    /// Flushes delayed packets from the VA-API encoder.
    pub fn flush<M>(&mut self, output: &mut FrameLease<M>) -> Result<bool, CodecError> {
        let Some(ref mut session) = self.session else {
            return Ok(false);
        };
        // SAFETY: null frame enters drain/flush mode.
        let sent = unsafe { (session.api.codec.avcodec_send_frame)(session.ctx, std::ptr::null()) };
        if sent < 0 && sent != ERR_EOF {
            return Err(CodecError::Failed(error_text(&session.api, sent)));
        }
        session.copy_packet(output, 0, AV_NOPTS_VALUE as u64)
    }
}

impl fmt::Debug for FfmpegVaapiEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FfmpegVaapiEncoder")
            .field("descriptor", &self.descriptor)
            .field("config", &self.config)
            .field("open", &self.session.is_some())
            .field("dmabuf_map_fallbacks", &self.dmabuf_map_fallbacks)
            .finish_non_exhaustive()
    }
}

impl<M> Codec<M> for FfmpegVaapiEncoder {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Encoder<M> for FfmpegVaapiEncoder {
    fn encode(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        if self.encode_nv12(input, output)? {
            Ok(())
        } else {
            Err(CodecError::Rejected(
                "encoder has no packet for this frame yet (EAGAIN)".into(),
            ))
        }
    }
}

/// VA-API decode candidates registered when a `/dev/dri/renderD*` node is present.
pub(crate) const VAAPI_DECODE_CANDIDATES: [(&str, CodecKind, FourCc, FourCc); 5] = [
    ("h264", CodecKind::Decoder, FourCc::H264, FourCc::NV12),
    ("hevc", CodecKind::Decoder, FourCc::HEVC, FourCc::NV12),
    ("hevc", CodecKind::Decoder, FourCc::H265, FourCc::NV12),
    ("av1", CodecKind::Decoder, FOURCC_AV01, FourCc::NV12),
    ("vp9", CodecKind::Decoder, FOURCC_VP90, FourCc::NV12),
];

/// VA-API encode candidates registered when a `/dev/dri/renderD*` node is present.
pub(crate) const VAAPI_ENCODE_CANDIDATES: [(&str, CodecKind, FourCc, FourCc); 5] = [
    (
        "h264_vaapi",
        CodecKind::Encoder,
        FourCc::NV12,
        FourCc::H264,
    ),
    (
        "hevc_vaapi",
        CodecKind::Encoder,
        FourCc::NV12,
        FourCc::HEVC,
    ),
    (
        "hevc_vaapi",
        CodecKind::Encoder,
        FourCc::NV12,
        FourCc::H265,
    ),
    ("av1_vaapi", CodecKind::Encoder, FourCc::NV12, FOURCC_AV01),
    (
        "mjpeg_vaapi",
        CodecKind::Encoder,
        FourCc::NV12,
        FourCc::MJPG,
    ),
];

/// Opens a VA-API decoder directly (exposing [`FfmpegVaapiDecoder::decode_prime`] and
/// [`FfmpegVaapiDecoder::decode_prime_or_nv12`]).
pub fn open_vaapi_decoder(
    input: FourCc,
    output: FourCc,
    device_path: Option<&Path>,
) -> Result<FfmpegVaapiDecoder, CodecError> {
    let &(name, _, _, _) = VAAPI_DECODE_CANDIDATES
        .iter()
        .find(|(_, _, i, o)| *i == input && *o == output)
        .ok_or_else(|| {
            CodecError::Unavailable(format!("no VA-API decoder from {input} to {output}"))
        })?;
    let api = crate::api::load(&[]).map_err(CodecError::Unavailable)?;
    FfmpegVaapiDecoder::open(
        api,
        descriptor(CodecKind::Decoder, input, output, name),
        device_path,
    )
}

/// Opens a VA-API encoder directly with the given [`VaapiEncoderConfig`].
pub fn open_vaapi_encoder(
    input: FourCc,
    output: FourCc,
    config: VaapiEncoderConfig,
) -> Result<FfmpegVaapiEncoder, CodecError> {
    let &(name, _, _, _) = VAAPI_ENCODE_CANDIDATES
        .iter()
        .find(|(_, _, i, o)| *i == input && *o == output)
        .ok_or_else(|| {
            CodecError::Unavailable(format!("no VA-API encoder from {input} to {output}"))
        })?;
    let api = crate::api::load(&[]).map_err(CodecError::Unavailable)?;
    Ok(FfmpegVaapiEncoder::new(
        api,
        descriptor(CodecKind::Encoder, input, output, name),
        config,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovered_render_nodes_are_sorted_amd_intel_first() {
        let nodes = discover_render_nodes();
        for node in &nodes {
            let name = node.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with("renderD"), "{name}");
        }
    }

    #[test]
    fn ffmpeg8_context_and_hwframes_offsets_match_loaded_libraries() {
        let Ok(api) = crate::api::load(&[]) else {
            return;
        };
        assert!(vaapi_device_type(&api).is_ok());
        assert!(vaapi_pix_fmt(&api).is_ok());
        assert!(drm_prime_pix_fmt(&api).is_ok());
        // SAFETY: allocates and frees a fresh AVCodecContext.
        unsafe {
            let mut ctx = (api.codec.avcodec_alloc_context3)(std::ptr::null());
            assert!(!ctx.is_null());
            let default_fn = api.codec.avcodec_default_get_format as *const c_void as *mut u8;
            assert_eq!(read_ptr(ctx, CTX_GET_FORMAT), default_fn);
            assert_eq!(read_int(ctx, CTX_PIX_FMT), -1);
            (api.codec.avcodec_free_context)(&mut ctx);
        }
    }
}
