//! The public processing API.

use alloc::{format, string::String, vec, vec::Vec};

use crate::format::RawFormat;
use crate::output::{Kind, OutputBuffers, Scale};
use crate::params::{Arithmetic, IspParams};
use crate::pipeline::{Geom, Source, Worker};
#[cfg(feature = "std")]
use crate::pool::{Pool, StallReport};
use crate::post::{self, Band, Crop};
use crate::prepare::{Prepared, Spare};
use crate::stats::{IspStats, StatsAccum};
#[cfg(feature = "std")]
use std::sync::Mutex;

/// A worker's scratch state: behind a mutex with `std` (helper threads take it), plain without.
#[cfg(feature = "std")]
type WorkerSlot = Mutex<Worker>;
#[cfg(not(feature = "std"))]
#[derive(Default)]
struct WorkerSlot(Worker);

fn worker_mut(w: &mut WorkerSlot) -> &mut Worker {
    #[cfg(feature = "std")]
    {
        w.get_mut().unwrap_or_else(|e| e.into_inner())
    }
    #[cfg(not(feature = "std"))]
    {
        &mut w.0
    }
}

/// A rectangle of the frame in mosaic pixels ([`SoftIsp::process_window`]): even origin and
/// size.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Window {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Window {
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Why a frame could not be processed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum IspError {
    #[error("invalid ISP parameters: {0}")]
    InvalidParams(String),
    #[error("unsupported frame: {0}")]
    Unsupported(String),
    #[error("input too short: {0}")]
    InputTooShort(String),
    #[error("output buffer too small: {0}")]
    OutputTooSmall(String),
}

/// [`run_jobs`] on `$self`'s helper threads (one thread without `std`).
macro_rules! run_jobs_of {
    ($self:ident, $threads:expr, $jobs:expr, $f:expr $(,)?) => {{
        #[cfg(feature = "std")]
        run_jobs(&mut $self.pool, &$self.stall, $threads, $jobs, $f);
        #[cfg(not(feature = "std"))]
        run_jobs($threads, $jobs, $f);
    }};
}

/// A software ISP configured for one raw format: tables prepared from the parameters and
/// scratch rows reused from frame to frame.
///
/// ```
/// use styx_soft::*;
/// let format = RawFormat::new(64, 48, CfaPattern::Bggr, RawPacking::Csi2Raw10);
/// let mut isp = SoftIsp::new(format, IspParams::default()).unwrap();
/// let raw = vec![0u8; format.min_stride() * 48];
/// let mut rgb = vec![0u8; 64 * 48 * 3];
/// isp.process(&raw, format.min_stride(), Scale::Full, OutputBuffers::Rgb24 { data: &mut rgb, stride: 64 * 3 })
///     .unwrap();
/// ```
pub struct SoftIsp {
    format: RawFormat,
    params: IspParams,
    prepared: Prepared,
    workers: Vec<WorkerSlot>,
    /// A result handed back ([`Self::recycle_stats`]), written into next.
    spare_stats: Option<IspStats>,
    /// Tables of earlier parameters, rebuilt in place.
    spare_tables: Spare,
    #[cfg(feature = "std")]
    threads: usize,
    #[cfg(feature = "std")]
    pool: Option<Pool>,
    /// Told of a frame whose helpers hold it up ([`SoftIsp::set_stall_report`]).
    #[cfg(feature = "std")]
    stall: Option<StallReport>,
    lsc_tolerance: f32,
    statistics: bool,
    uncached_input: bool,
    /// Scratch of the output picture's stages (the planes of two passes).
    post_scratch: PostScratch,
}

/// Buffers of [`SoftIsp::run_post`], kept from frame to frame.
#[derive(Default)]
struct PostScratch {
    planes: [Vec<u8>; 2],
}

impl core::fmt::Debug for SoftIsp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SoftIsp")
            .field("format", &self.format)
            .field("params", &self.params)
            .field("threads", &self.thread_setting())
            .finish()
    }
}

