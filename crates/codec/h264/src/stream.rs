//! Styx's own H.264 encoder (pure Rust): Constrained Baseline, CAVLC, one slice and one
//! reference frame, the deblocking filter off. I frames are Intra16x16 (vertical,
//! horizontal or DC by SAD) with DC chroma; P frames add P_Skip and P_L0_16x16 with a
//! whole-pel diamond motion search refined to quarter pels ([`StyxH264::set_subpel`]). A fixed
//! QP, or a QP per picture from a bitrate target ([`StyxH264::set_rate`]).
//!
//! The decoder's reconstruction is kept bit for bit (no deblocking, so reference pictures are
//! exactly what a decoder holds), and a steady stream of one size allocates nothing.

use std::sync::Mutex;

use styx_codec_api::CodecError;
use styx_simd::h264::{Quant4, SadFn};

use crate::bits::{Bits, nal};
use crate::headers;
use crate::mb::{Counts, MbCode, write_residual};
use crate::picture::{self, I16_DC, I16_HORIZONTAL, I16_VERTICAL, Picture};
use crate::pool::Pool;
use crate::rate::RateControl;
pub use crate::rate::RateTarget;
use crate::subpel;
use crate::tables;
use crate::transform::{quantiser, scale};

/// Per-picture quantisation, scaling, and Lagrangian parameters hoisted out of the MB loop.
struct FrameParams {
    qp: u8,
    qpc: u8,
    lambda: u32,
    q_y_intra: Quant4,
    q_y_inter: Quant4,
    q_c_intra: Quant4,
    q_c_inter: Quant4,
    thr_y_intra: [u16; 16],
    thr_y_inter: [u16; 16],
    thr_c_intra: [u16; 16],
    thr_c_inter: [u16; 16],
    sc_y: [i32; 16],
    sc_c: [i32; 16],
    sad: SadFn,
}

impl FrameParams {
    fn new(qp: u8) -> Self {
        let qpc = tables::chroma_qp(qp);
        let q_y_intra = quantiser(qp, true);
        let q_y_inter = quantiser(qp, false);
        let q_c_intra = quantiser(qpc, true);
        let q_c_inter = quantiser(qpc, false);
        Self {
            qp,
            qpc,
            lambda: lambda(qp),
            thr_y_intra: q_y_intra.zero_thresholds(true),
            thr_y_inter: q_y_inter.zero_thresholds(false),
            thr_c_intra: q_c_intra.zero_thresholds(true),
            thr_c_inter: q_c_inter.zero_thresholds(true),
            q_y_intra,
            q_y_inter,
            q_c_intra,
            q_c_inter,
            sc_y: scale(qp),
            sc_c: scale(qpc),
            sad: SadFn::current(),
        }
    }
}

#[cfg(test)]
mod tests;

/// Pictures to encode: 4:2:0 planes (chroma `width / 2` x `height / 2`) or grey (coded with
/// flat chroma). Width and height are even.
#[derive(Clone, Copy, Debug)]
pub enum StyxH264Input<'a> {
    /// Planar YUV 4:2:0.
    I420 {
        y: &'a [u8],
        u: &'a [u8],
        v: &'a [u8],
        width: usize,
        height: usize,
        y_stride: usize,
        c_stride: usize,
    },
    /// NV12: luma, then interleaved Cb Cr.
    Nv12 {
        y: &'a [u8],
        uv: &'a [u8],
        width: usize,
        height: usize,
        y_stride: usize,
        uv_stride: usize,
    },
    /// 8-bit grey.
    Gray {
        y: &'a [u8],
        width: usize,
        height: usize,
        stride: usize,
    },
}

impl StyxH264Input<'_> {
    pub fn size(&self) -> (usize, usize) {
        match *self {
            Self::I420 { width, height, .. }
            | Self::Nv12 { width, height, .. }
            | Self::Gray { width, height, .. } => (width, height),
        }
    }

    fn check(&self) -> Result<(), CodecError> {
        let fits = |plane: &[u8], stride: usize, row: usize, rows: usize| {
            stride >= row && plane.len() >= stride * (rows - 1) + row
        };
        let (w, h) = self.size();
        if w == 0 || h == 0 || !w.is_multiple_of(2) || !h.is_multiple_of(2) || w > 8192 || h > 8192
        {
            return Err(CodecError::Rejected(format!(
                "styx-h264: {w}x{h}: even sizes up to 8192"
            )));
        }
        let ok = match *self {
            Self::I420 {
                y,
                u,
                v,
                y_stride,
                c_stride,
                ..
            } => {
                fits(y, y_stride, w, h)
                    && fits(u, c_stride, w / 2, h / 2)
                    && fits(v, c_stride, w / 2, h / 2)
            }
            Self::Nv12 {
                y,
                uv,
                y_stride,
                uv_stride,
                ..
            } => fits(y, y_stride, w, h) && fits(uv, uv_stride, w, h / 2),
            Self::Gray { y, stride, .. } => fits(y, stride, w, h),
        };
        if ok {
            Ok(())
        } else {
            Err(CodecError::Rejected(
                "styx-h264: a plane is too short".into(),
            ))
        }
    }
}

/// The motion vector and reference of a coded macroblock (reference -1: intra).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Motion {
    mv: [i32; 2],
    ref_idx: i8,
}

/// Reusable per-worker scratch buffers for slice-parallel encoding (zero per-frame allocs).
#[derive(Debug, Default)]
struct SliceWorker {
    counts: Counts,
    motion: Vec<Motion>,
    code: Box<MbCode>,
    bits: Bits,
}

/// The encoder: settings, the pictures (source copy, the one being coded, the reference)
/// and the per-picture state, all kept between pictures.
#[derive(Debug)]
pub struct StyxH264 {
    /// The QP being coded with; `base_qp` without rate control.
    qp: u8,
    base_qp: u8,
    rate: Option<RateControl>,
    keyframe_interval: u32,
    size: (usize, usize),
    mbs: (usize, usize),
    src: Picture,
    cur: Picture,
    reference: Picture,
    motion: Vec<Motion>,
    /// The reference's half-pel planes, and whether vectors are refined to quarter pels.
    half: subpel::HalfPel,
    subpel: bool,
    /// Whole-pel search starts per macroblock from a motion search elsewhere (the GPU's),
    /// empty without one.
    hints: Vec<[i32; 2]>,
    counts: Counts,
    code: Box<MbCode>,
    bits: Bits,
    /// Persistent worker thread pool reused for both `HalfPel::build_mt_pool` and `encode_slices_mt`.
    pool: Option<Pool>,
    /// Reusable per-worker scratch buffers for `encode_slices_mt`.
    slice_workers: Vec<Mutex<SliceWorker>>,
    /// Reusable per-worker scratch buffers for `HalfPel::build_mt_pool`.
    half_scratch: Vec<Mutex<subpel::BuildScratch>>,
    since_key: u32,
    frame_num: u32,
    idr_id: u32,
    force_key: bool,
    /// Thread count for multi-slice Constrained Baseline encoding (`1`: single-slice, `0`: auto).
    threads: usize,
}

/// SAD threshold below which P_Skip is worth running a trial luma FDCT/quant at `qp`.
#[inline(always)]
fn skip_sad_thresh(qp: u8) -> u32 {
    (64u32 << (qp / 6)).min(4096)
}

