//! The FFmpeg struct fields Styx reads and writes, by offset, and no others.
//!
//! Only the fields Styx uses are laid out here, verified against FFmpeg 8 (`libavutil 60.26.103`,
//! `libavcodec 62.28.103`, LP64):
//!
//! - `AVFrame` (libavutil 60): `data[8]` at 0 (8-byte pointers), `linesize[8]` at 64 (`int`s),
//!   `extended_data` at 96, `width` at 104, `height` at 108, `nb_samples` at 112, `format` at 116,
//!   `pict_type` at 120, `sample_aspect_ratio` at 124, `pts` at 136 (`int64`), `hw_frames_ctx` at
//!   328 (`AVBufferRef *`). Frames are allocated only with `av_frame_alloc`.
//! - `AVPacket` (libavcodec 62): `buf` at 0, `pts` at 8 (`int64`), `dts` at 16, `data` at 24,
//!   `size` at 32 (`int`). Packets are allocated only with `av_packet_alloc`.
//! - `AVCodecContext` (libavcodec 62): `bit_rate` at 56 (`int64`), `flags` at 64 (`int`),
//!   `time_base` at 84 (`AVRational`), `width` at 112 (`int`), `height` at 116 (`int`), `pix_fmt`
//!   at 136 (`int`), `get_format` at 192 (fn ptr), `max_b_frames` at 200 (`int`), `gop_size` at
//!   332 (`int`), `global_quality` at 420 (`int`), `rc_buffer_size` at 448 (`int`), `rc_max_rate`
//!   at 464 (`int64`), `hw_frames_ctx` at 552 (`AVBufferRef *`), `hw_device_ctx` at 560
//!   (`AVBufferRef *`).
//! - `AVHWFramesContext` (libavutil 60, 80 bytes): `av_class` at 0, `device_ref` at 8,
//!   `device_ctx` at 16, `hwctx` at 24, `free` at 32, `user_opaque` at 40, `pool` at 48,
//!   `initial_pool_size` at 56 (`int`), `format` at 60 (`int`), `sw_format` at 64 (`int`),
//!   `width` at 68 (`int`), `height` at 72 (`int`).
//!
//! A DRM PRIME frame's `data[0]` is an `AVDRMFrameDescriptor` ([`AvDrmFrame`]), laid out by hand
//! below for libavutil 60 with the same care.
//!
//! The tests check these against the loaded FFmpeg 8 libraries.

use std::ffi::{c_int, c_void};

use crate::api::Api;

pub(crate) const FRAME_DATA: usize = 0;
pub(crate) const FRAME_LINESIZE: usize = 64;
pub(crate) const FRAME_WIDTH: usize = 104;
pub(crate) const FRAME_HEIGHT: usize = 108;
pub(crate) const FRAME_FORMAT: usize = 116;
pub(crate) const FRAME_PTS: usize = 136;
pub(crate) const FRAME_HW_FRAMES_CTX: usize = 328;

pub(crate) const AV_NOPTS_VALUE: i64 = i64::MIN;

pub(crate) const PACKET_PTS: usize = 8;
pub(crate) const PACKET_DATA: usize = 24;
pub(crate) const PACKET_SIZE: usize = 32;

// AVCodecContext offsets (libavcodec 62 / FFmpeg 8.x, LP64; verified via av_opt_find + live probe).
pub(crate) const CTX_BIT_RATE: usize = 56;
pub(crate) const CTX_FLAGS: usize = 64;
pub(crate) const CTX_TIME_BASE: usize = 84;
pub(crate) const CTX_WIDTH: usize = 112;
pub(crate) const CTX_HEIGHT: usize = 116;
pub(crate) const CTX_PIX_FMT: usize = 136;
pub(crate) const CTX_GET_FORMAT: usize = 192;
pub(crate) const CTX_MAX_B_FRAMES: usize = 200;
pub(crate) const CTX_GOP_SIZE: usize = 332;
#[allow(dead_code)]
pub(crate) const CTX_GLOBAL_QUALITY: usize = 420;
pub(crate) const CTX_RC_BUFFER_SIZE: usize = 448;
pub(crate) const CTX_RC_MAX_RATE: usize = 464;
pub(crate) const CTX_HW_FRAMES_CTX: usize = 552;
pub(crate) const CTX_HW_DEVICE_CTX: usize = 560;

// AVHWFramesContext offsets (libavutil 60 / FFmpeg 8.x, LP64; total size 80 bytes).
pub(crate) const HWFRAMES_INITIAL_POOL_SIZE: usize = 56;
pub(crate) const HWFRAMES_FORMAT: usize = 60;
pub(crate) const HWFRAMES_SW_FORMAT: usize = 64;
pub(crate) const HWFRAMES_WIDTH: usize = 68;
pub(crate) const HWFRAMES_HEIGHT: usize = 72;