impl SoftIsp {
    pub fn new(format: RawFormat, params: IspParams) -> Result<Self, IspError> {
        let prepared = Prepared::new(&format, &params, None, 0.0)?;
        Ok(Self {
            format,
            params,
            prepared,
            workers: vec![WorkerSlot::default()],
            spare_stats: None,
            spare_tables: Spare::default(),
            #[cfg(feature = "std")]
            threads: 1,
            #[cfg(feature = "std")]
            pool: None,
            #[cfg(feature = "std")]
            stall: None,
            lsc_tolerance: 0.0,
            statistics: true,
            uncached_input: false,
            post_scratch: PostScratch::default(),
        })
    }

    /// Tells the pipeline whether the raw input mapping is CPU-uncached / write-combined (so it
    /// stages each row once into L1 cache before unpacking). Defaults to `false` for normal
    /// cached RAM.
    pub fn set_uncached_input(&mut self, uncached: bool) {
        self.uncached_input = uncached;
    }

    /// Process each frame in row bands on `threads` threads: the calling thread and
    /// `threads - 1` helper threads this ISP starts on first use and keeps, asleep between
    /// frames (0: one thread per CPU). Bands are claimed dynamically, two per thread. Needs
    /// `std`; without it frames run on the calling thread.
    #[cfg(feature = "std")]
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.set_threads(threads);
        self
    }

    /// Tells `report` of a frame whose helper threads hold it up past
    /// [`crate::STALL_AFTER`]: which helpers, in which bands, for how long, every
    /// [`crate::STALL_AFTER`] while it lasts and once when it ends (see [`crate::Stall`]). The
    /// frame's call cannot return before its helpers are done with the frame; this is how the
    /// wait is seen. `None` reports nothing.
    #[cfg(feature = "std")]
    pub fn set_stall_report(&mut self, report: Option<StallReport>) {
        if let Some(pool) = &mut self.pool {
            pool.set_report(report.clone());
        }
        self.stall = report;
    }

    #[cfg(feature = "std")]
    pub fn set_threads(&mut self, threads: usize) {
        if threads != self.threads {
            self.pool = None;
        }
        self.threads = threads;
    }

    /// The thread count set with [`Self::with_threads`].
    #[cfg(feature = "std")]
    pub fn threads(&self) -> usize {
        self.threads
    }

    fn thread_setting(&self) -> usize {
        #[cfg(feature = "std")]
        {
            self.threads
        }
        #[cfg(not(feature = "std"))]
        {
            1
        }
    }

    /// Replace the parameters (for example new white balance gains from the last statistics).
    pub fn set_params(&mut self, params: IspParams) -> Result<(), IspError> {
        self.prepare(&params)?;
        self.params = params;
        Ok(())
    }

    /// [`Self::set_params`] taking the parameters out of `params` and leaving the previous
    /// ones there: a caller writing each change into the same parameters allocates nothing
    /// once the tables have been built twice (those of the parameters before last are
    /// rebuilt in place).
    pub fn swap_params(&mut self, params: &mut IspParams) -> Result<(), IspError> {
        self.prepare(params)?;
        core::mem::swap(&mut self.params, params);
        Ok(())
    }

    fn prepare(&mut self, params: &IspParams) -> Result<(), IspError> {
        let next = Prepared::build(
            &self.format,
            params,
            Some(&self.prepared),
            &mut self.spare_tables,
            self.lsc_tolerance,
        )?;
        self.spare_tables
            .keep(core::mem::replace(&mut self.prepared, next));
        Ok(())
    }

    /// Keep the lens shading tables built for an earlier grid while every node of the new
    /// grid is within `tolerance` (relative, e.g. `0.002`) of it (default 0: rebuild on any
    /// change). Rebuilding costs about a third of a millisecond at 1280x800 on a Cortex-A76,
    /// and adaptive lens shading changes its grid a little on most frames. Only the fp16
    /// arithmetic keeps tables across white balance and gain changes; the integer
    /// arithmetic folds the gains into its rows, so it keeps them only while the white
    /// balance, digital gain and black levels are unchanged, and rebuilds them otherwise.
    pub fn set_lens_shading_tolerance(&mut self, tolerance: f32) {
        self.lsc_tolerance = tolerance.max(0.0);
    }

    /// Whether frames gather the statistics their parameters ask for (default: yes). A 3A
    /// loop that has settled can skip them on some frames: at the pipeline's settings they
    /// cost 0.2-0.5 ms of a 1280x800 frame on a Cortex-A76.
    pub fn set_statistics(&mut self, on: bool) {
        self.statistics = on;
    }

    /// The arithmetic the current parameters run with ([`Arithmetic::Auto`] resolved).
    pub fn arithmetic(&self) -> Arithmetic {
        self.prepared.arithmetic()
    }

    pub fn params(&self) -> &IspParams {
        &self.params
    }

    pub fn format(&self) -> RawFormat {
        self.format
    }

    /// The output image size at `scale`.
    pub fn output_size(&self, scale: Scale) -> (u32, u32) {
        output_size(&self.format, scale)
    }

    /// Process one frame (`stride` bytes per input row) into `out`. Returns the statistics
    /// when the parameters ask for them.
    pub fn process(
        &mut self,
        input: &[u8],
        stride: usize,
        scale: Scale,
        out: OutputBuffers<'_>,
    ) -> Result<Option<IspStats>, IspError> {
        let src = self.source(input, stride)?;
        let (_, oh) = output_size(&self.format, scale);
        let g = Geom::frame(self.format.width as usize, scale, true);
        let acc = self.run(&src, g, oh as usize, out)?;
        Ok(self.finish(acc))
    }

    /// Process only `window` of the frame, at `scale`, into `out` (sized
    /// [`Self::window_size`]): the rows and columns of the window and the neighbours the
    /// demosaic needs, so a small window costs a small part of a frame. The pixels are those
    /// of the same window of [`Self::process`]'s picture, bit for bit. No statistics: those of
    /// the whole frame come from [`Self::process_binned`] or [`Self::statistics`].
    pub fn process_window(
        &mut self,
        input: &[u8],
        stride: usize,
        window: Window,
        scale: Scale,
        out: OutputBuffers<'_>,
    ) -> Result<(), IspError> {
        let src = self.source(input, stride)?;
        let (w, h) = (self.format.width, self.format.height);
        let Window {
            x,
            y,
            width,
            height,
        } = window;
        if width == 0
            || height == 0
            || !(x | y | width | height).is_multiple_of(2)
            || x + width > w
            || y + height > h
        {
            return Err(IspError::Unsupported(format!(
                "window {width}x{height} at ({x}, {y}): even origin and size within the \
                 {w}x{h} frame"
            )));
        }
        let margin = match self.prepared.demosaic {
            crate::params::Demosaic::Bilinear => 1,
            crate::params::Demosaic::Mhc | crate::params::Demosaic::EdgeDirected => 2,
        };
        if self.post_on() {
            // The output stages look two pixels around each output pixel: the window is
            // processed with that much more of the frame, and the margin cropped away.
            let halo = match scale {
                Scale::Full => 2,
                Scale::Half => 4,
            };
            let ex0 = (x as usize).saturating_sub(halo);
            let ey0 = (y as usize).saturating_sub(halo);
            let ex1 = (x as usize + width as usize + halo).min(w as usize);
            let ey1 = (y as usize + height as usize + halo).min(h as usize);
            let (ew, eh) = (ex1 - ex0, ey1 - ey0);
            let g = Geom::window(w as usize, (ex0, ey0, ew), scale, margin);
            let picture_h = match scale {
                Scale::Full => eh,
                Scale::Half => eh / 2,
            };
            let div = match scale {
                Scale::Full => 1,
                Scale::Half => 2,
            };
            let crop = Crop {
                x0: (x as usize - ex0) / div,
                y0: (y as usize - ey0) / div,
            };
            let (cw, ch) = self.window_size(window, scale);
            return self
                .run_post(&src, g, picture_h, (cw as usize, ch as usize), crop, out)
                .map(drop);
        }
        let g = Geom::window(
            w as usize,
            (x as usize, y as usize, width as usize),
            scale,
            margin,
        );
        let (_, oh) = self.window_size(window, scale);
        self.run_pipeline(&src, g, oh as usize, out).map(drop)
    }

    /// The output size of `window` at `scale`.
    pub fn window_size(&self, window: Window, scale: Scale) -> (u32, u32) {
        match scale {
            Scale::Full => (window.width, window.height),
            Scale::Half => (window.width / 2, window.height / 2),
        }
    }

    /// The whole frame at 1/`factor` size (`factor` even) into `out` (sized
    /// [`Self::binned_size`]), with the whole frame's statistics: each pixel is a 2x2 quad
    /// of the mosaic, as [`Scale::Half`] (`factor` 2: every quad, the same picture); beyond 2
    /// every (`factor` / 2)-th quad of every (`factor` / 2)-th quad row, so the front end
    /// runs on 2 / `factor` of the rows (and the statistics' own). The cheap overview of a
    /// frame whose regions are processed with [`Self::process_window`].
    pub fn process_binned(
        &mut self,
        input: &[u8],
        stride: usize,
        factor: u32,
        out: OutputBuffers<'_>,
    ) -> Result<Option<IspStats>, IspError> {
        let src = self.source(input, stride)?;
        let (ow, oh) = self.binned_size(factor);
        if factor < 2 || !factor.is_multiple_of(2) || ow == 0 || oh == 0 {
            return Err(IspError::Unsupported(format!(
                "binning by {factor}: an even factor from 2 leaving at least 2x2 pixels"
            )));
        }
        let step = factor as usize / 2;
        let g = Geom::quads(self.format.width as usize, step, ow as usize, true);
        let acc = self.run(&src, g, oh as usize, out)?;
        // Quad rows below the last output row's.
        let (covered, quad_rows) = (oh as usize * step, self.format.height as usize / 2);
        let acc = match acc {
            Some(acc) if covered < quad_rows => {
                self.stats_rows(&src, covered..quad_rows, Some(acc))
            }
            acc => acc,
        };
        Ok(self.finish(acc))
    }

    /// The output size of [`Self::process_binned`] by `factor`: even sides.
    pub fn binned_size(&self, factor: u32) -> (u32, u32) {
        let f = factor.max(1);
        ((self.format.width / f) & !1, (self.format.height / f) & !1)
    }

    /// Only the frame's statistics (as [`Self::process`] gathers them), for a frame whose
    /// picture is made of windows alone: the front end on the quad rows they sample.
    pub fn statistics(
        &mut self,
        input: &[u8],
        stride: usize,
    ) -> Result<Option<IspStats>, IspError> {
        let src = self.source(input, stride)?;
        if !self.statistics || self.prepared.stats.is_none() {
            return Ok(None);
        }
        let quad_rows = self.format.height as usize / 2;
        let acc = self.stats_rows(&src, 0..quad_rows, None);
        Ok(self.finish(acc))
    }

    /// `acc` with the statistics of `quad_rows` added (gathered on the first worker).
    fn stats_rows(
        &mut self,
        src: &Source<'_>,
        quad_rows: core::ops::Range<usize>,
        acc: Option<StatsAccum>,
    ) -> Option<StatsAccum> {
        let p = &self.prepared;
        let w = worker_mut(&mut self.workers[0]);
        w.begin_frame(p, true);
        w.begin_band();
        let g = Geom::frame(p.width, Scale::Half, true);
        for qy in quad_rows {
            w.stats_pair(p, src, &g, 2 * qy);
        }
        let part = w.stats.take()?;
        Some(match acc {
            Some(mut acc) => {
                acc.merge(&part);
                w.spare_stats = Some(part);
                acc
            }
            None => part,
        })
    }

    /// The statistics of `acc`, in the buffers of a recycled result if there is one
    /// ([`Self::recycle_stats`]); the accumulator goes back to the first worker.
    fn finish(&mut self, acc: Option<StatsAccum>) -> Option<IspStats> {
        let acc = acc?;
        let p = &self.prepared;
        let mut out = self.spare_stats.take().unwrap_or_default();
        acc.finish_into(p.stats.as_ref()?, p.channel_gains, &mut out);
        worker_mut(&mut self.workers[0]).stats = Some(acc);
        Some(out)
    }

    /// Hands a frame's statistics back when done with them: the next frame's are written
    /// into their buffers, so a frame with statistics allocates nothing.
    pub fn recycle_stats(&mut self, stats: IspStats) {
        self.spare_stats = Some(stats);
    }

    /// The input checked against the format.
    fn source<'a>(&self, input: &'a [u8], stride: usize) -> Result<Source<'a>, IspError> {
        let (w, h) = (self.format.width as usize, self.format.height as usize);
        let row = self.format.min_stride();
        if stride < row || input.len() < stride * (h - 1) + row {
            return Err(IspError::InputTooShort(format!(
                "{} bytes with stride {stride} for {w}x{h} {:?} (rows of {row} bytes)",
                input.len(),
                self.format.packing
            )));
        }
        Ok(Source {
            data: input,
            stride,
            packing: self.format.packing,
            uncached: self.uncached_input,
        })
    }

    /// `oh` output rows of `g` into `out`: through the output stages when they are on, else the
    /// pipeline alone. The statistics when `g` gathers them and the parameters ask.
    fn run(
        &mut self,
        src: &Source<'_>,
        g: Geom,
        oh: usize,
        out: OutputBuffers<'_>,
    ) -> Result<Option<StatsAccum>, IspError> {
        if self.post_on() {
            let ow = g.ow;
            return self.run_post(src, g, oh, (ow, oh), Crop { x0: 0, y0: 0 }, out);
        }
        self.run_pipeline(src, g, oh, out)
    }

    /// Whether the output stages run (never without the `post` feature, so their code stays out).
    fn post_on(&self) -> bool {
        cfg!(feature = "post") && self.prepared.post.is_some()
    }

    /// The output stages: the pipeline's RGB picture of `g` (`picture_h` rows), denoised and
    /// sharpened in planes, then `cw` x `ch` of it at `crop` written into `out`, in bands on the
    /// threads.
    fn run_post(
        &mut self,
        src: &Source<'_>,
        g: Geom,
        picture_h: usize,
        (cw, ch): (usize, usize),
        crop: Crop,
        out: OutputBuffers<'_>,
    ) -> Result<Option<StatsAccum>, IspError> {
        out.validate(cw, ch)?;
        if matches!(out.kind(), Kind::Nv12 | Kind::I420)
            && (!cw.is_multiple_of(2) || !ch.is_multiple_of(2))
        {
            return Err(IspError::Unsupported(format!(
                "4:2:0 output of odd size {cw}x{ch}"
            )));
        }
        let (w, h) = (g.ow, picture_h);
        let threads = self.thread_count();
        let band = band_rows(h, threads);
        let [mut a, mut b] = core::mem::take(&mut self.post_scratch.planes);
        a.resize(3 * w * h, 0);
        b.resize(3 * w * h, 0);
        let acc = self.run_pipeline_ycbcr(src, g, h, &mut a)?;
        let p = &self.prepared;
        let post = p.post.as_ref().expect("output stages on");
        // `in_b[k]`: plane `k`'s current data sits in `b` (otherwise `a`), so untouched planes
        // never pay a memcpy across denoise or sharpen.
        let mut in_b = [false; 3];
        if post.denoises() {
            run_jobs_of!(
                self,
                threads,
                post::bands(&mut b, w, h, band),
                |mut band: Band<'_>| post::denoise_band(post, &a, w, h, &mut band),
            );
            in_b[0] = post.denoises_luma();
            if post.denoises_chroma() {
                in_b[1] = true;
                in_b[2] = true;
            }
        }
        if post.sharpens() {
            let (dst, src_planes) = if in_b[0] { (&mut a, &b) } else { (&mut b, &a) };
            run_jobs_of!(
                self,
                threads,
                post::bands(dst, w, h, band),
                |mut band: Band<'_>| post::sharpen_band(post, src_planes, w, h, &mut band),
            );
            in_b[0] = !in_b[0];
        }
        let plane = w * h;
        let planes: [&[u8]; 3] = [
            if in_b[0] { &b[..plane] } else { &a[..plane] },
            if in_b[1] {
                &b[plane..2 * plane]
            } else {
                &a[plane..2 * plane]
            },
            if in_b[2] {
                &b[2 * plane..3 * plane]
            } else {
                &a[2 * plane..3 * plane]
            },
        ];
        let out_bands = out.into_bands(band_rows(ch, threads), ch);
        let rows_per_band = band_rows(ch, threads);
        run_jobs_of!(self, threads, out_bands.enumerate(), |(k, out): (
            usize,
            OutputBuffers<'_>
        )| {
            let o0 = k * rows_per_band;
            let rows = rows_per_band.min(ch - o0);
            post::write_output(&post.out, planes, (w, h), &crop, (cw, o0, rows), out);
        },);
        self.post_scratch = PostScratch { planes: [a, b] };
        Ok(acc)
    }

    /// `oh` rows of `g` directly into planar JFIF YCbCr (`planes_buf`, `3 * ow * oh`), skipping
    /// the intermediate interleaved RGB24 buffer and its read-back pass.
    #[cfg(feature = "post")]
    fn run_pipeline_ycbcr(
        &mut self,
        src: &Source<'_>,
        g: Geom,
        oh: usize,
        planes_buf: &mut [u8],
    ) -> Result<Option<StatsAccum>, IspError> {
        let ow = g.ow;
        let stats = g.stats && self.statistics;
        let p = &self.prepared;
        let threads = self.thread_count();
        let bands = band_rows(oh, threads);
        let outs = post::bands(planes_buf, ow, oh, bands);
        let used = threads.min(outs.len()).max(1);
        if self.workers.len() < used {
            self.workers.resize_with(used, Default::default);
        }
        let workers = &mut self.workers[..used];
        for w in workers.iter_mut() {
            worker_mut(w).begin_frame(p, stats);
        }
        let g = &g;
        if used <= 1 {
            let w = worker_mut(&mut workers[0]);
            for b in outs {
                w.run_ycbcr_band(p, src, g, b.y0, b.rows, b.planes);
            }
        } else {
            #[cfg(feature = "std")]
            {
                let pool = match &mut self.pool {
                    Some(pool) if pool.helpers() + 1 >= used => pool,
                    slot => {
                        let mut pool = Pool::new(threads - 1);
                        pool.set_report(self.stall.clone());
                        slot.insert(pool)
                    }
                };
                let jobs = Mutex::new(outs.enumerate());
                let workers = &*workers;
                let pool = &*pool;
                pool.run(used, &|t| {
                    let mut w = workers[t].lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        let job = jobs.lock().unwrap_or_else(|e| e.into_inner()).next();
                        let Some((k, b)) = job else { break };
                        pool.claim(t, k);
                        w.run_ycbcr_band(p, src, g, b.y0, b.rows, b.planes);
                    }
                });
            }
        }
        Ok(p.stats.as_ref().filter(|_| stats).map(|_| {
            let mut ws = self.workers[..used].iter_mut().map(worker_mut);
            let first = ws.next().expect("one worker at least");
            let mut acc = first.stats.take().expect("stats prepared");
            for w in ws {
                acc.merge(w.stats.as_ref().expect("stats prepared"));
            }
            acc
        }))
    }

    /// `oh` output rows of `g` into `out`, in bands on the threads; the statistics when `g`
    /// gathers them and the parameters ask.
    fn run_pipeline(
        &mut self,
        src: &Source<'_>,
        g: Geom,
        oh: usize,
        out: OutputBuffers<'_>,
    ) -> Result<Option<StatsAccum>, IspError> {
        let ow = g.ow;
        out.validate(ow, oh)?;
        if matches!(out.kind(), Kind::Nv12 | Kind::I420)
            && (!ow.is_multiple_of(2) || !oh.is_multiple_of(2))
        {
            return Err(IspError::Unsupported(format!(
                "4:2:0 output of odd size {ow}x{oh}"
            )));
        }
        let stats = g.stats && self.statistics;
        let p = &self.prepared;
        let threads = self.thread_count();
        let bands = band_rows(oh, threads);
        let outs = out.into_bands(bands, oh);
        let used = threads.min(outs.len()).max(1);
        if self.workers.len() < used {
            self.workers.resize_with(used, Default::default);
        }
        let workers = &mut self.workers[..used];
        for w in workers.iter_mut() {
            worker_mut(w).begin_frame(p, stats);
        }
        let g = &g;
        if used <= 1 {
            let w = worker_mut(&mut workers[0]);
            for (k, o) in outs.enumerate() {
                let o0 = k * bands;
                w.run_band(p, src, g, o0, bands.min(oh - o0), o);
            }
        } else {
            // Without std there is one thread (`thread_count`): this is the std build.
            #[cfg(feature = "std")]
            {
                let pool = match &mut self.pool {
                    Some(pool) if pool.helpers() + 1 >= used => pool,
                    slot => {
                        let mut pool = Pool::new(threads - 1);
                        pool.set_report(self.stall.clone());
                        slot.insert(pool)
                    }
                };
                // Bands are claimed in order by whichever thread is free.
                let jobs = Mutex::new(outs.enumerate());
                let workers = &*workers;
                let pool = &*pool;
                pool.run(used, &|t| {
                    let mut w = workers[t].lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        let job = jobs.lock().unwrap_or_else(|e| e.into_inner()).next();
                        let Some((k, out)) = job else { break };
                        pool.claim(t, k);
                        let o0 = k * bands;
                        w.run_band(p, src, g, o0, bands.min(oh - o0), out);
                    }
                });
            }
        }
        Ok(p.stats.as_ref().filter(|_| stats).map(|_| {
            let mut ws = self.workers[..used].iter_mut().map(worker_mut);
            let first = ws.next().expect("one worker at least");
            // Taken, not cloned: `finish` gives it back.
            let mut acc = first.stats.take().expect("stats prepared");
            for w in ws {
                acc.merge(w.stats.as_ref().expect("stats prepared"));
            }
            acc
        }))
    }

    /// Threads processing a frame.
    fn thread_count(&self) -> usize {
        #[cfg(feature = "std")]
        {
            match self.threads {
                0 => std::thread::available_parallelism().map_or(1, |n| n.get()),
                n => n,
            }
        }
        #[cfg(not(feature = "std"))]
        {
            1
        }
    }
}