/// The SAD-domain Lagrangian for motion vector bits at `qp` (√(0.85 · 2^((qp − 12) / 3))).
fn lambda(qp: u8) -> u32 {
    (0.85 * 2f64.powf((f64::from(qp) - 12.0) / 3.0))
        .sqrt()
        .round()
        .max(1.0) as u32
}

/// Total bits of `se(dx) + se(dy)`, branchless:
/// `se(v)` has length `2 * |v|.bit_width() + 1` for all `|v| <= 2^30 - 1`.
#[inline(always)]
pub(super) fn mv_bits(dx: i32, dy: i32) -> u32 {
    2 * (dx.unsigned_abs().bit_width() + dy.unsigned_abs().bit_width() + 1)
}

fn median(a: i32, b: i32, c: i32) -> i32 {
    a + b + c - a.min(b).min(c) - a.max(b).max(c)
}

impl StyxH264 {
    /// An encoder at `qp` (0–51; 20–30 is typical) with an IDR picture every
    /// `keyframe_interval` pictures (at least 1).
    pub fn new(qp: u8, keyframe_interval: u32) -> Self {
        Self {
            qp: qp.min(51),
            base_qp: qp.min(51),
            rate: None,
            keyframe_interval: keyframe_interval.max(1),
            size: (0, 0),
            mbs: (0, 0),
            src: Picture::default(),
            cur: Picture::default(),
            reference: Picture::default(),
            motion: Vec::new(),
            half: subpel::HalfPel::default(),
            subpel: true,
            hints: Vec::new(),
            counts: Counts::default(),
            code: Box::default(),
            bits: Bits::default(),
            pool: None,
            slice_workers: Vec::new(),
            half_scratch: Vec::new(),
            since_key: 0,
            frame_num: 0,
            idr_id: 0,
            force_key: true,
            threads: 1,
        }
    }