/// `AV_HWFRAME_MAP_*` flags (libavutil/hwcontext.h).
pub(crate) const AV_HWFRAME_MAP_READ: c_int = 1;
#[allow(dead_code)]
pub(crate) const AV_HWFRAME_MAP_WRITE: c_int = 2;
pub(crate) const AV_HWFRAME_MAP_DIRECT: c_int = 8;

/// `AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX` (libavcodec/avcodec.h).
pub(crate) const AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX: c_int = 0x01;

/// `AV_CODEC_FLAG_LOW_DELAY` (libavcodec/avcodec.h).
#[allow(dead_code)]
pub(crate) const AV_CODEC_FLAG_LOW_DELAY: c_int = 1 << 19;

/// `AVPixelFormat` values Styx uses (libavutil/pixfmt.h).
pub(crate) const PIX_YUV420P: c_int = 0;
pub(crate) const PIX_YUYV422: c_int = 1;
pub(crate) const PIX_GRAY8: c_int = 8;
pub(crate) const PIX_YUVJ420P: c_int = 12;
pub(crate) const PIX_NV12: c_int = 23;

/// `AVERROR(EAGAIN)` on Linux: the codec needs more input, or has no output yet.
pub(crate) const ERR_EAGAIN: c_int = -11;

/// `AVERROR_EOF` (`FFERRTAG('E','O','F',' ')`): end of stream reached.
#[allow(dead_code)]
pub(crate) const ERR_EOF: c_int = -((b'E' as c_int)
    | ((b'O' as c_int) << 8)
    | ((b'F' as c_int) << 16)
    | ((b' ' as c_int) << 24));

/// `AVBufferRef` (libavutil/buffer.h): reference-counted buffer header.
#[repr(C)]
pub(crate) struct AvBufferRef {
    pub(crate) buffer: *mut c_void,
    pub(crate) data: *mut u8,
    pub(crate) size: c_int,
}

/// `AVCodecHWConfig` (libavcodec/avcodec.h).
#[repr(C)]
pub(crate) struct AvCodecHwConfig {
    pub(crate) pix_fmt: c_int,
    pub(crate) methods: c_int,
    pub(crate) device_type: c_int,
}

/// Resolves `AV_HWDEVICE_TYPE_VAAPI` dynamically via `av_hwdevice_find_type_by_name`.
pub(crate) fn vaapi_device_type(api: &Api) -> Result<c_int, String> {
    // SAFETY: literal C string is NUL-terminated and valid for the call.
    let ty = unsafe { (api.util.av_hwdevice_find_type_by_name)(c"vaapi".as_ptr()) };
    if ty <= 0 {
        Err("libavutil does not support the vaapi hwdevice type".into())
    } else {
        Ok(ty)
    }
}

/// Resolves `AV_PIX_FMT_VAAPI` dynamically via `av_get_pix_fmt`.
pub(crate) fn vaapi_pix_fmt(api: &Api) -> Result<c_int, String> {
    // SAFETY: literal C string is NUL-terminated and valid for the call.
    let fmt = unsafe { (api.util.av_get_pix_fmt)(c"vaapi".as_ptr()) };
    if fmt < 0 {
        Err("libavutil has no vaapi pixel format".into())
    } else {
        Ok(fmt)
    }
}

/// Resolves `AV_PIX_FMT_DRM_PRIME` dynamically via `av_get_pix_fmt`.
pub(crate) fn drm_prime_pix_fmt(api: &Api) -> Result<c_int, String> {
    // SAFETY: literal C string is NUL-terminated and valid for the call.
    let fmt = unsafe { (api.util.av_get_pix_fmt)(c"drm_prime".as_ptr()) };
    if fmt < 0 {
        Err("libavutil has no drm_prime pixel format".into())
    } else {
        Ok(fmt)
    }
}

/// Reads the `c_int` at `offset` bytes into the struct at `base`.
///
/// # Safety
///
/// `base` must point to a live FFmpeg struct with a readable `c_int` at `offset`.
pub(crate) unsafe fn read_int(base: *const c_void, offset: usize) -> c_int {
    // SAFETY: the caller guarantees a readable, aligned-enough c_int at this offset; unaligned read
    // is used to be safe about the field's alignment.
    unsafe {
        base.cast::<u8>()
            .add(offset)
            .cast::<c_int>()
            .read_unaligned()
    }
}

/// Writes a `c_int` at `offset` bytes into the struct at `base`.
///
/// # Safety
///
/// `base` must point to a live FFmpeg struct with a writable `c_int` at `offset`.
pub(crate) unsafe fn write_int(base: *mut c_void, offset: usize, value: c_int) {
    // SAFETY: the caller guarantees a writable c_int at this offset.
    unsafe {
        base.cast::<u8>()
            .add(offset)
            .cast::<c_int>()
            .write_unaligned(value)
    }
}