/// Run `f` on each job: on the pool's threads when there are several and `std` is on, else in
/// turn. A job writes its own rows of a picture, so the jobs are independent; threads take the
/// next one from `jobs` as they come free, so a frame allocates nothing for them.
#[cfg(feature = "std")]
fn run_jobs<T>(
    pool: &mut Option<Pool>,
    stall: &Option<StallReport>,
    threads: usize,
    jobs: impl ExactSizeIterator<Item = T> + Send,
    f: impl Fn(T) + Sync,
) {
    let used = threads.min(jobs.len()).max(1);
    if used <= 1 {
        jobs.for_each(f);
        return;
    }
    let pool = match pool {
        Some(pool) if pool.helpers() + 1 >= used => pool,
        slot => {
            let mut pool = Pool::new(threads - 1);
            pool.set_report(stall.clone());
            slot.insert(pool)
        }
    };
    let jobs = Mutex::new(jobs);
    pool.run(used, &|_| {
        loop {
            let job = jobs.lock().unwrap_or_else(|e| e.into_inner()).next();
            let Some(job) = job else { break };
            f(job);
        }
    });
}

/// [`run_jobs`] without `std`: in turn.
#[cfg(not(feature = "std"))]
fn run_jobs<T>(_threads: usize, jobs: impl Iterator<Item = T>, f: impl Fn(T)) {
    jobs.for_each(f);
}