    /// Sets the thread count for multi-slice Constrained Baseline encoding (`1`: single-slice;
    /// `0`: one per CPU core). Each thread encodes a horizontal row-slice with its own valid
    /// `first_mb_in_slice` Annex-B NAL unit and no cross-slice prediction.
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }

    /// Updates the thread count (`1`: single-slice; `0`: auto).
    pub fn set_threads(&mut self, threads: usize) {
        self.threads = threads;
    }

    /// Configured thread count (`0` means auto).
    pub fn threads(&self) -> usize {
        self.threads
    }

    /// The QP of the last picture (the fixed one without rate control).
    pub fn qp(&self) -> u8 {
        self.qp
    }

    /// Holds `target` from the next picture on by choosing each picture's QP (starting from
    /// the fixed one), or back to the fixed QP with `None`.
    pub fn set_rate(&mut self, target: Option<RateTarget>) {
        self.rate = target.map(RateControl::new);
        self.qp = self.base_qp;
    }

    /// Whether motion vectors are refined from whole to half and quarter pels (on by
    /// default; off codes whole-pel vectors only, faster and larger).
    pub fn set_subpel(&mut self, on: bool) {
        self.subpel = on;
    }

    /// The bitrate held, if any.
    pub fn rate(&self) -> Option<RateTarget> {
        self.rate.as_ref().map(RateControl::target)
    }

    /// Makes the next picture an IDR picture.
    pub fn force_keyframe(&mut self) {
        self.force_key = true;
    }

    /// Encodes `input` as Annex B NAL units into `out` (cleared first; its capacity reused):
    /// SPS and PPS before each IDR picture. Returns whether it was an IDR picture.
    pub fn encode(
        &mut self,
        input: &StyxH264Input<'_>,
        out: &mut Vec<u8>,
    ) -> Result<bool, CodecError> {
        self.encode_hinted(input, out, |_, _, _, hints| {
            hints.clear();
            Ok(())
        })
    }

    /// [`Self::encode`], with `hint` asked before a P picture for a whole-pel offset per
    /// macroblock (row-major) to start the search from: it gets the padded luma of the
    /// picture and of its reference (`w` x `h`, rows `w` apart) and fills the hints (left empty:
    /// none).
    pub fn encode_hinted(
        &mut self,
        input: &StyxH264Input<'_>,
        out: &mut Vec<u8>,
        hint: impl FnOnce(&[u8], &[u8], (usize, usize), &mut Vec<[i32; 2]>) -> Result<(), CodecError>,
    ) -> Result<bool, CodecError> {
        input.check()?;
        let size = input.size();
        if size != self.size {
            let mbs = (size.0.div_ceil(16), size.1.div_ceil(16));
            self.size = size;
            self.mbs = mbs;
            self.src = Picture::new(mbs);
            self.cur = Picture::new(mbs);
            self.reference = Picture::new(mbs);
            self.motion = vec![Motion::default(); mbs.0 * mbs.1];
            self.counts = Counts::new(mbs);
            self.force_key = true;
        }
        self.load(input);
        let idr = self.force_key || self.since_key >= self.keyframe_interval;
        self.hints.clear();
        if !idr {
            let (y, r) = (&self.src.y, &self.reference.y);
            hint(&y.data, &r.data, (y.w, y.h), &mut self.hints)?;
            if !self.hints.is_empty() && self.hints.len() != self.mbs.0 * self.mbs.1 {
                return Err(CodecError::Rejected(
                    "styx-h264: a hint per macroblock".into(),
                ));
            }
        }
        if let Some(rate) = &self.rate {
            self.qp = rate.qp(idr, self.base_qp);
        }
        out.clear();
        if idr {
            self.force_key = false;
            self.since_key = 0;
            self.frame_num = 0;
            self.bits.clear();
            headers::sps(&mut self.bits, size, self.mbs);
            nal(out, 3, 7, self.bits.bytes());
            self.bits.clear();
            headers::pps(&mut self.bits);
            nal(out, 3, 8, self.bits.bytes());
        }
        let idr_id = idr.then_some(self.idr_id);
        let eff_threads = if self.threads == 0 {
            std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(1)
        } else {
            self.threads
        }
        .min(self.mbs.1);
        if eff_threads > 1 {
            let need_helpers = eff_threads.saturating_sub(1);
            if self
                .pool
                .as_ref()
                .is_none_or(|p| p.helpers() < need_helpers)
            {
                self.pool = Some(Pool::new(need_helpers));
            }
            let pool = self.pool.as_ref().expect("pool initialized");
            let max_threads = pool.helpers() + 1;
            while self.half_scratch.len() < max_threads {
                self.half_scratch
                    .push(Mutex::new(subpel::BuildScratch::default()));
            }
            while self.slice_workers.len() < max_threads {
                self.slice_workers
                    .push(Mutex::new(SliceWorker::default()));
            }
            if !idr && self.subpel {
                self.half
                    .build_mt_pool(&self.reference.y, eff_threads, pool, &self.half_scratch);
            }
        } else if !idr && self.subpel {
            self.half.build(&self.reference.y);
        }
        if eff_threads > 1 && self.mbs.1 >= eff_threads * 2 {
            self.encode_slices_mt(idr, idr_id, eff_threads, out);
        } else {
            self.bits.clear();
            headers::slice_header(&mut self.bits, idr_id, self.frame_num, self.qp);
            self.code_picture(idr);
            self.bits.trailing();
            nal(
                out,
                if idr { 3 } else { 2 },
                if idr { 5 } else { 1 },
                self.bits.bytes(),
            );
        }
        if let Some(rate) = &mut self.rate {
            rate.coded(idr, self.qp, out.len() * 8);
        }
        if idr {
            self.idr_id = (self.idr_id + 1) % 2;
        }
        self.since_key += 1;
        self.frame_num = (self.frame_num + 1) % (1 << headers::LOG2_MAX_FRAME_NUM);
        std::mem::swap(&mut self.cur, &mut self.reference);
        Ok(idr)
    }

    fn load(&mut self, input: &StyxH264Input<'_>) {
        let (w, h) = self.size;
        let half = (w / 2, h / 2);
        match *input {
            StyxH264Input::I420 {
                y,
                u,
                v,
                y_stride,
                c_stride,
                ..
            } => {
                self.src.y.fill(y, y_stride, 1, (w, h));
                self.src.u.fill(u, c_stride, 1, half);
                self.src.v.fill(v, c_stride, 1, half);
            }
            StyxH264Input::Nv12 {
                y,
                uv,
                y_stride,
                uv_stride,
                ..
            } => {
                self.src.y.fill(y, y_stride, 1, (w, h));
                let (cw, ch) = half;
                let (pw, ph) = (self.src.u.w, self.src.u.h);
                for r in 0..ch {
                    let srow = &uv[r * uv_stride..][..cw * 2];
                    let udst = &mut self.src.u.data[r * pw..][..pw];
                    let vdst = &mut self.src.v.data[r * pw..][..pw];
                    styx_simd::deinterleave_uv_row(srow, &mut udst[..cw], &mut vdst[..cw], cw);
                    if cw < pw {
                        let lu = udst[cw - 1];
                        let lv = vdst[cw - 1];
                        udst[cw..].fill(lu);
                        vdst[cw..].fill(lv);
                    }
                }
                let last = (ch - 1) * pw;
                for r in ch..ph {
                    self.src.u.data.copy_within(last..last + pw, r * pw);
                    self.src.v.data.copy_within(last..last + pw, r * pw);
                }
            }
            StyxH264Input::Gray { y, stride, .. } => {
                self.src.y.fill(y, stride, 1, (w, h));
                self.src.u.flat(128);
                self.src.v.flat(128);
            }
        }
    }

    fn encode_slices_mt(
        &mut self,
        idr: bool,
        idr_id: Option<u32>,
        n_threads: usize,
        out: &mut Vec<u8>,
    ) {
        let (mb_w, mb_h) = self.mbs;
        let pool = self.pool.as_ref().expect("pool initialized");
        let n_active = n_threads.min(pool.helpers() + 1).min(self.slice_workers.len());
        let chunk = mb_h.div_ceil(n_active);
        let n_slices = mb_h.div_ceil(chunk);
        let fp = FrameParams::new(self.qp);
        let fp_ref = &fp;
        let qp = self.qp;
        let frame_num = self.frame_num;
        let subpel = self.subpel;
        let src = &self.src;
        let reference = &self.reference;
        let half = &self.half;
        let hints = &self.hints;
        let y_stride = self.cur.y.w;
        let c_stride = self.cur.u.w;
        let slice_workers = &self.slice_workers;

        // Disjoint mutable row bands straight into `self.cur` (zero `Picture::new` / `memcpy`).
        let cur_y_bands: Vec<Mutex<&mut [u8]>> = self
            .cur
            .y
            .data
            .chunks_mut(chunk * 16 * y_stride)
            .map(Mutex::new)
            .collect();
        let cur_u_bands: Vec<Mutex<&mut [u8]>> = self
            .cur
            .u
            .data
            .chunks_mut(chunk * 8 * c_stride)
            .map(Mutex::new)
            .collect();
        let cur_v_bands: Vec<Mutex<&mut [u8]>> = self
            .cur
            .v
            .data
            .chunks_mut(chunk * 8 * c_stride)
            .map(Mutex::new)
            .collect();

        pool.run(n_slices, &|t| {
            let y0 = t * chunk;
            let y1 = (y0 + chunk).min(mb_h);
            let slice_h = y1 - y0;
            let mut ws_guard = slice_workers[t].lock().unwrap_or_else(|e| e.into_inner());
            let ws = &mut *ws_guard;
            let mut cur_y = cur_y_bands[t].lock().unwrap_or_else(|e| e.into_inner());
            let mut cur_u = cur_u_bands[t].lock().unwrap_or_else(|e| e.into_inner());
            let mut cur_v = cur_v_bands[t].lock().unwrap_or_else(|e| e.into_inner());

            ws.counts.resize((mb_w, slice_h));
            ws.motion.resize(mb_w * slice_h, Motion::default());
            ws.bits.clear();
            headers::slice_header_at(&mut ws.bits, (y0 * mb_w) as u32, idr_id, frame_num, qp);
            let mut skip_run = 0u32;

            let neighbour = |motion: &[Motion], x: isize, y: isize| -> Option<Motion> {
                let (w, h) = (mb_w as isize, slice_h as isize);
                (x >= 0 && y >= 0 && x < w && y < h).then(|| motion[(y * w + x) as usize])
            };
            let best_intra16_raw = |cur_y_s: &[u8],
                                    src_y_xy: (usize, usize),
                                    at: (usize, usize),
                                    pred: &mut [u8; 256],
                                    limit: u32|
             -> Option<(u8, u32)> {
                let mut best: Option<(u8, u32)> = None;
                let mut best_sad = limit;
                let mut buf_b = [0u8; 256];
                let mut best_buf: &mut [u8; 256] = pred;
                let mut cand_buf: &mut [u8; 256] = &mut buf_b;
                let mut swapped = false;
                for mode in [I16_VERTICAL, I16_HORIZONTAL, I16_DC] {
                    if picture::intra16_raw(cur_y_s, y_stride, at, mode, cand_buf) {
                        let s = picture::sad16_limit(&src.y, src_y_xy, cand_buf, best_sad);
                        if s < best_sad {
                            best = Some((mode, s));
                            best_sad = s;
                            std::mem::swap(&mut best_buf, &mut cand_buf);
                            swapped = !swapped;
                        }
                    }
                }
                if swapped {
                    pred.copy_from_slice(&buf_b);
                }
                best
            };
            let intra_mb_raw = |ws: &mut SliceWorker,
                                cur_y_s: &mut [u8],
                                cur_u_s: &mut [u8],
                                cur_v_s: &mut [u8],
                                at: (usize, usize),
                                src_xy: (usize, usize),
                                src_cxy: (usize, usize),
                                mode: u8,
                                pred: &[u8; 256],
                                skip_run: Option<&mut u32>| {
                let (mut pu, mut pv) = ([0u8; 64], [0u8; 64]);
                picture::chroma_dc_raw(cur_u_s, c_stride, at, &mut pu);
                picture::chroma_dc_raw(cur_v_s, c_stride, at, &mut pv);
                let (xy, cxy) = ((at.0 * 16, at.1 * 16), (at.0 * 8, at.1 * 8));
                let code = &mut ws.code;
                code.code_luma_raw(
                    &src.y.data[src_xy.1 * src.y.w + src_xy.0..],
                    src.y.w,
                    pred,
                    16,
                    fp_ref.qp,
                    &fp_ref.q_y_intra,
                    &fp_ref.thr_y_intra,
                    true,
                );
                code.code_chroma_raw(
                    [
                        (&src.u.data[src_cxy.1 * src.u.w + src_cxy.0..], src.u.w),
                        (&src.v.data[src_cxy.1 * src.v.w + src_cxy.0..], src.v.w),
                    ],
                    [&pu, &pv],
                    fp_ref.qpc,
                    &fp_ref.q_c_intra,
                    &fp_ref.thr_c_intra,
                    true,
                );
                code.recon_luma_raw(
                    &mut cur_y_s[xy.1 * y_stride + xy.0..],
                    y_stride,
                    pred,
                    16,
                    fp_ref.qp,
                    &fp_ref.sc_y,
                    true,
                );
                code.recon_chroma_raw(
                    [
                        (&mut cur_u_s[cxy.1 * c_stride + cxy.0..], c_stride),
                        (&mut cur_v_s[cxy.1 * c_stride + cxy.0..], c_stride),
                    ],
                    [&pu, &pv],
                    fp_ref.qpc,
                    &fp_ref.sc_c,
                );
                ws.counts.set(at, Some(code));
                ws.motion[at.1 * mb_w + at.0] = Motion {
                    mv: [0, 0],
                    ref_idx: -1,
                };
                let mb_type = 1
                    + u32::from(mode)
                    + 4 * u32::from(code.cbp_chroma)
                    + if code.cbp_luma > 0 { 12 } else { 0 };
                if let Some(run) = skip_run {
                    ws.bits.ue(*run);
                    *run = 0;
                    ws.bits.ue(5 + mb_type);
                } else {
                    ws.bits.ue(mb_type);
                }
                ws.bits.ue(0); // intra_chroma_pred_mode: DC
                ws.bits.se(0); // mb_qp_delta
                write_residual(&mut ws.bits, code, &ws.counts, at, true);
            };

            for ly in 0..slice_h {
                let gy = y0 + ly;
                for mbx in 0..mb_w {
                    let at = (mbx, ly);
                    let src_xy = (mbx * 16, gy * 16);
                    let src_cxy = (mbx * 8, gy * 8);
                    if idr {
                        let mut pred = [0u8; 256];
                        let (mode, _) = best_intra16_raw(&cur_y, src_xy, at, &mut pred, u32::MAX)
                            .expect("I16_DC is always valid");
                        intra_mb_raw(
                            ws,
                            &mut cur_y,
                            &mut cur_u,
                            &mut cur_v,
                            at,
                            src_xy,
                            src_cxy,
                            mode,
                            &pred,
                            None,
                        );
                        continue;
                    }

                    // Predict MV / P_Skip strictly inside the slice.
                    let (x, y) = (mbx as isize, ly as isize);
                    let a = neighbour(&ws.motion, x - 1, y);
                    let b = neighbour(&ws.motion, x, y - 1);
                    let c = neighbour(&ws.motion, x + 1, y - 1)
                        .or_else(|| neighbour(&ws.motion, x - 1, y - 1));
                    let (mut pb, mut pc) = (b, c);
                    if b.is_none() && c.is_none() && a.is_some() {
                        (pb, pc) = (a, a);
                    }
                    let get = |n: Option<Motion>| {
                        n.unwrap_or(Motion {
                            mv: [0, 0],
                            ref_idx: -1,
                        })
                    };
                    let (ma, mb, mc) = (get(a), get(pb), get(pc));
                    let refs = [ma.ref_idx == 0, mb.ref_idx == 0, mc.ref_idx == 0];
                    let mvp = match refs {
                        [true, false, false] => ma.mv,
                        [false, true, false] => mb.mv,
                        [false, false, true] => mc.mv,
                        _ => [0, 1].map(|i| median(ma.mv[i], mb.mv[i], mc.mv[i])),
                    };
                    let zero = |n: Option<Motion>| n.is_some_and(|m| m.ref_idx == 0 && m.mv == [0, 0]);
                    let skip_mv = if a.is_none() || b.is_none() || zero(a) || zero(b) {
                        [0, 0]
                    } else {
                        mvp
                    };

                    let mut pred = ([0u8; 256], [0u8; 64], [0u8; 64]);
                    let (xy, cxy) = ((mbx * 16, ly * 16), (mbx * 8, ly * 8));
                    let at_i = ly * mb_w + mbx;
                    let src_w = src.y.w;
                    let ref_w = reference.y.w;
                    let ref_h = reference.y.h;

                    let skip_sad = {
                        let rx = src_xy.0 as isize + (skip_mv[0] >> 2) as isize;
                        let ry = src_xy.1 as isize + (skip_mv[1] >> 2) as isize;
                        if skip_mv[0] & 3 == 0
                            && skip_mv[1] & 3 == 0
                            && rx >= 0
                            && ry >= 0
                            && rx + 16 <= ref_w as isize
                            && ry + 16 <= ref_h as isize
                        {
                            // SAFETY: verified in-bounds 16x16 block in both `src.y` and `reference.y`.
                            unsafe {
                                (fp_ref.sad.sad16_limit)(
                                    src.y.data.as_ptr().add(src_xy.1 * src_w + src_xy.0),
                                    src_w,
                                    reference
                                        .y
                                        .data
                                        .as_ptr()
                                        .add(ry as usize * ref_w + rx as usize),
                                    ref_w,
                                    u32::MAX,
                                )
                            }
                        } else if subpel {
                            half.sad_limit(&reference.y, &src.y, src_xy, skip_mv, u32::MAX)
                        } else {
                            u32::MAX
                        }
                    };
                    let skip_seed = (skip_mv[0] & 3 == 0 && skip_mv[1] & 3 == 0).then(|| {
                        let mv_cost =
                            fp_ref.lambda * mv_bits(skip_mv[0] - mvp[0], skip_mv[1] - mvp[1]);
                        (
                            [skip_mv[0] >> 2, skip_mv[1] >> 2],
                            skip_sad.saturating_add(mv_cost),
                        )
                    });

                    let code_luma_s =
                        |code: &mut MbCode, mv: [i32; 2], pred_y: &mut [u8; 256]| -> Option<usize> {
                            if mv[0] & 3 == 0 && mv[1] & 3 == 0 {
                                let sx = src_xy.0 as isize + (mv[0] >> 2) as isize;
                                let sy = src_xy.1 as isize + (mv[1] >> 2) as isize;
                                if sx >= 0
                                    && sy >= 0
                                    && sx as usize + 16 <= ref_w
                                    && sy as usize + 16 <= ref_h
                                {
                                    let off = sy as usize * ref_w + sx as usize;
                                    code.code_luma_raw(
                                        &src.y.data[src_xy.1 * src_w + src_xy.0..],
                                        src_w,
                                        &reference.y.data[off..],
                                        ref_w,
                                        fp_ref.qp,
                                        &fp_ref.q_y_inter,
                                        &fp_ref.thr_y_inter,
                                        false,
                                    );
                                    return Some(off);
                                }
                                picture::luma_mc(&reference.y, src_xy, mv, pred_y);
                            } else {
                                half.predict(&reference.y, src_xy, mv, pred_y);
                            }
                            code.code_luma_raw(
                                &src.y.data[src_xy.1 * src_w + src_xy.0..],
                                src_w,
                                pred_y,
                                16,
                                fp_ref.qp,
                                &fp_ref.q_y_inter,
                                &fp_ref.thr_y_inter,
                                false,
                            );
                            None
                        };
                    let code_chroma_s = |code: &mut MbCode,
                                         mv: [i32; 2],
                                         pred_u: &mut [u8; 64],
                                         pred_v: &mut [u8; 64]| {
                        picture::chroma_mc(&reference.u, src_cxy, mv, pred_u);
                        picture::chroma_mc(&reference.v, src_cxy, mv, pred_v);
                        code.code_chroma_raw(
                            [
                                (&src.u.data[src_cxy.1 * src.u.w + src_cxy.0..], src.u.w),
                                (&src.v.data[src_cxy.1 * src.v.w + src_cxy.0..], src.v.w),
                            ],
                            [pred_u, pred_v],
                            fp_ref.qpc,
                            &fp_ref.q_c_inter,
                            &fp_ref.thr_c_inter,
                            false,
                        );
                    };

                    let mut luma_ref = None;
                    let mut chroma_done = false;
                    let mut tried_skip_luma = false;
                    let mut skip = false;
                    if skip_sad < skip_sad_thresh(fp_ref.qp) {
                        tried_skip_luma = true;
                        luma_ref = code_luma_s(&mut ws.code, skip_mv, &mut pred.0);
                        chroma_done = ws.code.cbp_luma == 0;
                        if chroma_done {
                            code_chroma_s(&mut ws.code, skip_mv, &mut pred.1, &mut pred.2);
                        }
                        skip = chroma_done && ws.code.cbp_chroma == 0;
                    }
                    let mv = if skip {
                        skip_mv
                    } else {
                        // Whole-pel diamond search using direct `&src.y` pointer (zero copy).
                        // SAFETY: `src_xy` is a valid macroblock inside `src.y`.
                        let src_ptr =
                            unsafe { src.y.data.as_ptr().add(src_xy.1 * src_w + src_xy.0) };
                        let ref_base = reference.y.data.as_ptr();
                        let sad16 = fp_ref.sad.sad16_limit;
                        let cost = |d: [i32; 2], limit: u32| -> Option<u32> {
                            let (rx, ry) = (src_xy.0 as i32 + d[0], src_xy.1 as i32 + d[1]);
                            if rx < 0
                                || ry < 0
                                || rx + 16 > ref_w as i32
                                || ry + 16 > ref_h as i32
                                || d[1].abs() > 128
                                || d[0].abs() > 512
                            {
                                return None;
                            }
                            let mv_cost =
                                fp_ref.lambda * mv_bits(4 * d[0] - mvp[0], 4 * d[1] - mvp[1]);
                            if mv_cost >= limit {
                                return None;
                            }
                            // SAFETY: `(rx, ry)` verified in bounds.
                            let sad = unsafe {
                                sad16(
                                    src_ptr,
                                    src_w,
                                    ref_base.add(ry as usize * ref_w + rx as usize),
                                    ref_w,
                                    limit - mv_cost,
                                )
                            };
                            let total = sad.saturating_add(mv_cost);
                            (total < limit).then_some(total)
                        };
                        let start = [(mvp[0] + 2) >> 2, (mvp[1] + 2) >> 2];
                        let mut seen = [[0i32; 2]; 10];
                        let mut n_seen = 1usize;
                        let mut best = if let Some(s) = skip_seed {
                            seen[0] = s.0;
                            s
                        } else {
                            seen[0] = [0, 0];
                            ([0, 0], cost([0, 0], u32::MAX).unwrap_or(u32::MAX))
                        };
                        let hint = hints.get(gy * mb_w + mbx).copied();
                        let mut check_cand = |cand: [i32; 2]| {
                            if seen[..n_seen].contains(&cand) {
                                return;
                            }
                            seen[n_seen] = cand;
                            n_seen += 1;
                            if let Some(c) = cost(cand, best.1) {
                                best = (cand, c);
                            }
                        };
                        check_cand([0, 0]);
                        check_cand(start);
                        if let Some(h) = hint {
                            check_cand(h);
                        }
                        for (dx, dy) in [(-1, 0), (0, -1), (1, -1), (0, 0), (1, 0), (0, 1)] {
                            if let Some(m) = neighbour(&ws.motion, x + dx, y + dy)
                                && m.ref_idx == 0
                            {
                                check_cand([m.mv[0] >> 2, m.mv[1] >> 2]);
                            }
                        }
                        let steps: &[i32] = if best.0 == start && best.1 < 512 {
                            &[4, 2, 1]
                        } else {
                            &[16, 8, 4, 2, 1]
                        };
                        let mut prev_centre = [i32::MAX, i32::MAX];
                        for &step in steps {
                            for _ in 0..16 {
                                let centre = best.0;
                                for d in [[step, 0], [-step, 0], [0, step], [0, -step]] {
                                    let cand = [centre[0] + d[0], centre[1] + d[1]];
                                    if cand == prev_centre {
                                        continue;
                                    }
                                    if let Some(c) = cost(cand, best.1) {
                                        best = (cand, c);
                                    }
                                }
                                if best.0 == centre {
                                    prev_centre = [i32::MAX, i32::MAX];
                                    break;
                                }
                                prev_centre = centre;
                            }
                        }
                        let (mut mv, mut best_cost) = ([best.0[0] * 4, best.0[1] * 4], best.1);
                        if subpel {
                            let (rmv, rcost) = half.refine(
                                &reference.y,
                                &src.y,
                                src_xy,
                                (mv, best_cost),
                                mvp,
                                fp_ref.lambda,
                                &fp_ref.sad,
                            );
                            mv = rmv;
                            best_cost = rcost;
                        }
                        let intra_bias = 8 * fp_ref.lambda;
                        if best_cost > intra_bias {
                            let mut ipred = [0u8; 256];
                            if let Some((imode, _)) = best_intra16_raw(
                                &cur_y,
                                src_xy,
                                at,
                                &mut ipred,
                                best_cost - intra_bias,
                            ) {
                                intra_mb_raw(
                                    ws,
                                    &mut cur_y,
                                    &mut cur_u,
                                    &mut cur_v,
                                    at,
                                    src_xy,
                                    src_cxy,
                                    imode,
                                    &ipred,
                                    Some(&mut skip_run),
                                );
                                continue;
                            }
                        }
                        if mv != skip_mv || !tried_skip_luma {
                            luma_ref = code_luma_s(&mut ws.code, mv, &mut pred.0);
                            code_chroma_s(&mut ws.code, mv, &mut pred.1, &mut pred.2);
                        } else if !chroma_done {
                            code_chroma_s(&mut ws.code, skip_mv, &mut pred.1, &mut pred.2);
                        }
                        mv
                    };
                    if skip {
                        if let Some(off) = luma_ref {
                            for r in 0..16 {
                                cur_y[(xy.1 + r) * y_stride + xy.0..][..16]
                                    .copy_from_slice(&reference.y.data[off + r * ref_w..][..16]);
                            }
                        } else {
                            picture::put_raw(&mut cur_y, y_stride, xy.0, xy.1, 16, &pred.0);
                        }
                        picture::put_raw(&mut cur_u, c_stride, cxy.0, cxy.1, 8, &pred.1);
                        picture::put_raw(&mut cur_v, c_stride, cxy.0, cxy.1, 8, &pred.2);
                        ws.counts.set(at, None);
                        ws.motion[at_i] = Motion {
                            mv: skip_mv,
                            ref_idx: 0,
                        };
                        skip_run += 1;
                        continue;
                    }
                    let code = &ws.code;
                    if let Some(off) = luma_ref {
                        code.recon_luma_raw(
                            &mut cur_y[xy.1 * y_stride + xy.0..],
                            y_stride,
                            &reference.y.data[off..],
                            ref_w,
                            fp_ref.qp,
                            &fp_ref.sc_y,
                            false,
                        );
                    } else {
                        code.recon_luma_raw(
                            &mut cur_y[xy.1 * y_stride + xy.0..],
                            y_stride,
                            &pred.0,
                            16,
                            fp_ref.qp,
                            &fp_ref.sc_y,
                            false,
                        );
                    }
                    code.recon_chroma_raw(
                        [
                            (&mut cur_u[cxy.1 * c_stride + cxy.0..], c_stride),
                            (&mut cur_v[cxy.1 * c_stride + cxy.0..], c_stride),
                        ],
                        [&pred.1, &pred.2],
                        fp_ref.qpc,
                        &fp_ref.sc_c,
                    );
                    ws.counts.set(at, Some(code));
                    ws.motion[at_i] = Motion { mv, ref_idx: 0 };
                    ws.bits.ue(skip_run);
                    skip_run = 0;
                    ws.bits.ue(0); // mb_type: P_L0_16x16
                    ws.bits.se(mv[0] - mvp[0]);
                    ws.bits.se(mv[1] - mvp[1]);
                    let cbp = usize::from(code.cbp_chroma << 4 | code.cbp_luma);
                    ws.bits.ue(u32::from(tables::INTER_CBP_CODE[cbp]));
                    if cbp > 0 {
                        ws.bits.se(0); // mb_qp_delta
                        write_residual(&mut ws.bits, code, &ws.counts, at, false);
                    }
                }
            }
            if skip_run > 0 {
                ws.bits.ue(skip_run);
            }
            ws.bits.trailing();
        });

        for slot in &self.slice_workers[..n_slices] {
            let ws = slot.lock().unwrap_or_else(|e| e.into_inner());
            nal(
                out,
                if idr { 3 } else { 2 },
                if idr { 5 } else { 1 },
                ws.bits.bytes(),
            );
        }
    }

    fn code_picture(&mut self, idr: bool) {
        let (mb_w, mb_h) = self.mbs;
        let fp = FrameParams::new(self.qp);
        let mut skip_run = 0u32;
        for mby in 0..mb_h {
            for mbx in 0..mb_w {
                if idr {
                    self.intra_mb((mbx, mby), None, &fp);
                } else {
                    self.p_mb((mbx, mby), &mut skip_run, &fp);
                }
            }
        }
        if skip_run > 0 {
            self.bits.ue(skip_run);
        }
    }

    /// The best Intra16x16 mode for the macroblock with SAD strictly below `limit`, its SAD,
    /// and its prediction in `pred`.
    fn best_intra16_limit(
        &self,
        at: (usize, usize),
        pred: &mut [u8; 256],
        limit: u32,
    ) -> Option<(u8, u32)> {
        let mut best: Option<(u8, u32)> = None;
        let mut best_sad = limit;
        let mut buf_b = [0u8; 256];
        let mut best_buf: &mut [u8; 256] = pred;
        let mut cand_buf: &mut [u8; 256] = &mut buf_b;
        let mut swapped = false;
        let xy = (at.0 * 16, at.1 * 16);
        for mode in [I16_VERTICAL, I16_HORIZONTAL, I16_DC] {
            if picture::intra16(&self.cur.y, at, mode, cand_buf) {
                let s = picture::sad16_limit(&self.src.y, xy, cand_buf, best_sad);
                if s < best_sad {
                    best = Some((mode, s));
                    best_sad = s;
                    std::mem::swap(&mut best_buf, &mut cand_buf);
                    swapped = !swapped;
                }
            }
        }
        if best.is_some() && swapped {
            pred.copy_from_slice(&buf_b);
        }
        best
    }

    /// Codes the macroblock at `at` as Intra16x16 (`skip_run`: in a P slice).
    fn intra_mb(&mut self, at: (usize, usize), skip_run: Option<&mut u32>, fp: &FrameParams) {
        let mut pred = [0u8; 256];
        let (mode, _) = self
            .best_intra16_limit(at, &mut pred, u32::MAX)
            .expect("I16_DC is always valid");
        self.intra_mb_with_pred(at, mode, &pred, skip_run, fp);
    }

    /// Codes the macroblock at `at` as Intra16x16 using an already-computed `mode` and `pred`.
    fn intra_mb_with_pred(
        &mut self,
        at: (usize, usize),
        mode: u8,
        pred: &[u8; 256],
        skip_run: Option<&mut u32>,
        fp: &FrameParams,
    ) {
        let (mut pu, mut pv) = ([0u8; 64], [0u8; 64]);
        picture::chroma_dc(&self.cur.u, at, &mut pu);
        picture::chroma_dc(&self.cur.v, at, &mut pv);
        let (xy, cxy) = ((at.0 * 16, at.1 * 16), (at.0 * 8, at.1 * 8));
        let code = &mut self.code;
        code.code_luma(
            &self.src.y,
            xy,
            pred,
            16,
            fp.qp,
            &fp.q_y_intra,
            &fp.thr_y_intra,
            true,
        );
        code.code_chroma(
            [&self.src.u, &self.src.v],
            cxy,
            [&pu, &pv],
            fp.qpc,
            &fp.q_c_intra,
            &fp.thr_c_intra,
            true,
        );
        code.recon_luma(&mut self.cur.y, xy, pred, 16, fp.qp, &fp.sc_y, true);
        code.recon_chroma(
            [&mut self.cur.u, &mut self.cur.v],
            cxy,
            [&pu, &pv],
            fp.qpc,
            &fp.sc_c,
        );
        self.counts.set(at, Some(code));
        self.motion[at.1 * self.mbs.0 + at.0] = Motion {
            mv: [0, 0],
            ref_idx: -1,
        };
        let mb_type = 1
            + u32::from(mode)
            + 4 * u32::from(code.cbp_chroma)
            + if code.cbp_luma > 0 { 12 } else { 0 };
        if let Some(run) = skip_run {
            self.bits.ue(*run);
            *run = 0;
            self.bits.ue(5 + mb_type);
        } else {
            self.bits.ue(mb_type);
        }
        self.bits.ue(0); // intra_chroma_pred_mode: DC
        self.bits.se(0); // mb_qp_delta
        write_residual(&mut self.bits, code, &self.counts, at, true);
    }

    fn neighbour(&self, x: isize, y: isize) -> Option<Motion> {
        let (w, h) = (self.mbs.0 as isize, self.mbs.1 as isize);
        (x >= 0 && y >= 0 && x < w && y < h).then(|| self.motion[(y * w + x) as usize])
    }

    /// The 16x16 motion vector prediction (8.4.1.3) and the P_Skip vector (8.4.1.1).
    fn predict_mv(&self, (mbx, mby): (usize, usize)) -> ([i32; 2], [i32; 2]) {
        let (x, y) = (mbx as isize, mby as isize);
        let a = self.neighbour(x - 1, y);
        let b = self.neighbour(x, y - 1);
        let c = self
            .neighbour(x + 1, y - 1)
            .or_else(|| self.neighbour(x - 1, y - 1));
        let (mut pb, mut pc) = (b, c);
        if b.is_none() && c.is_none() && a.is_some() {
            (pb, pc) = (a, a);
        }
        let get = |n: Option<Motion>| {
            n.unwrap_or(Motion {
                mv: [0, 0],
                ref_idx: -1,
            })
        };
        let (ma, mb, mc) = (get(a), get(pb), get(pc));
        let refs = [ma.ref_idx == 0, mb.ref_idx == 0, mc.ref_idx == 0];
        let mvp = match refs {
            [true, false, false] => ma.mv,
            [false, true, false] => mb.mv,
            [false, false, true] => mc.mv,
            _ => [0, 1].map(|i| median(ma.mv[i], mb.mv[i], mc.mv[i])),
        };
        let zero = |n: Option<Motion>| n.is_some_and(|m| m.ref_idx == 0 && m.mv == [0, 0]);
        let skip = if a.is_none() || b.is_none() || zero(a) || zero(b) {
            [0, 0]
        } else {
            mvp
        };
        (mvp, skip)
    }

    /// Whole-pel diamond search around the best of zero, `mvp`, the hint, the neighbours'
    /// vectors, and an optional pre-evaluated `seed` `(pel_mv, cost)`.
    /// Uses predictor-aware step start (`[4, 2, 1]` when close to `mvp`, else `[16, 8, 4, 2, 1]`).
    #[allow(clippy::too_many_arguments)]
    fn search_seeded(
        &self,
        (mbx, mby_local): (usize, usize),
        ref_y: usize,
        reference: &Picture,
        hints: &[[i32; 2]],
        mvp: [i32; 2],
        lambda: u32,
        sad_fn: &SadFn,
        seed: Option<([i32; 2], u32)>,
    ) -> ([i32; 2], u32) {
        let (x, y) = (mbx as i32 * 16, ref_y as i32 * 16);
        let (w, h) = (reference.y.w as i32, reference.y.h as i32);
        let src_w = self.src.y.w;
        let ref_w = reference.y.w;
        // SAFETY: `(mbx * 16, mby_local * 16)` is a valid macroblock inside `self.src.y`.
        let src_ptr = unsafe {
            self.src
                .y
                .data
                .as_ptr()
                .add(mby_local * 16 * src_w + mbx * 16)
        };
        let ref_base = reference.y.data.as_ptr();
        let sad16 = sad_fn.sad16_limit;
        let cost = |d: [i32; 2], limit: u32| -> Option<u32> {
            let (rx, ry) = (x + d[0], y + d[1]);
            if rx < 0
                || ry < 0
                || rx + 16 > w
                || ry + 16 > h
                || d[1].abs() > 128
                || d[0].abs() > 512
            {
                return None;
            }
            let mv_cost = lambda * mv_bits(4 * d[0] - mvp[0], 4 * d[1] - mvp[1]);
            if mv_cost >= limit {
                return None;
            }
            // SAFETY: `(rx, ry)` was verified inside `0..=w-16` × `0..=h-16`.
            let sad = unsafe {
                sad16(
                    src_ptr,
                    src_w,
                    ref_base.add(ry as usize * ref_w + rx as usize),
                    ref_w,
                    limit - mv_cost,
                )
            };
            let total = sad.saturating_add(mv_cost);
            (total < limit).then_some(total)
        };
        let start = [(mvp[0] + 2) >> 2, (mvp[1] + 2) >> 2];
        let mut seen = [[0i32; 2]; 10];
        let mut n_seen = 1usize;
        let mut best = if let Some(s) = seed {
            seen[0] = s.0;
            s
        } else {
            seen[0] = [0, 0];
            ([0, 0], cost([0, 0], u32::MAX).unwrap_or(u32::MAX))
        };
        let hint = hints.get(ref_y * self.mbs.0 + mbx).copied();
        let (bx, by) = (mbx as isize, mby_local as isize);
        let mut check_cand = |cand: [i32; 2]| {
            if seen[..n_seen].contains(&cand) {
                return;
            }
            seen[n_seen] = cand;
            n_seen += 1;
            if let Some(c) = cost(cand, best.1) {
                best = (cand, c);
            }
        };
        check_cand([0, 0]);
        check_cand(start);
        if let Some(h) = hint {
            check_cand(h);
        }
        for (dx, dy) in [(-1, 0), (0, -1), (1, -1), (0, 0), (1, 0), (0, 1)] {
            if let Some(m) = self.neighbour(bx + dx, by + dy)
                && m.ref_idx == 0
            {
                check_cand([m.mv[0] >> 2, m.mv[1] >> 2]);
            }
        }
        // Predictor-aware diamond step start: skip coarse 16/8 steps when predictor already matches.
        let steps: &[i32] = if best.0 == start && best.1 < 512 {
            &[4, 2, 1]
        } else {
            &[16, 8, 4, 2, 1]
        };
        let mut prev_centre = [i32::MAX, i32::MAX];
        for &step in steps {
            for _ in 0..16 {
                let centre = best.0;
                for d in [[step, 0], [-step, 0], [0, step], [0, -step]] {
                    let cand = [centre[0] + d[0], centre[1] + d[1]];
                    if cand == prev_centre {
                        continue;
                    }
                    if let Some(c) = cost(cand, best.1) {
                        best = (cand, c);
                    }
                }
                if best.0 == centre {
                    prev_centre = [i32::MAX, i32::MAX];
                    break;
                }
                prev_centre = centre;
            }
        }
        ([best.0[0] * 4, best.0[1] * 4], best.1)
    }

    fn sad_at_mv(
        &self,
        (mbx, mby_local): (usize, usize),
        ref_y: usize,
        reference: &Picture,
        half: &subpel::HalfPel,
        mv: [i32; 2],
        sad_fn: &SadFn,
    ) -> u32 {
        let (x, y) = (mbx as isize * 16, ref_y as isize * 16);
        if mv[0] & 3 == 0 && mv[1] & 3 == 0 {
            let rx = x + (mv[0] >> 2) as isize;
            let ry = y + (mv[1] >> 2) as isize;
            let (rw, rh) = (reference.y.w as isize, reference.y.h as isize);
            if rx >= 0 && ry >= 0 && rx + 16 <= rw && ry + 16 <= rh {
                let src_w = self.src.y.w;
                let ref_w = reference.y.w;
                // SAFETY: verified in-bounds 16x16 block in both `src.y` and `reference.y`.
                return unsafe {
                    (sad_fn.sad16_limit)(
                        self.src
                            .y
                            .data
                            .as_ptr()
                            .add(mby_local * 16 * src_w + mbx * 16),
                        src_w,
                        reference
                            .y
                            .data
                            .as_ptr()
                            .add(ry as usize * ref_w + rx as usize),
                        ref_w,
                        u32::MAX,
                    )
                };
            }
        }
        if self.subpel {
            return half.sad_limit(
                &reference.y,
                &self.src.y,
                (mbx * 16, mby_local * 16),
                mv,
                u32::MAX,
            );
        }
        u32::MAX
    }

    /// Refines the whole-pel `best` (the block inside the reference) to the half pel, then
    /// the quarter pel, around it with the least SAD and vector cost.
    fn refine(
        &self,
        (mbx, mby): (usize, usize),
        best: ([i32; 2], u32),
        mvp: [i32; 2],
        lambda: u32,
        sad: &SadFn,
    ) -> ([i32; 2], u32) {
        self.half.refine(
            &self.reference.y,
            &self.src.y,
            (mbx * 16, mby * 16),
            best,
            mvp,
            lambda,
            sad,
        )
    }

    /// Predicts and codes luma only for an inter macroblock at `mv`.
    /// Returns `Some(ref_offset)` when `mv` is an in-bounds whole-pel vector so the caller can
    /// read `self.reference.y` directly with zero 256-byte `memcpy` into `pred_y`.
    fn code_inter_luma(
        &mut self,
        at: (usize, usize),
        mv: [i32; 2],
        pred_y: &mut [u8; 256],
        fp: &FrameParams,
    ) -> Option<usize> {
        let xy = (at.0 * 16, at.1 * 16);
        if mv[0] & 3 == 0 && mv[1] & 3 == 0 {
            let sx = xy.0 as isize + (mv[0] >> 2) as isize;
            let sy = xy.1 as isize + (mv[1] >> 2) as isize;
            let rw = self.reference.y.w;
            if sx >= 0 && sy >= 0 && sx as usize + 16 <= rw && sy as usize + 16 <= self.reference.y.h
            {
                let off = sy as usize * rw + sx as usize;
                self.code.code_luma(
                    &self.src.y,
                    xy,
                    &self.reference.y.data[off..],
                    rw,
                    fp.qp,
                    &fp.q_y_inter,
                    &fp.thr_y_inter,
                    false,
                );
                return Some(off);
            }
            picture::luma_mc(&self.reference.y, xy, mv, pred_y);
        } else {
            self.half.predict(&self.reference.y, xy, mv, pred_y);
        }
        self.code.code_luma(
            &self.src.y,
            xy,
            pred_y,
            16,
            fp.qp,
            &fp.q_y_inter,
            &fp.thr_y_inter,
            false,
        );
        None
    }

    /// Predicts and codes chroma only for an inter macroblock at `mv`.
    fn code_inter_chroma(
        &mut self,
        at: (usize, usize),
        mv: [i32; 2],
        pred_u: &mut [u8; 64],
        pred_v: &mut [u8; 64],
        fp: &FrameParams,
    ) {
        let cxy = (at.0 * 8, at.1 * 8);
        picture::chroma_mc(&self.reference.u, cxy, mv, pred_u);
        picture::chroma_mc(&self.reference.v, cxy, mv, pred_v);
        self.code.code_chroma(
            [&self.src.u, &self.src.v],
            cxy,
            [pred_u, pred_v],
            fp.qpc,
            &fp.q_c_inter,
            &fp.thr_c_inter,
            false,
        );
    }

    /// Codes `self.code` as an inter macroblock predicted at `mv`; leaves the predictions in
    /// `pred` (or returns `Some(ref_offset)` for whole-pel in-bounds luma).
    fn code_inter(
        &mut self,
        at: (usize, usize),
        mv: [i32; 2],
        pred: &mut ([u8; 256], [u8; 64], [u8; 64]),
        fp: &FrameParams,
    ) -> Option<usize> {
        let ref_off = self.code_inter_luma(at, mv, &mut pred.0, fp);
        self.code_inter_chroma(at, mv, &mut pred.1, &mut pred.2, fp);
        ref_off
    }

    fn p_mb(&mut self, at: (usize, usize), skip_run: &mut u32, fp: &FrameParams) {
        let (mvp, skip_mv) = self.predict_mv(at);
        let mut pred = ([0u8; 256], [0u8; 64], [0u8; 64]);
        let (xy, cxy) = ((at.0 * 16, at.1 * 16), (at.0 * 8, at.1 * 8));
        let at_i = at.1 * self.mbs.0 + at.0;
        // Pre-check skip SAD first: seed search() and skip trial 16x FDCT when SAD >= thresh(qp).
        let skip_sad = self.sad_at_mv(at, at.1, &self.reference, &self.half, skip_mv, &fp.sad);
        let skip_seed = (skip_mv[0] & 3 == 0 && skip_mv[1] & 3 == 0).then(|| {
            let mv_cost = fp.lambda * mv_bits(skip_mv[0] - mvp[0], skip_mv[1] - mvp[1]);
            ([skip_mv[0] >> 2, skip_mv[1] >> 2], skip_sad.saturating_add(mv_cost))
        });
        let mut luma_ref = None;
        let mut chroma_done = false;
        let mut tried_skip_luma = false;
        let mut skip = false;
        if skip_sad < skip_sad_thresh(fp.qp) {
            tried_skip_luma = true;
            luma_ref = self.code_inter_luma(at, skip_mv, &mut pred.0, fp);
            chroma_done = self.code.cbp_luma == 0;
            if chroma_done {
                self.code_inter_chroma(at, skip_mv, &mut pred.1, &mut pred.2, fp);
            }
            skip = chroma_done && self.code.cbp_chroma == 0;
        }
        let mv = if skip {
            skip_mv
        } else {
            let (mut mv, mut cost) = self.search_seeded(
                at,
                at.1,
                &self.reference,
                &self.hints,
                mvp,
                fp.lambda,
                &fp.sad,
                skip_seed,
            );
            if self.subpel {
                (mv, cost) = self.refine(at, (mv, cost), mvp, fp.lambda, &fp.sad);
            }
            let intra_bias = 8 * fp.lambda;
            if cost > intra_bias {
                let mut ipred = [0u8; 256];
                if let Some((imode, _)) =
                    self.best_intra16_limit(at, &mut ipred, cost - intra_bias)
                {
                    self.intra_mb_with_pred(at, imode, &ipred, Some(skip_run), fp);
                    return;
                }
            }
            if mv != skip_mv || !tried_skip_luma {
                luma_ref = self.code_inter(at, mv, &mut pred, fp);
            } else if !chroma_done {
                self.code_inter_chroma(at, skip_mv, &mut pred.1, &mut pred.2, fp);
            }
            mv
        };
        if skip {
            if let Some(off) = luma_ref {
                let rw = self.reference.y.w;
                let cw = self.cur.y.w;
                for r in 0..16 {
                    self.cur.y.data[(xy.1 + r) * cw + xy.0..][..16]
                        .copy_from_slice(&self.reference.y.data[off + r * rw..][..16]);
                }
            } else {
                self.cur.y.put(xy.0, xy.1, 16, &pred.0);
            }
            self.cur.u.put(cxy.0, cxy.1, 8, &pred.1);
            self.cur.v.put(cxy.0, cxy.1, 8, &pred.2);
            self.counts.set(at, None);
            self.motion[at_i] = Motion {
                mv: skip_mv,
                ref_idx: 0,
            };
            *skip_run += 1;
            return;
        }
        let code = &mut self.code;
        if let Some(off) = luma_ref {
            let rw = self.reference.y.w;
            code.recon_luma(
                &mut self.cur.y,
                xy,
                &self.reference.y.data[off..],
                rw,
                fp.qp,
                &fp.sc_y,
                false,
            );
        } else {
            code.recon_luma(&mut self.cur.y, xy, &pred.0, 16, fp.qp, &fp.sc_y, false);
        }
        code.recon_chroma(
            [&mut self.cur.u, &mut self.cur.v],
            cxy,
            [&pred.1, &pred.2],
            fp.qpc,
            &fp.sc_c,
        );
        self.counts.set(at, Some(code));
        self.motion[at_i] = Motion { mv, ref_idx: 0 };
        self.bits.ue(*skip_run);
        *skip_run = 0;
        self.bits.ue(0); // mb_type: P_L0_16x16
        self.bits.se(mv[0] - mvp[0]);
        self.bits.se(mv[1] - mvp[1]);
        let cbp = usize::from(code.cbp_chroma << 4 | code.cbp_luma);
        self.bits.ue(u32::from(tables::INTER_CBP_CODE[cbp]));
        if cbp > 0 {
            self.bits.se(0); // mb_qp_delta
            write_residual(&mut self.bits, code, &self.counts, at, false);
        }
    }
}