/// Reads the `i64` at `offset`.
///
/// # Safety
///
/// As [`read_int`], for an `i64`.
pub(crate) unsafe fn read_i64(base: *const c_void, offset: usize) -> i64 {
    // SAFETY: as in `read_int`.
    unsafe {
        base.cast::<u8>()
            .add(offset)
            .cast::<i64>()
            .read_unaligned()
    }
}

/// Writes the `i64` at `offset`.
///
/// # Safety
///
/// As [`write_int`], for an `i64`.
pub(crate) unsafe fn write_i64(base: *mut c_void, offset: usize, value: i64) {
    // SAFETY: as in `write_int`.
    unsafe {
        base.cast::<u8>()
            .add(offset)
            .cast::<i64>()
            .write_unaligned(value)
    }
}

/// Writes an `AVRational { num, den }` at `offset`.
///
/// # Safety
///
/// `base` must point to a live FFmpeg struct with a writable `AVRational` at `offset`.
pub(crate) unsafe fn write_rational(base: *mut c_void, offset: usize, num: c_int, den: c_int) {
    // SAFETY: AVRational is two consecutive c_ints (`num`, `den`).
    unsafe {
        write_int(base, offset, num);
        write_int(base, offset + core::mem::size_of::<c_int>(), den);
    }
}

/// Reads the pointer at `offset`.
///
/// # Safety
///
/// As [`read_int`], for a pointer.
pub(crate) unsafe fn read_ptr(base: *const c_void, offset: usize) -> *mut u8 {
    // SAFETY: as in `read_int`.
    unsafe {
        base.cast::<u8>()
            .add(offset)
            .cast::<*mut u8>()
            .read_unaligned()
    }
}

/// Writes the pointer at `offset`.
///
/// # Safety
///
/// As [`write_int`], for a pointer.
pub(crate) unsafe fn write_ptr(base: *mut c_void, offset: usize, value: *mut c_void) {
    // SAFETY: the caller guarantees a writable pointer-sized slot at this offset.
    unsafe {
        base.cast::<u8>()
            .add(offset)
            .cast::<*mut c_void>()
            .write_unaligned(value)
    }
}

/// `AV_DRM_MAX_PLANES` (libavutil/hwcontext_drm.h): the most objects, layers and planes a DRM
/// PRIME descriptor holds.
pub(crate) const DRM_MAX: usize = 4;

/// `AVDRMObjectDescriptor`, one dma-buf: `int fd` at 0, `size_t size` at 8, `uint64_t
/// format_modifier` at 16. 24 bytes on LP64.
#[repr(C)]
pub(crate) struct AvDrmObject {
    pub(crate) fd: c_int,
    pub(crate) size: usize,
    pub(crate) format_modifier: u64,
}

/// `AVDRMPlaneDescriptor`: `int object_index` at 0, `ptrdiff_t offset` at 8, `ptrdiff_t pitch` at
/// 16. 24 bytes on LP64.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct AvDrmPlane {
    pub(crate) object_index: c_int,
    pub(crate) offset: isize,
    pub(crate) pitch: isize,
}

/// `AVDRMLayerDescriptor`: `uint32_t format` at 0, `int nb_planes` at 4, `planes[4]` at 8. 104
/// bytes on LP64.
#[repr(C)]
pub(crate) struct AvDrmLayer {
    pub(crate) format: u32,
    pub(crate) nb_planes: c_int,
    pub(crate) planes: [AvDrmPlane; DRM_MAX],
}

/// `AVDRMFrameDescriptor`, the `data[0]` of an `AV_PIX_FMT_DRM_PRIME` frame: `int nb_objects` at
/// 0, `objects[4]` at 8, `int nb_layers` at 104, `layers[4]` at 112. 528 bytes on LP64.
///
/// Laid out from libavutil 60's hwcontext_drm.h (FFmpeg 8.x), the header the public struct is
/// declared in. The offsets are checked below and in the tests.
#[repr(C)]
pub(crate) struct AvDrmFrame {
    pub(crate) nb_objects: c_int,
    pub(crate) objects: [AvDrmObject; DRM_MAX],
    pub(crate) nb_layers: c_int,
    pub(crate) layers: [AvDrmLayer; DRM_MAX],
}

const _: () = {
    // The descriptor's size_t and ptrdiff_t fields are 8 bytes: the layout above is LP64.
    assert!(core::mem::size_of::<usize>() == 8);
    assert!(core::mem::size_of::<AvDrmObject>() == 24);
    assert!(core::mem::size_of::<AvDrmPlane>() == 24);
    assert!(core::mem::size_of::<AvDrmLayer>() == 104);
    assert!(core::mem::offset_of!(AvDrmFrame, objects) == 8);
    assert!(core::mem::offset_of!(AvDrmFrame, nb_layers) == 104);
    assert!(core::mem::offset_of!(AvDrmFrame, layers) == 112);
    assert!(core::mem::size_of::<AvDrmFrame>() == 528);
    assert!(core::mem::size_of::<AvCodecHwConfig>() == 12);
};