/// Output rows per band: all of them on one thread, else two bands per thread (claimed by
/// whichever thread is free, so a thread the system delays holds up less of the frame).
fn band_rows(oh: usize, threads: usize) -> usize {
    if threads <= 1 {
        return oh;
    }
    oh.div_ceil(2 * threads).next_multiple_of(2).max(2)
}

fn output_size(format: &RawFormat, scale: Scale) -> (u32, u32) {
    match scale {
        Scale::Full => (format.width, format.height),
        Scale::Half => (format.width / 2, format.height / 2),
    }
}

/// Process one frame with a throwaway [`SoftIsp`]; to process a stream, keep a `SoftIsp`.
pub fn process(
    format: RawFormat,
    params: &IspParams,
    input: &[u8],
    stride: usize,
    scale: Scale,
    out: OutputBuffers<'_>,
) -> Result<Option<IspStats>, IspError> {
    SoftIsp::new(format, params.clone())?.process(input, stride, scale, out)
}

#[cfg(all(test, feature = "post"))]
mod post_e2e_tests {
    use super::*;
    use crate::format::{CfaPattern, RawPacking};
    use crate::params::{ChromaDenoise, Denoise, LumaDenoise, Sharpen, YuvMatrix};
    use alloc::vec;

    #[test]
    fn run_post_plane_tracking_and_direct_yuv_match_combinations() {
        let (w, h) = (16usize, 12usize);
        let fmt = RawFormat::new(w as u32, h as u32, CfaPattern::Rggb, RawPacking::U8);
        let raw: Vec<u8> = (0..w * h).map(|i| ((i * 29 + 17) % 256) as u8).collect();
        let luma = LumaDenoise {
            constant: 200.0,
            slope: 4.0,
            strength: 0.5,
        };
        let chroma = ChromaDenoise {
            threshold: 400.0,
            strength: 0.5,
        };
        let sharpen = Sharpen {
            amount: 0.4,
            threshold: 2.0,
            limit: 12.0,
        };

        for (use_luma, use_chroma, use_sharpen) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
            (true, false, true),
            (false, true, true),
            (true, true, true),
        ] {
            for matrix in [YuvMatrix::Bt601Full, YuvMatrix::Bt709Limited] {
                let params = IspParams {
                    denoise: (use_luma || use_chroma).then(|| Denoise {
                        luma: use_luma.then_some(luma),
                        chroma: use_chroma.then_some(chroma),
                    }),
                    sharpen: use_sharpen.then_some(sharpen),
                    yuv: matrix,
                    ..IspParams::default()
                };
                let mut isp = SoftIsp::new(fmt, params).expect("isp");
                let mut nv12_y = vec![0u8; w * h];
                let mut nv12_uv = vec![0u8; w * (h / 2)];
                isp.process(
                    &raw,
                    w,
                    Scale::Full,
                    OutputBuffers::Nv12 {
                        y: &mut nv12_y,
                        y_stride: w,
                        uv: &mut nv12_uv,
                        uv_stride: w,
                    },
                )
                .expect("nv12");
                let mut i420_y = vec![0u8; w * h];
                let mut i420_u = vec![0u8; (w / 2) * (h / 2)];
                let mut i420_v = vec![0u8; (w / 2) * (h / 2)];
                isp.process(
                    &raw,
                    w,
                    Scale::Full,
                    OutputBuffers::I420 {
                        y: &mut i420_y,
                        y_stride: w,
                        u: &mut i420_u,
                        u_stride: w / 2,
                        v: &mut i420_v,
                        v_stride: w / 2,
                    },
                )
                .expect("i420");
                assert_eq!(nv12_y, i420_y);
                for i in 0..(w / 2) * (h / 2) {
                    assert_eq!(nv12_uv[2 * i], i420_u[i]);
                    assert_eq!(nv12_uv[2 * i + 1], i420_v[i]);
                }
            }
        }
    }
}
