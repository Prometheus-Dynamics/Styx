//! The live job path: one frame's back-end job posted on `camera.isp/1` and completed on its
//! output streams, in the sequence the library's README gives for the reference board
//! (`drivers/pisp/README.md`, "Running a job live").
//!
//! [`LiveIsp::open`] does the setup: the ISP's input and outputs are described
//! (`set_input`, `set_output` for each output), its streams are opened by the names the ISP
//! gives (`config`, `input`, `output0`, `output1`; writable, so their buffers can be written),
//! temporal denoise's buffers are enabled when the geometry has them, and the ISP starts.
//!
//! [`LiveIsp::post`] runs one frame. The configuration is built by [`BackEndBuilder`] and written
//! into one of the two config buffers, the raw frame is copied into a free input buffer (the one
//! copy the README's sequence needs), and the job is posted naming them and the two output
//! buffers. Two config buffers alternate: a frame posted while both are in flight is refused with
//! [`PispError::Busy`] and nothing is changed. [`LiveIsp::wait`] returns the frames whose jobs
//! have completed on both outputs, as [`FrameLease`]s over the output buffers: nothing is copied
//! on the way out. A buffer a lease holds is never named by a job.
//!
//! Copies: the input write is a [`FrameLease::copy_into`], counted by `styx_frame::COPY_INTO`
//! and by [`LiveIsp::input_copies`]. The output frames and the config buffer are not copied: the
//! config is encoded straight into its buffer.
//!
//! Lent input: when the ISP takes one (`IspInfo::input_lend`) and the caller named the upstream
//! output-0 pool with [`LiveIsp::lend_from`], a raw frame from that pool is not copied: the job
//! names its buffer (`input_lent`, `lent_buffer`) and the frame's lease is kept until the job
//! completes, so the buffer is not refilled under the ISP. A lend Lemnos refuses for one frame (the
//! job ends `not-lent`, `identity-mismatch`, `busy`, ...) is posted again with the copy, once, and
//! counted in [`LiveIsp::lend_fallbacks`]: the frame is never dropped. The input buffer the copy
//! needs is held from the first post, so the copy always has one.
//!
//! Untested on board (H1). The sequence is the README's; the simulated backend tests check it
//! against a simulated ISP that parses the job with the contract's codec (`tests/live_sim.rs`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use lemnos_contract_camera_isp::{
    CameraIsp, Counters, IspInput, IspOutput, MAX_LENT_SOURCES, MAX_STREAM_NAME, OutputLayout,
};
use lemnos_contract_camera_receiver::BayerOrder as ContractBayer;
use lemnos_contract_isp_pisp::{IspPisp, LAYOUT_BACK_END, OUTPUT_BACK_END_0, OUTPUT_BACK_END_1};
use lemnos_core::Status;
use styx_aaa::BayerStats;
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, FrameLease, FramePool, Layouts, PlaneLayout};
use styx_lemnos::pisp::uapi::{BayerOrder, BeTilesConfig, ImageFormatConfig, Wire, image_format};
use styx_lemnos::{Client, Completion, DeviceEntry, HeldFrame, JobStream, open_job_stream};
use styx_settings::IspSettings;

use crate::PispError;
use crate::back_end::{BackEndBuilder, Geometry, image_layouts};
use crate::input::InputForm;
use crate::job::{JOB_CAPACITY, back_end_job, encode_job};

/// The ISP's output numbers for the two back-end outputs (`camera.isp/1`).
const OUTPUTS: [u8; 2] = [OUTPUT_BACK_END_0, OUTPUT_BACK_END_1];

/// Config buffers that alternate: a job's configuration is not written again until its job has
/// completed.
const CONFIG_BUFFERS: usize = 2;

/// How long one poll of an output stream waits before the other is looked at.
const POLL: Duration = Duration::from_millis(2);

/// A completed frame: the job's identity, the time the frame was made and its two outputs.
#[derive(Debug)]
pub struct LiveJob {
    pub identity: u64,
    pub timestamp_ns: u64,
    /// Output 0 (full size) and output 1, as leases over their buffers. Dropping a lease gives
    /// its buffer back for a later job.
    pub outputs: [FrameLease<()>; 2],
}

/// How a posted job ended ([`LiveIsp::wait_any`]).
#[derive(Debug)]
pub enum Ended {
    /// It completed on both outputs.
    Done(LiveJob),
    /// The ISP refused it or its time ran out, for `reason` (Lemnos's word for it). `input` is the
    /// raw frame as it was put into the input buffer (see [`LiveIsp::set_input_form`]), held until
    /// dropped, so the caller can make the frame another way; `None` when no input form is set.
    Refused {
        identity: u64,
        timestamp_ns: u64,
        reason: String,
        code: styx_lemnos::JobReason,
        input: Option<FrameLease<()>>,
    },
}

/// A job posted and not yet complete.
#[derive(Debug)]
struct Flight<M> {
    identity: u64,
    config: usize,
    /// The input buffer: written for a copied job, held unwritten for a lent one (the copy's,
    /// should the lend be refused). `None` when the ISP is lend-only (no `"input"` stream declared)
    /// and the frame was lent directly from the upstream pool.
    input: Option<usize>,
    outputs: [usize; 2],
    done: [Option<FrameLease<()>>; 2],
    timestamp_ns: u64,
    /// The raw frame's lease while its buffer is lent to the job; `None` for a copied job.
    lent: Option<FrameLease<M>>,
    /// The lend was refused and the copy is not posted yet (the job ring was full).
    copy_owed: bool,
}

/// The live back end: see the module documentation.
pub struct LiveIsp<M = ()> {
    isp: lemnos_core::Bound<dyn CameraIsp, lemnos_client::RemoteCaller>,
    config: JobStream<()>,
    /// `None` when the ISP is lend-only (`lend = "output0"`, no `"input"` stream declared).
    input: Option<JobStream<()>>,
    outputs: [JobStream<()>; 2],
    input_layouts: Layouts,
    output_media: [MediaFormat; 2],
    output_layouts: [Layouts; 2],
    geometry: Geometry,
    raw_format: Option<MediaFormat>,
    builder: BackEndBuilder,
    /// Generation of the serialized `BeTilesConfig` currently stored in each read-only config
    /// buffer (`None` until written or after a geometry change).
    config_gen: [Option<u64>; CONFIG_BUFFERS],
    /// Most recently used config buffer index (avoided on miss so alternating cameras keep both
    /// config DMA buffers hot).
    last_config: usize,
    /// Number of times a config buffer was written and DMA-synced.
    config_writes: u64,
    /// Precomputed `FrameEntry` format/layouts for config DMA buffer writes.
    config_format: MediaFormat,
    config_layouts: Layouts,
    flights: Vec<Flight<M>>,
    input_busy: Vec<bool>,
    output_busy: [Vec<bool>; 2],
    timeout: Duration,
    /// The clock the timeout is measured on ([`Self::set_clock`]); `None`: wall time.
    clock: Option<JobClock>,
    input_copies: usize,
    /// Frames this session did not post because a buffer Styx picks was not free (the config, the
    /// input or an output). Nothing was sent, so the ISP never saw them (see [`LiveIsp::post`]).
    starved: u64,
    /// Frames Styx posted that the job stream refused: its job ring was full, so the post returned
    /// `false` and nothing was queued. Not a Lemnos counter: the Lemnos `refused` stat counts only
    /// jobs that starved for a buffer the driver picks, and this path picks its own.
    posts_refused: u64,
    /// Whether the ISP takes a lent input (`IspInfo::input_lend`).
    input_lend: bool,
    /// Number of upstream lend sources advertised by `IspInfo::lent_sources` (at least 1 when
    /// `input_lend` is true, 0 otherwise).
    lent_sources: u8,
    /// Upstream output-0 pools whose frames are lent rather than copied, indexed by `lent_source`
    /// ([`LiveIsp::lend_from`], [`LiveIsp::lend_from_source`]).
    upstreams: [Option<FramePool<M>>; MAX_LENT_SOURCES],
    lent: u64,
    lend_fallbacks: u64,
    /// How raw frames go into the input buffer ([`LiveIsp::set_input_form`]); `None`: the raw is
    /// already the input's 16-bit form and is copied as it is.
    form: Option<InputForm>,
    /// What the input buffer holds after the pass, for a refused job's input lease.
    input_media: Option<MediaFormat>,
    /// One row of unpacked samples, sized once by `set_input_form`.
    row: Vec<u16>,
    /// Raw statistics counted in the input pass ([`LiveIsp::count_statistics`]), and the identity
    /// of the frame they are of.
    stats: Option<BayerStats>,
    stats_of: Option<u64>,
    /// The next input pass leaves the statistics out ([`LiveIsp::count_next`]).
    stats_skip: bool,
}

impl<M> std::fmt::Debug for LiveIsp<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveIsp")
            .field("config", &self.config.name())
            .field("input", &self.input.as_ref().map(JobStream::name))
            .field("in_flight", &self.flights.len())
            .field("input_copies", &self.input_copies)
            .field("lent", &self.lent)
            .field("lend_fallbacks", &self.lend_fallbacks)
            .finish()
    }
}

/// A clock for the job timeout ([`LiveIsp::set_clock`]): monotonic time since some start.
pub type JobClock = Arc<dyn Fn() -> Duration + Send + Sync>;

/// The longest a [`LiveIsp::wait`] waits on a clock of its own ([`LiveIsp::set_clock`]), in wall
/// time: a stopped clock (a test's) ends a stalled wait here instead of never.
pub const WALL_CAP: Duration = Duration::from_secs(10);
/// How many looks of a wait on its own clock go by between reads of that clock: each look waits
/// up to 2 ms for a completion, so the timeout is kept within 8 ms.
const CLOCK_EVERY: u32 = 4;
/// How many looks of a wait on its own clock go by between looks at [`WALL_CAP`] (at least every
/// 128 ms).
const WALL_CAP_EVERY: u32 = 64;

impl<M> LiveIsp<M> {
    /// Sets up `device` (a `camera.isp/1` device with the PiSP back end) for `geometry`, and
    /// starts it. `timeout` bounds a [`Self::wait`] for the frames of posted jobs.
    pub fn open(
        client: &Client,
        device: &DeviceEntry,
        geometry: &Geometry,
        timeout: Duration,
    ) -> Result<Self, PispError> {
        let builder = BackEndBuilder::new(geometry)?;
        let mut isp = client
            .open::<dyn CameraIsp>(&device.name)
            .map_err(|e| setup(format!("{}: {e:?}", device.name)))?;
        let input = geometry.input;
        isp.set_input(IspInput {
            width: u32::from(input.width),
            height: u32::from(input.height),
            bit_depth: if input.format & image_format::BPS_MASK == image_format::BPS_8 {
                8
            } else {
                16
            },
            bayer: contract_bayer(geometry.bayer)?,
        })
        .map_err(|e| {
            if e == Status::BUSY {
                PispError::Busy("set_input returned Status::BUSY")
            } else {
                setup(format!("set_input: {e:?}"))
            }
        })?;
        let mut layouts = [None, None];
        for (k, layout) in layouts.iter_mut().enumerate() {
            let image = builder.image(k);
            let fourcc = geometry.outputs[k].media.code;
            let out: OutputLayout = isp
                .set_output(
                    OUTPUTS[k],
                    IspOutput {
                        width: u32::from(image.width),
                        height: u32::from(image.height),
                        fourcc: fourcc.to_u32(),
                        pad_bytes: 0,
                    },
                )
                .map_err(|e| {
                    if e == Status::BUSY {
                        PispError::Busy("set_output returned Status::BUSY")
                    } else {
                        setup(format!("set_output {k}: {e:?}"))
                    }
                })?;
            let bytes = image_bytes(&image)?;
            if u64::from(out.size) < bytes {
                return Err(setup(format!(
                    "output {k} needs {bytes} bytes, the ISP gives {}",
                    out.size
                )));
            }
            *layout = Some(builder.layouts(k)?);
        }
        let output_layouts = [layouts[0].expect("set"), layouts[1].expect("set")];

        let info = isp.info().map_err(|e| setup(format!("info: {e:?}")))?;
        let input_lend = info.input_lend;
        let lent_sources = if input_lend {
            info.lent_sources.max(1).min(MAX_LENT_SOURCES as u8)
        } else {
            0
        };

        let config_name = stream_name(|b| isp.config_stream(b))?;
        let input_name = optional_input_stream_name(input_lend, |b| isp.input_stream(b))?;
        let out_names = [
            stream_name(|b| isp.output_stream(OUTPUTS[0], b))?,
            stream_name(|b| isp.output_stream(OUTPUTS[1], b))?,
        ];
        let config = open_stream(client, device, &config_name, "config")?;
        if config.buffers() < CONFIG_BUFFERS || config.buffer_bytes() < BeTilesConfig::SIZE {
            return Err(setup(format!(
                "config stream: {} buffers of {} bytes; the job alternates two of {} bytes",
                config.buffers(),
                config.buffer_bytes(),
                BeTilesConfig::SIZE
            )));
        }
        if config.job_bytes() < JOB_CAPACITY {
            return Err(setup(format!(
                "config stream: jobs of {} bytes, a job takes {JOB_CAPACITY}",
                config.job_bytes()
            )));
        }
        let input_bytes = image_bytes(&input)?;
        let (input_stream, input_buffers) = match input_name {
            Some(name) => {
                let s = open_stream(client, device, &name, "input")?;
                if s.buffer_bytes() < input_bytes as usize {
                    return Err(setup(format!(
                        "input stream: buffers of {} bytes, a frame takes {input_bytes}",
                        s.buffer_bytes()
                    )));
                }
                let n = s.buffers();
                (Some(s), n)
            }
            None => (None, 0),
        };
        let [n0, n1] = &out_names;
        let outputs = [
            open_stream(client, device, n0, "output0")?,
            open_stream(client, device, n1, "output1")?,
        ];
        for (k, s) in outputs.iter().enumerate() {
            if s.buffer_bytes() < image_bytes(&builder.image(k))? as usize {
                return Err(setup(format!("output {k} stream: buffers too small")));
            }
        }
        let out_buffers = [outputs[0].buffers(), outputs[1].buffers()];

        if let Some(tdn) = geometry.tdn {
            let mut pisp = client
                .open::<dyn IspPisp>(&device.name)
                .map_err(|e| setup(format!("{}: isp.pisp/1: {e:?}", device.name)))?;
            let compressed = image_format::is_compressed(tdn.format);
            pisp.enable_temporal_denoise(compressed)
                .map_err(|e| setup(format!("enable_temporal_denoise: {e:?}")))?;
        }
        isp.start().map_err(|e| setup(format!("start: {e:?}")))?;
        let config_layouts = Layouts::new(&[PlaneLayout::new(
            0,
            BeTilesConfig::SIZE,
            BeTilesConfig::SIZE,
        )])
        .ok_or_else(|| setup("config layout".to_string()))?;
        let config_format = MediaFormat::with_defaults(
            FourCc::GREY,
            Resolution::new(BeTilesConfig::SIZE as u32, 1).expect("non-empty"),
        );
        let output_media = [geometry.outputs[0].media, geometry.outputs[1].media];
        Ok(Self {
            isp,
            config,
            input: input_stream,
            outputs,
            input_layouts: image_layouts(&input)?,
            output_media,
            output_layouts,
            geometry: *geometry,
            raw_format: None,
            builder,
            config_gen: [None; CONFIG_BUFFERS],
            last_config: 0,
            config_writes: 0,
            config_format,
            config_layouts,
            flights: Vec::with_capacity(CONFIG_BUFFERS),
            input_busy: vec![false; input_buffers],
            output_busy: [vec![false; out_buffers[0]], vec![false; out_buffers[1]]],
            timeout,
            clock: None,
            input_copies: 0,
            starved: 0,
            posts_refused: 0,
            input_lend,
            lent_sources,
            upstreams: [const { None }; MAX_LENT_SOURCES],
            lent: 0,
            lend_fallbacks: 0,
            form: None,
            input_media: None,
            row: Vec::new(),
            stats: None,
            stats_of: None,
            stats_skip: false,
        })
    }

    /// Sets the two outputs to `geometry`'s on the open ISP: the jobs in flight are waited for (and
    /// their frames dropped), the ISP is stopped, its outputs set and started again, on the same
    /// device and streams. The input must be the one it was opened for. Opening the ISP again
    /// instead would end its streams and open new ones; this keeps the session.
    ///
    /// On an error the outputs before are set again where the ISP takes them; the error says
    /// whether it runs.
    pub fn set_outputs(&mut self, geometry: &Geometry) -> Result<(), PispError> {
        if image_layouts(&geometry.input)? != self.input_layouts {
            return Err(setup(
                "set_outputs: the geometry's input is not the one the ISP was opened for".into(),
            ));
        }
        // Checked before anything stops: the library takes the geometry and the streams' buffers
        // hold each output.
        let builder = BackEndBuilder::new(geometry)?;
        let mut layouts = [None, None];
        for (k, layout) in layouts.iter_mut().enumerate() {
            let bytes = image_bytes(&builder.image(k))?;
            if self.outputs[k].buffer_bytes() < bytes as usize {
                return Err(setup(format!(
                    "output {k} needs {bytes} bytes, the stream's buffers hold {}",
                    self.outputs[k].buffer_bytes()
                )));
            }
            *layout = Some(builder.layouts(k)?);
        }
        while !self.flights.is_empty() {
            match self.wait_any() {
                Ok(_) => {}
                Err(e) => return Err(e),
            }
        }
        self.isp
            .stop()
            .map_err(|e| setup(format!("set_outputs: stop: {e:?}")))?;
        let set = |isp: &mut lemnos_core::Bound<dyn CameraIsp, lemnos_client::RemoteCaller>,
                   b: &BackEndBuilder,
                   media: [MediaFormat; 2]|
         -> Result<(), PispError> {
            for k in 0..2 {
                let image = b.image(k);
                let out: OutputLayout = isp
                    .set_output(
                        OUTPUTS[k],
                        IspOutput {
                            width: u32::from(image.width),
                            height: u32::from(image.height),
                            fourcc: media[k].code.to_u32(),
                            pad_bytes: 0,
                        },
                    )
                    .map_err(|e| {
                        if e == Status::BUSY {
                            PispError::Busy("set_output returned Status::BUSY")
                        } else {
                            setup(format!("set_output {k}: {e:?}"))
                        }
                    })?;
                let bytes = image_bytes(&image)?;
                if u64::from(out.size) < bytes {
                    return Err(setup(format!(
                        "output {k} needs {bytes} bytes, the ISP gives {}",
                        out.size
                    )));
                }
            }
            Ok(())
        };
        let media = [geometry.outputs[0].media, geometry.outputs[1].media];
        if let Err(e) = set(&mut self.isp, &builder, media) {
            // The outputs before, which the ISP ran with.
            let restored = set(&mut self.isp, &self.builder, self.output_media)
                .and_then(|()| self.isp.start().map_err(|e| setup(format!("start: {e:?}"))));
            return Err(match restored {
                Ok(()) => setup(format!("{e}; the outputs before run")),
                Err(again) => setup(format!("{e}; the outputs before did not start: {again}")),
            });
        }
        self.isp
            .start()
            .map_err(|e| setup(format!("set_outputs: start: {e:?}")))?;
        self.builder = builder;
        self.config_gen = [None; CONFIG_BUFFERS];
        self.geometry = *geometry;
        self.output_media = media;
        self.output_layouts = [layouts[0].expect("set"), layouts[1].expect("set")];
        Ok(())
    }

    /// The geometry this ISP is currently configured for.
    pub const fn active_geometry(&self) -> &Geometry {
        &self.geometry
    }

    /// Bytes each buffer of output `k` holds, for checking whether another geometry fits the open
    /// stream.
    pub fn output_buffer_bytes(&self, k: usize) -> Option<usize> {
        self.outputs.get(k).map(JobStream::buffer_bytes)
    }

    /// Reconfigures both input and outputs to `geometry` and `raw` on the same open ISP session
    /// (a no-op when they already match; calls [`Self::set_outputs`] when only outputs differ).
    pub fn set_geometry(
        &mut self,
        geometry: &Geometry,
        raw: &MediaFormat,
    ) -> Result<(), PispError> {
        if self.geometry == *geometry && self.raw_format == Some(*raw) {
            return Ok(());
        }
        let same_input = self.geometry.input == geometry.input
            && self.geometry.bayer == geometry.bayer
            && self.geometry.tdn == geometry.tdn
            && self.geometry.slice_at == geometry.slice_at;
        if same_input {
            if self.geometry != *geometry {
                self.set_outputs(geometry)?;
            }
            if self.raw_format != Some(*raw) {
                self.set_input_form(raw)?;
            }
            return Ok(());
        }
        let builder = BackEndBuilder::new(geometry)?;
        let input_bytes = image_bytes(&geometry.input)?;
        if let Some(input) = self.input.as_ref()
            && input.buffer_bytes() < input_bytes as usize
        {
            return Err(setup(format!(
                "input stream: buffers of {} bytes, a frame takes {input_bytes}",
                input.buffer_bytes()
            )));
        }
        let mut out_layouts = [None, None];
        for (k, layout) in out_layouts.iter_mut().enumerate() {
            let bytes = image_bytes(&builder.image(k))?;
            if self.outputs[k].buffer_bytes() < bytes as usize {
                return Err(setup(format!(
                    "output {k} needs {bytes} bytes, the stream's buffers hold {}",
                    self.outputs[k].buffer_bytes()
                )));
            }
            *layout = Some(builder.layouts(k)?);
        }
        let input_layouts = image_layouts(&geometry.input)?;
        while !self.flights.is_empty() {
            self.wait_any()?;
        }
        self.isp
            .stop()
            .map_err(|e| setup(format!("set_geometry: stop: {e:?}")))?;
        let input = geometry.input;
        let apply = |isp: &mut lemnos_core::Bound<dyn CameraIsp, lemnos_client::RemoteCaller>,
                     g: &Geometry,
                     b: &BackEndBuilder|
         -> Result<(), PispError> {
            isp.set_input(IspInput {
                width: u32::from(g.input.width),
                height: u32::from(g.input.height),
                bit_depth: if g.input.format & image_format::BPS_MASK == image_format::BPS_8 {
                    8
                } else {
                    16
                },
                bayer: contract_bayer(g.bayer)?,
            })
            .map_err(|e| setup(format!("set_input: {e:?}")))?;
            for k in 0..2 {
                let image = b.image(k);
                let out: OutputLayout = isp
                    .set_output(
                        OUTPUTS[k],
                        IspOutput {
                            width: u32::from(image.width),
                            height: u32::from(image.height),
                            fourcc: g.outputs[k].media.code.to_u32(),
                            pad_bytes: 0,
                        },
                    )
                    .map_err(|e| {
                        if e == Status::BUSY {
                            PispError::Busy("set_output returned Status::BUSY")
                        } else {
                            setup(format!("set_output {k}: {e:?}"))
                        }
                    })?;
                let bytes = image_bytes(&image)?;
                if u64::from(out.size) < bytes {
                    return Err(setup(format!(
                        "output {k} needs {bytes} bytes, the ISP gives {}",
                        out.size
                    )));
                }
            }
            Ok(())
        };
        let _ = input;
        if let Err(e) = apply(&mut self.isp, geometry, &builder) {
            let restored = apply(&mut self.isp, &self.geometry, &self.builder)
                .and_then(|()| self.isp.start().map_err(|e| setup(format!("start: {e:?}"))));
            return Err(match restored {
                Ok(()) => setup(format!("{e}; the geometry before runs")),
                Err(again) => setup(format!("{e}; the geometry before did not start: {again}")),
            });
        }
        self.isp
            .start()
            .map_err(|e| setup(format!("set_geometry: start: {e:?}")))?;
        self.builder = builder;
        self.config_gen = [None; CONFIG_BUFFERS];
        self.geometry = *geometry;
        self.input_layouts = input_layouts;
        self.output_media = [geometry.outputs[0].media, geometry.outputs[1].media];
        self.output_layouts = [out_layouts[0].expect("set"), out_layouts[1].expect("set")];
        self.set_input_form(raw)?;
        Ok(())
    }

    /// Counts raw statistics in each frame's input pass with `stats` (reset per frame), or stops
    /// counting (`None`). A lent frame is not copied, so it has none.
    pub fn count_statistics(&mut self, stats: Option<BayerStats>) {
        self.stats = stats;
        self.stats_of = None;
    }

    /// Whether the next frame's input pass counts the statistics (`false` leaves them out, and
    /// costs nothing): for statistics on some frames only. Holds until changed; counting is on
    /// by default.
    pub fn count_next(&mut self, count: bool) {
        self.stats_skip = !count;
    }

    /// The accumulator [`Self::count_statistics`] gave, for its black level.
    pub fn statistics_mut(&mut self) -> Option<&mut BayerStats> {
        self.stats.as_mut()
    }

    /// The raw statistics of the frame posted as `identity`, when its input pass counted them.
    pub fn raw_statistics(&self, identity: u64) -> Option<&BayerStats> {
        self.stats
            .as_ref()
            .filter(|_| self.stats_of == Some(identity))
    }

    /// Output `k`'s pool (0 or 1): the buffers the back end writes that output into, for a caller
    /// that hands them on without a copy (a producer that publishes them by descriptor). A
    /// completed job's output lease is one of these buffers.
    pub fn output_pool(&self, k: usize) -> Option<FramePool<()>> {
        self.outputs.get(k).map(|stream| stream.pool().clone())
    }

    /// Takes receiver frames of `raw`'s format: each is put into the input buffer in one pass
    /// ([`crate::input`]: 8-bit Bayer widened to 16-bit, 16-bit Bayer copied, or CSI-2 RAW10
    /// unpacked to 16-bit), counted in [`crate::PISP_BE_INPUT`]. The geometry's input must be the
    /// form's image (see [`InputForm::image`]). Allocates the scratch row once.
    pub fn set_input_form(&mut self, raw: &MediaFormat) -> Result<InputForm, PispError> {
        let form = InputForm::of(raw)?;
        let want = form.image(raw)?;
        let have = self.input_layouts;
        let want_layouts = image_layouts(&want)?;
        if want_layouts != have {
            return Err(setup(format!(
                "the geometry's input is not {} for {} frames of {}x{}",
                form.name(),
                raw.code,
                raw.resolution.width,
                raw.resolution.height
            )));
        }
        let content = match InputForm::bayer(raw)? {
            BayerOrder::Rggb => FourCc::RG16,
            BayerOrder::Grbg => FourCc::GR16,
            BayerOrder::Gbrg => FourCc::GB16,
            BayerOrder::Bggr => FourCc::BG16,
            BayerOrder::Greyscale => FourCc::Y16,
        };
        self.input_media = Some(MediaFormat::with_defaults(content, raw.resolution));
        self.raw_format = Some(*raw);
        self.row.resize(raw.resolution.width.get() as usize, 0);
        self.form = Some(form);
        Ok(form)
    }

    /// The input form set, if any.
    pub const fn input_form(&self) -> Option<InputForm> {
        self.form
    }

    /// Lends raw frames from `upstream` (the output-0 pool of the device this ISP is linked
    /// from, source 0) instead of copying them, when the ISP takes a lent input. Frames from any
    /// other pool are still copied. Returns whether lending is on: `false` when the ISP takes no
    /// lent input.
    pub fn lend_from(&mut self, upstream: &FramePool<M>) -> bool {
        self.lend_from_source(0, upstream)
    }

    /// Lends raw frames from `upstream` as `camera.isp/1` `lent_source = source` (0..[`Self::lent_sources`]).
    /// Returns `false` when the ISP takes no lent input or `source` is out of range.
    pub fn lend_from_source(&mut self, source: u8, upstream: &FramePool<M>) -> bool {
        if !self.input_lend || source >= self.lent_sources {
            return false;
        }
        self.upstreams[usize::from(source)] = Some(upstream.clone());
        true
    }

    /// Number of upstream lend sources this ISP advertises (`0` when `input_lend` is false).
    pub fn lent_sources(&self) -> u8 {
        self.lent_sources
    }

    /// The ISP device's live counters (`jobs`, `dropped`, `errors`, `lent`, `last_lent_inode`,
    /// `lent_by_source`).
    pub fn counters(&mut self) -> Result<Counters, PispError> {
        self.isp
            .counters()
            .map_err(|e| setup(format!("counters: {e:?}")))
    }

    /// Jobs posted with a lent input since the setup (each one not copied, unless it fell back).
    pub fn lent(&self) -> u64 {
        self.lent
    }

    /// The settings the last posted frame left out (see [`crate::LeftOut`]).
    pub fn left_out(&self) -> crate::LeftOut {
        self.builder.left_out()
    }

    /// Lent jobs Lemnos refused and that were posted again with the copy, since the setup.
    pub fn lend_fallbacks(&self) -> u64 {
        self.lend_fallbacks
    }

    /// Input frames copied into the ISP's input buffers, since the setup.
    pub fn input_copies(&self) -> usize {
        self.input_copies
    }

    /// Times a config DMA buffer was written and synced (skipped when a free config buffer already
    /// holds the active cached [`BackEndBuilder::config_generation`]).
    pub fn config_writes(&self) -> u64 {
        self.config_writes
    }

    /// Frames not posted since the setup because a buffer this session picks (config, input or
    /// output) was not free. Nothing was sent and nothing was dropped from the ISP's output: a job
    /// that is posted always gets its buffers.
    pub fn starved(&self) -> u64 {
        self.starved
    }

    /// Frames Styx posted that the job ring refused (full): the post returned `false`, nothing was
    /// queued. A job the ISP ran is never counted here.
    pub fn posts_refused(&self) -> u64 {
        self.posts_refused
    }

    /// Completions the ISP's job streams were too late for, summed over the config, input and output
    /// streams. A job-driven stream never replaces an unread result, so this stays 0.
    pub fn skipped(&self) -> u64 {
        self.config.skipped()
            + self.input.as_ref().map_or(0, JobStream::skipped)
            + self.outputs.iter().map(JobStream::skipped).sum::<u64>()
    }

    /// Whether each job this session posts rings the daemon's job bell, so the back end's driver
    /// is woken by the post and does not look at its job ring every millisecond
    /// ([`JobStream::jobs_ring`] of the config stream, the one the driver reads posts from).
    pub fn jobs_ring(&self) -> bool {
        self.config.jobs_ring()
    }

    /// Jobs posted and not yet complete.
    pub fn in_flight(&self) -> usize {
        self.flights.len()
    }

    /// Posts one frame: `raw` (a 16-bit Bayer frame of the geometry's input size) is copied into
    /// a free input buffer (or lent: see the module documentation), its configuration built from
    /// `settings` (with `exposure` for temporal denoise) into a free config buffer, and the job
    /// naming both and two free output buffers is posted. A frame that cannot be posted now is
    /// [`PispError::Busy`] with nothing changed in the ISP. A lent job's `identity` is the
    /// identity Lemnos gave the raw frame, which the lend is checked against.
    pub fn post(
        &mut self,
        identity: u64,
        settings: &IspSettings,
        exposure: f64,
        raw: &FrameLease<M>,
    ) -> Result<(), PispError> {
        self.post_inner(identity, settings, exposure, raw, None)
    }

    /// As [`Self::post`], accumulating raw statistics into `external_stats` instead of the
    /// session's own accumulator (for callers sharing one [`LiveIsp`] across multiple cameras, each
    /// with its own 3A loop).
    pub fn post_with_stats(
        &mut self,
        identity: u64,
        settings: &IspSettings,
        exposure: f64,
        raw: &FrameLease<M>,
        external_stats: Option<&mut BayerStats>,
    ) -> Result<(), PispError> {
        self.post_inner(identity, settings, exposure, raw, Some(external_stats))
    }

    fn post_inner(
        &mut self,
        identity: u64,
        settings: &IspSettings,
        exposure: f64,
        raw: &FrameLease<M>,
        external_stats: Option<Option<&mut BayerStats>>,
    ) -> Result<(), PispError> {
        let starve = |this: &mut Self, why: &'static str| {
            this.starved += 1;
            PispError::Busy(why)
        };
        if self.flights.len() >= CONFIG_BUFFERS {
            return Err(starve(self, "both config buffers are in flight"));
        }
        let mut cfg_busy = [false; CONFIG_BUFFERS];
        for f in &self.flights {
            if f.config < CONFIG_BUFFERS {
                cfg_busy[f.config] = true;
            }
        }
        let Some(fallback_config) = (0..CONFIG_BUFFERS).find(|&c| !cfg_busy[c]) else {
            return Err(starve(self, "both config buffers are in flight"));
        };
        let lent_source = (self.lent_sources > 0)
            .then(|| {
                self.upstreams[..usize::from(self.lent_sources)]
                    .iter()
                    .enumerate()
                    .find_map(|(src, pool)| {
                        pool.as_ref()
                            .is_some_and(|upstream| raw.is_of(upstream))
                            .then_some(src as u8)
                    })
            })
            .flatten();
        let lend = lent_source.is_some();
        let input = if let Some(input_stream) = self.input.as_ref() {
            let Some(idx) = (0..self.input_busy.len())
                .find(|&i| !self.input_busy[i] && input_stream.pool().is_free(i))
            else {
                return Err(starve(self, "no free input buffer"));
            };
            Some(idx)
        } else if lend {
            None
        } else {
            return Err(starve(
                self,
                "lend-only ISP has no input stream for copy fallback",
            ));
        };
        let mut outputs = [0usize; 2];
        for (k, slot) in outputs.iter_mut().enumerate() {
            let free = (0..self.output_busy[k].len())
                .find(|&j| !self.output_busy[k][j] && self.outputs[k].pool().is_free(j));
            let Some(free) = free else {
                return Err(starve(self, "no free output buffer"));
            };
            *slot = free;
        }
        // Build or reuse the cached BeTilesConfig, then prefer a free config DMA buffer that
        // already holds this exact generation (config buffers are read-only to Lemnos/PiSP). On a
        // miss, prefer an unused or non-MRU free buffer so alternating dual cameras keep both
        // config DMA buffers warm without evicting each other.
        self.builder.update(settings, exposure)?;
        let generation = self.builder.config_generation();
        let config = (0..CONFIG_BUFFERS)
            .find(|&c| !cfg_busy[c] && self.config_gen[c] == Some(generation))
            .or_else(|| (0..CONFIG_BUFFERS).find(|&c| !cfg_busy[c] && self.config_gen[c].is_none()))
            .or_else(|| (0..CONFIG_BUFFERS).find(|&c| !cfg_busy[c] && c != self.last_config))
            .unwrap_or(fallback_config);
        if self.config_gen[config] != Some(generation) {
            self.config_gen[config] = None;
            self.write_config(config, identity)?;
            self.config_gen[config] = Some(generation);
            self.config_writes += 1;
        }
        self.last_config = config;
        if !lend {
            // The raw frame, copied into the input buffer: the one copy the sequence needs.
            let idx = input.expect("non-lent post verified input buffer exists");
            self.copy_input(idx, identity, raw, external_stats)?;
        }
        let lent_input = lent_source.map(|source| (source, raw.buffer_index() as u32));
        let posted = self.post_job(identity, config, input, outputs, lent_input)?;
        if !posted {
            // Nothing was sent: the temporal average starts over with the next frame.
            self.builder.reset_tdn();
            self.posts_refused += 1;
            return Err(PispError::Busy("the job ring is full"));
        }
        if let Some(idx) = input {
            self.input_busy[idx] = true;
        }
        for (k, &j) in outputs.iter().enumerate() {
            self.output_busy[k][j] = true;
        }
        if lend {
            self.lent += 1;
        }
        self.flights.push(Flight {
            identity,
            config,
            input,
            outputs,
            done: [None, None],
            timestamp_ns: raw.timestamp_ns(),
            lent: lend.then(|| raw.share()),
            copy_owed: false,
        });
        Ok(())
    }

    /// Encodes and posts the job for these buffers: the input is `(source, buffer)` of the
    /// upstream output 0 when it is given, else input buffer `input`. `Ok(false)` when the job
    /// ring is full.
    fn post_job(
        &mut self,
        identity: u64,
        config: usize,
        input: Option<usize>,
        outputs: [usize; 2],
        lent_input: Option<(u8, u32)>,
    ) -> Result<bool, PispError> {
        let base = back_end_job(
            identity,
            config as u32,
            if lent_input.is_none() {
                input.map(|i| i as u32)
            } else {
                None
            },
            [Some(outputs[0] as u32), Some(outputs[1] as u32), None, None],
        );
        let job = match lent_input {
            Some((source, buffer)) => lemnos_contract_camera_isp::IspJob {
                input_lent: true,
                lent_buffer: buffer,
                lent_source: source,
                ..base
            },
            None => base,
        };
        debug_assert_eq!(job.layout, LAYOUT_BACK_END);
        let mut bytes = [0u8; JOB_CAPACITY];
        let len = encode_job(&job, &mut bytes)?;
        self.config
            .post(&bytes[..len])
            .map_err(|e| PispError::Sink(format!("{e}")))
    }

    /// A job ended without a frame. A lent job is posted again with the copy (once: the copy's
    /// own end reaches the caller); any other is taken off, its buffers freed, and is the error.
    fn job_ended(
        &mut self,
        identity: u64,
        reason: styx_lemnos::JobReason,
    ) -> Result<Option<Ended>, PispError> {
        let Some(at) = self.flights.iter().position(|f| f.identity == identity) else {
            if matches!(
                reason,
                styx_lemnos::JobReason::Busy | styx_lemnos::JobReason::IdentityMismatch
            ) {
                // Transient/stale job end on a shared ring: keep the stream alive.
                return Ok(None);
            }
            return Err(setup(format!(
                "output 0: job {identity} ended ({reason}) and no job in flight has that identity"
            )));
        };
        if self.flights[at].lent.is_some() && self.flights[at].input.is_some() {
            self.lend_fallbacks += 1;
            self.flights[at].copy_owed = true;
            self.post_owed_copies()?;
            return Ok(None);
        }
        let flight = self.flights.swap_remove(at);
        // The raw frame as the pass left it in the input buffer, held by the lease so no job
        // names the buffer until the caller drops it.
        let input = match (self.input.as_ref(), flight.input, self.input_media) {
            (Some(input_stream), Some(idx), Some(media)) => {
                let entry = FrameEntry::new(identity, flight.timestamp_ns, media, self.input_layouts);
                input_stream.pool().acquire_at(idx, entry).ok()
            }
            _ => None,
        };
        // A refused job did not write its temporal average, so the next job must reset TDN
        // instead of reading an uninitialised or stale average.
        self.builder.reset_tdn();
        self.free(&flight);
        Ok(Some(Ended::Refused {
            identity,
            timestamp_ns: flight.timestamp_ns,
            reason: reason.to_string(),
            code: reason,
            input,
        }))
    }

    /// Posts the copy of each refused lend whose copy is owed, while the job ring takes them.
    fn post_owed_copies(&mut self) -> Result<(), PispError> {
        for at in 0..self.flights.len() {
            if !self.flights[at].copy_owed {
                continue;
            }
            let (identity, config, input, outputs) = {
                let f = &self.flights[at];
                let Some(input) = f.input else {
                    continue;
                };
                (f.identity, f.config, input, f.outputs)
            };
            let raw = self.flights[at]
                .lent
                .take()
                .expect("an owed copy keeps its lease");
            self.copy_input(input, identity, &raw, None)?;
            if !self.post_job(identity, config, Some(input), outputs, None)? {
                // The ring is full: kept owed, with the frame, for the next look.
                self.flights[at].lent = Some(raw);
                return Ok(());
            }
            self.flights[at].copy_owed = false;
        }
        Ok(())
    }

    /// Frees the buffers a flight held: its input and the outputs it did not complete.
    fn free(&mut self, flight: &Flight<M>) {
        if let Some(idx) = flight.input {
            self.input_busy[idx] = false;
        }
        for k in 0..2 {
            if flight.done[k].is_none() {
                self.output_busy[k][flight.outputs[k]] = false;
            }
        }
    }

    /// Waits up to the timeout for a posted frame to complete on both outputs, and returns it.
    ///
    /// `Ok(None)` means nothing is in flight, so there is nothing to wait for (it returns at
    /// once). A job in flight that does not complete within the timeout is
    /// [`PispError::Stalled`], with the flights and the device's counters: a completion that
    /// never comes is never reported as "none yet".
    pub fn wait(&mut self) -> Result<Option<LiveJob>, PispError> {
        match self.wait_any()? {
            None => Ok(None),
            Some(Ended::Done(job)) => Ok(Some(job)),
            Some(Ended::Refused {
                identity, reason, ..
            }) => Err(PispError::JobEnded { identity, reason }),
        }
    }

    /// Measures the job timeout on `clock` (monotonic time since some start) in place of wall
    /// time: a service's own clock, which a test steps, so a busy machine never makes a job
    /// late. A wait still ends at [`WALL_CAP`] of wall time, so a clock that never moves cannot
    /// keep it waiting for good.
    pub fn set_clock(&mut self, clock: JobClock) {
        self.clock = Some(clock);
    }

    /// As [`Self::wait`], but a refused job is returned as [`Ended::Refused`] with its input, not
    /// as an error, so the caller can make that frame another way.
    pub fn wait_any(&mut self) -> Result<Option<Ended>, PispError> {
        let mut poller = LiveOutputPoller;
        self.wait_any_with(&mut poller)
    }

    /// Which output stream to block on when neither has a completion immediately ready: `output 1`
    /// if the oldest flight already completed `output 0` and only awaits `output 1` (preventing
    /// head-of-line blocking behind a later flight's `output 0`), or when no flight awaits
    /// `output 0`; otherwise `output 0`.
    fn blocking_output(&self) -> Option<usize> {
        let need0 = self.flights.iter().any(|f| f.done[0].is_none());
        let need1 = self.flights.iter().any(|f| f.done[1].is_none());
        if self
            .flights
            .first()
            .is_some_and(|f| f.done[0].is_some() && f.done[1].is_none())
            || (!need0 && need1)
        {
            Some(1)
        } else if need0 {
            Some(0)
        } else {
            None
        }
    }

    fn wait_any_with(
        &mut self,
        poller: &mut impl OutputPoller,
    ) -> Result<Option<Ended>, PispError> {
        if self.flights.is_empty() {
            return Ok(None);
        }
        if let Some(done) = self.take_done() {
            return Ok(Some(Ended::Done(done)));
        }
        let wall = Instant::now();
        let started = self.clock.as_ref().map(|now| now());
        let mut looks = 0u32;
        loop {
            if looks > 0
                && let Some(done) = self.take_done()
            {
                return Ok(Some(Ended::Done(done)));
            }
            self.post_owed_copies()?;
            // Drain any immediately ready completions on both outputs before sleeping on either.
            while self.flights.iter().any(|f| f.done[0].is_none()) {
                match poller.poll_0(&mut self.outputs[0], Duration::ZERO)? {
                    Some(Completion::Frame(held)) => self.complete(0, held)?,
                    Some(Completion::JobEnded { identity, reason }) => {
                        if let Some(refused) = self.job_ended(identity, reason)? {
                            return Ok(Some(refused));
                        }
                    }
                    None => break,
                }
            }
            while self.flights.iter().any(|f| f.done[1].is_none()) {
                match poller.poll_1(&mut self.outputs[1], Duration::ZERO)? {
                    Some(held) => self.complete(1, held)?,
                    None => break,
                }
            }
            if let Some(done) = self.take_done() {
                return Ok(Some(Ended::Done(done)));
            }
            if looks > 0 || self.timeout.is_zero() {
                let late = match (&self.clock, started) {
                    // The clock is read one look in `CLOCK_EVERY` (a look waits up to 2 ms, so the
                    // timeout is kept within 8 ms), and the wall cap one look in `WALL_CAP_EVERY`.
                    (Some(now), Some(started)) => {
                        (looks.is_multiple_of(CLOCK_EVERY)
                            && now().saturating_sub(started) >= self.timeout)
                            || (looks.is_multiple_of(WALL_CAP_EVERY) && wall.elapsed() >= WALL_CAP)
                    }
                    _ => wall.elapsed() >= self.timeout,
                };
                if late {
                    return Err(self.stalled());
                }
            }
            looks = looks.wrapping_add(1);
            match self.blocking_output() {
                Some(1) => {
                    if let Some(held) = poller.poll_1(&mut self.outputs[1], POLL)? {
                        self.complete(1, held)?;
                    }
                }
                Some(0) => match poller.poll_0(&mut self.outputs[0], POLL)? {
                    Some(Completion::Frame(held)) => self.complete(0, held)?,
                    Some(Completion::JobEnded { identity, reason }) => {
                        if let Some(refused) = self.job_ended(identity, reason)? {
                            return Ok(Some(refused));
                        }
                    }
                    None => {}
                },
                _ => {}
            }
        }
    }

    /// Stops the ISP and gives its streams back.
    pub fn stop(mut self) -> Result<(), PispError> {
        self.isp.stop().map_err(|e| setup(format!("stop: {e:?}")))?;
        self.flights.clear();
        Ok(())
    }

    /// The error for jobs in flight that did not complete in time: each flight's state, the
    /// buffers held, and the device's own counters (`jobs`, `dropped`, `errors`) when it answers.
    fn stalled(&mut self) -> PispError {
        let flights: Vec<String> = self
            .flights
            .iter()
            .map(|f| {
                format!(
                    "job {} (config {}, input {:?}, outputs {:?}, completed {:?})",
                    f.identity,
                    f.config,
                    f.input,
                    f.outputs,
                    f.done.iter().map(Option::is_some).collect::<Vec<_>>()
                )
            })
            .collect();
        let device = match self.isp.counters() {
            Ok(c) => format!(
                "device jobs {}, dropped {}, errors {}",
                c.jobs, c.dropped, c.errors
            ),
            Err(e) => format!("device counters unavailable: {e:?}"),
        };
        PispError::Stalled(format!(
            "no completion within {:?} for {}; {device}; buffers in use: input {}, outputs {:?}",
            self.timeout,
            flights.join(", "),
            self.input_busy.iter().filter(|b| **b).count(),
            self.output_busy
                .iter()
                .map(|v| v.iter().filter(|b| **b).count())
                .collect::<Vec<_>>(),
        ))
    }

    /// The first flight whose two outputs are both in: its frame, with its buffers freed for
    /// the jobs that follow.
    fn take_done(&mut self) -> Option<LiveJob> {
        // A completed job's lent lease (if any) drops with its flight: the upstream buffer is
        // then free to be filled again.
        let at = self
            .flights
            .iter()
            .position(|f| f.done.iter().all(Option::is_some))?;
        let flight = self.flights.swap_remove(at);
        if let Some(idx) = flight.input {
            self.input_busy[idx] = false;
        }
        let [d0, d1] = flight.done;
        Some(LiveJob {
            identity: flight.identity,
            timestamp_ns: flight.timestamp_ns,
            outputs: [d0.expect("done"), d1.expect("done")],
        })
    }

    /// Takes a completion from output `k`: its lease over the buffer, then its frame given back to
    /// Lemnos (the buffer is free for jobs once the lease is gone).
    fn complete(&mut self, k: usize, held: HeldFrame) -> Result<(), PispError> {
        let buffer = held.buffer() as usize;
        let identity = held.identity();
        let timestamp_ns = held.timestamp_ns();
        let Some(flight) = self
            .flights
            .iter_mut()
            .find(|f| f.identity == identity && f.outputs[k] == buffer && f.done[k].is_none())
        else {
            self.outputs[k]
                .release(held)
                .map_err(|e| PispError::Sink(format!("{e}")))?;
            return Err(setup(format!(
                "output {k}: a completion for job {identity} on buffer {buffer} that no job names"
            )));
        };
        let entry = FrameEntry::new(
            identity,
            timestamp_ns,
            self.output_media[k],
            self.output_layouts[k],
        );
        let lease = self.outputs[k].pool().acquire_at(buffer, entry);
        self.outputs[k]
            .release(held)
            .map_err(|e| PispError::Sink(format!("{e}")))?;
        let lease = lease.map_err(|e| setup(format!("output {k} buffer {buffer}: {e}")))?;
        flight.done[k] = Some(lease);
        self.output_busy[k][buffer] = false;
        Ok(())
    }

    /// Writes the configuration the builder holds into config buffer `config`.
    fn write_config(&mut self, config: usize, identity: u64) -> Result<(), PispError> {
        let entry = FrameEntry::new(identity, 0, self.config_format, self.config_layouts);
        let mut lease = self
            .config
            .pool()
            .acquire_at(config, entry)
            .map_err(|e| setup(format!("config buffer {config}: {e}")))?;
        let mut planes = lease
            .write()
            .ok_or_else(|| setup(format!("config buffer {config} is not writable")))?;
        let bytes = planes.bytes();
        let n = self
            .builder
            .config()
            .write_to(bytes)
            .map_err(|e| PispError::Job(format!("config buffer: {e}")))?;
        debug_assert_eq!(n, BeTilesConfig::SIZE);
        Ok(())
    }

    /// Copies `raw` into input buffer `input`.
    fn copy_input(
        &mut self,
        input: usize,
        identity: u64,
        raw: &FrameLease<M>,
        external_stats: Option<Option<&mut BayerStats>>,
    ) -> Result<(), PispError> {
        let input_stream = self
            .input
            .as_ref()
            .ok_or_else(|| setup("copy_input called on lend-only ISP".to_string()))?;
        if let (Some(form), Some(media)) = (self.form, self.input_media) {
            let entry = FrameEntry::new(identity, raw.timestamp_ns(), media, self.input_layouts);
            let mut dst = input_stream
                .pool()
                .acquire_at(input, entry)
                .map_err(|e| setup(format!("input buffer {input}: {e}")))?;
            self.stats_of = None;
            let is_external = external_stats.is_some();
            let mut stats = match external_stats {
                Some(ext) => ext,
                None => self.stats.as_mut().filter(|_| !self.stats_skip),
            };
            if let Some(s) = stats.as_deref_mut() {
                s.reset();
            }
            let counting = !is_external && stats.is_some();
            crate::input::fill_with_stats(form, raw, &mut dst, &mut self.row, stats)?;
            if counting {
                self.stats_of = Some(identity);
            }
            self.input_copies += 1;
            return Ok(());
        }
        let entry = FrameEntry::new(
            identity,
            raw.timestamp_ns(),
            *raw.format(),
            self.input_layouts,
        );
        let mut dst = input_stream
            .pool()
            .acquire_at(input, entry)
            .map_err(|e| setup(format!("input buffer {input}: {e}")))?;
        raw.copy_into(&mut dst)
            .map_err(|e| PispError::Job(format!("input copy: {e:?}")))?;
        self.input_copies += 1;
        Ok(())
    }
}

/// Bytes one image takes in its buffer, from the last plane's end.
fn image_bytes(image: &ImageFormatConfig) -> Result<u64, PispError> {
    let layouts = image_layouts(image)?;
    Ok(layouts.span().unwrap_or(0) as u64)
}

/// The contract's Bayer order for the library's.
fn contract_bayer(bayer: BayerOrder) -> Result<ContractBayer, PispError> {
    Ok(match bayer {
        BayerOrder::Rggb => ContractBayer::Rggb,
        BayerOrder::Gbrg => ContractBayer::Gbrg,
        BayerOrder::Bggr => ContractBayer::Bggr,
        BayerOrder::Grbg => ContractBayer::Grbg,
        BayerOrder::Greyscale => ContractBayer::Mono,
    })
}

fn setup(text: String) -> PispError {
    PispError::Setup(text)
}

/// A stream's name, as the ISP answers the call that names it.
fn stream_name<E: std::fmt::Debug>(
    mut ask: impl FnMut(&mut [u8]) -> Result<usize, E>,
) -> Result<String, PispError> {
    let mut name = [0u8; MAX_STREAM_NAME];
    let len = ask(&mut name).map_err(|e| setup(format!("stream name: {e:?}")))?;
    std::str::from_utf8(&name[..len])
        .map(str::to_owned)
        .map_err(|_| setup("stream name is not UTF-8".to_string()))
}

/// Resolves the optional `"input"` stream name. When `input_lend` is true (`lend = "output0"`),
/// `Status::NOT_FOUND` or `Status::NOT_SUPPORTED` returns `Ok(None)` so lend-only pipelines run
/// without a copy-fallback `"input"` stream.
fn optional_input_stream_name(
    input_lend: bool,
    mut ask: impl FnMut(&mut [u8]) -> Result<usize, Status>,
) -> Result<Option<String>, PispError> {
    let mut name = [0u8; MAX_STREAM_NAME];
    match ask(&mut name) {
        Ok(len) => std::str::from_utf8(&name[..len])
            .map(|s| Some(s.to_owned()))
            .map_err(|_| setup("stream name is not UTF-8".to_string())),
        Err(Status::NOT_FOUND | Status::NOT_SUPPORTED) if input_lend => Ok(None),
        Err(e) => Err(setup(format!("stream name: {e:?}"))),
    }
}

/// Opens `name` writable on `device`, as a job stream.
fn open_stream(
    client: &Client,
    device: &DeviceEntry,
    name: &str,
    role: &str,
) -> Result<JobStream<()>, PispError> {
    open_job_stream::<()>(client, device.index, name)
        .map_err(|e| setup(format!("{role} stream {name}: {e}")))
}

trait OutputPoller {
    fn poll_0(
        &mut self,
        stream: &mut JobStream<()>,
        timeout: Duration,
    ) -> Result<Option<Completion>, PispError>;
    fn poll_1(
        &mut self,
        stream: &mut JobStream<()>,
        timeout: Duration,
    ) -> Result<Option<HeldFrame>, PispError>;
}

struct LiveOutputPoller;

impl OutputPoller for LiveOutputPoller {
    fn poll_0(
        &mut self,
        stream: &mut JobStream<()>,
        timeout: Duration,
    ) -> Result<Option<Completion>, PispError> {
        stream
            .next_completion(timeout)
            .map_err(|e| PispError::Sink(format!("output 0: {e}")))
    }

    fn poll_1(
        &mut self,
        stream: &mut JobStream<()>,
        timeout: Duration,
    ) -> Result<Option<HeldFrame>, PispError> {
        stream
            .wait(timeout)
            .map_err(|e| PispError::Sink(format!("output 1: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Output;
    use lemnos_camera_sim::{Memory, Pace, Sim};
    use styx_format::{ColorRange, ColorSpace};
    use styx_frame::{BufferSize, packed_layouts};
    use styx_lemnos::pisp::format::{compute_stride_align, formats};

    struct RecordedPoller {
        held1: Option<HeldFrame>,
        waits: Vec<(usize, Duration)>,
    }

    impl OutputPoller for RecordedPoller {
        fn poll_0(
            &mut self,
            _stream: &mut JobStream<()>,
            timeout: Duration,
        ) -> Result<Option<Completion>, PispError> {
            self.waits.push((0, timeout));
            assert!(
                timeout.is_zero(),
                "must not block on output 0 when flights[0] already has done[0] and awaits done[1]"
            );
            Ok(None)
        }

        fn poll_1(
            &mut self,
            _stream: &mut JobStream<()>,
            timeout: Duration,
        ) -> Result<Option<HeldFrame>, PispError> {
            self.waits.push((1, timeout));
            if timeout.is_zero() {
                Ok(None)
            } else {
                Ok(self.held1.take())
            }
        }
    }

    #[test]
    fn wait_any_waits_on_output1_without_head_of_line_blocking_on_output0() {
        let (w, h) = (320u32, 240u32);
        let mut input = ImageFormatConfig {
            width: w as u16,
            height: h as u16,
            format: formats::BAYER16,
            stride: 0,
            stride2: 0,
        };
        compute_stride_align(&mut input, 16);
        let output = |code, ow, oh, color| Output {
            media: MediaFormat::new(
                code,
                Resolution::new(ow, oh).expect("non-empty"),
                color,
                ColorRange::Full,
            ),
            stride_align: 16,
        };
        let geometry = Geometry {
            input,
            bayer: BayerOrder::Rggb,
            outputs: [
                output(FourCc::NV12, w, h, ColorSpace::Bt601),
                output(FourCc::RGB3, w / 2, h / 2, ColorSpace::Srgb),
            ],
            tdn: None,
            slice_at: None,
        };
        let sim = Sim::builder()
            .pace(Pace::Real)
            .memory(Memory::Memfd)
            .pisp()
            .start()
            .expect("start simulated PiSP");
        let client = Client::connect(sim.socket(), "styx-pisp-hol-test").expect("connect");
        let device = client
            .list()
            .expect("list")
            .into_iter()
            .find(|d| d.name == "cam0-isp")
            .expect("cam0-isp");
        let mut live =
            LiveIsp::open(&client, &device, &geometry, Duration::from_secs(2)).expect("open");

        let raw_len = input.stride as usize * h as usize;
        let pool: FramePool<()> = FramePool::host(2, BufferSize::new(raw_len, 0)).expect("pool");
        let raw_fmt =
            MediaFormat::with_defaults(FourCc::RG16, Resolution::new(w, h).expect("non-empty"));
        let raw_layouts = packed_layouts(FourCc::RG16, w, h, Some(16), None).expect("layouts");
        let raw0 = pool
            .acquire(FrameEntry::new(10, 10_000, raw_fmt, raw_layouts))
            .expect("raw0");
        let settings = IspSettings::neutral(0.0);
        live.post(10, &settings, 0.01, &raw0).expect("post 10");

        // Complete output 0 for flight 0, hold output 1's completion in the poller, and place a
        // second flight awaiting output 0 behind it.
        let held0 = match live.outputs[0]
            .next_completion(Duration::from_secs(2))
            .expect("poll output 0")
            .expect("output 0 completion")
        {
            Completion::Frame(h) => h,
            other => panic!("unexpected completion: {other:?}"),
        };
        live.complete(0, held0).expect("complete flight 0 output 0");
        let held1 = live.outputs[1]
            .wait(Duration::from_secs(2))
            .expect("poll output 1")
            .expect("output 1 completion");

        let raw1 = pool
            .acquire(FrameEntry::new(11, 20_000, raw_fmt, raw_layouts))
            .expect("raw1");
        live.post(11, &settings, 0.01, &raw1).expect("post 11");
        assert_eq!(live.flights.len(), 2);
        assert!(live.flights[0].done[0].is_some() && live.flights[0].done[1].is_none());
        assert!(live.flights[1].done[0].is_none() && live.flights[1].done[1].is_none());
        assert_eq!(live.blocking_output(), Some(1));

        let mut poller = RecordedPoller {
            held1: Some(held1),
            waits: Vec::new(),
        };
        let ended = live
            .wait_any_with(&mut poller)
            .expect("wait_any_with")
            .expect("flight 0 completed");
        match ended {
            Ended::Done(job) => assert_eq!(job.identity, 10),
            other => panic!("expected Ended::Done(10), got {other:?}"),
        }
        assert_eq!(
            poller.waits,
            vec![(0, Duration::ZERO), (1, Duration::ZERO), (1, POLL)]
        );
        assert_eq!(live.flights.len(), 1);
        assert_eq!(live.flights[0].identity, 11);

        // Clean up remaining flight before stopping.
        let _ = live.wait().expect("flight 1 wait");
        live.stop().expect("stop");
        drop(client);
        drop(sim);
    }

    #[test]
    fn optional_input_stream_allows_missing_input_when_lend_is_enabled() {
        assert_eq!(
            optional_input_stream_name(true, |_| Err(Status::NOT_FOUND)).expect("not found ok"),
            None
        );
        assert_eq!(
            optional_input_stream_name(true, |_| Err(Status::NOT_SUPPORTED))
                .expect("not supported ok"),
            None
        );
        assert!(optional_input_stream_name(false, |_| Err(Status::NOT_FOUND)).is_err());
        assert!(optional_input_stream_name(false, |_| Err(Status::NOT_SUPPORTED)).is_err());
        assert!(optional_input_stream_name(true, |_| Err(Status::BUSY)).is_err());
        assert_eq!(
            optional_input_stream_name(true, |buf| {
                let s = b"input";
                buf[..s.len()].copy_from_slice(s);
                Ok(s.len())
            })
            .expect("present input ok"),
            Some("input".to_string())
        );
    }

    #[test]
    fn lend_only_live_isp_refuses_non_lent_frame_without_copy_stream() {
        let (w, h) = (320u32, 240u32);
        let mut input = ImageFormatConfig {
            width: w as u16,
            height: h as u16,
            format: formats::BAYER16,
            stride: 0,
            stride2: 0,
        };
        compute_stride_align(&mut input, 16);
        let output = |code, ow, oh, color| Output {
            media: MediaFormat::new(
                code,
                Resolution::new(ow, oh).expect("non-empty"),
                color,
                ColorRange::Full,
            ),
            stride_align: 16,
        };
        let geometry = Geometry {
            input,
            bayer: BayerOrder::Rggb,
            outputs: [
                output(FourCc::NV12, w, h, ColorSpace::Bt601),
                output(FourCc::RGB3, w / 2, h / 2, ColorSpace::Srgb),
            ],
            tdn: None,
            slice_at: None,
        };
        let sim = Sim::builder()
            .pace(Pace::Real)
            .memory(Memory::Memfd)
            .pisp()
            .start()
            .expect("start simulated PiSP");
        let client = Client::connect(sim.socket(), "styx-pisp-lend-only-test").expect("connect");
        let device = client
            .list()
            .expect("list")
            .into_iter()
            .find(|d| d.name == "cam0-isp")
            .expect("cam0-isp");
        let mut live =
            LiveIsp::open(&client, &device, &geometry, Duration::from_secs(2)).expect("open");
        // Simulate a lend-only ISP where `input_stream()` was absent (`lend = "output0"`).
        live.input = None;
        live.input_busy.clear();
        live.input_lend = true;
        live.lent_sources = 1;

        let raw_len = input.stride as usize * h as usize;
        let pool: FramePool<()> = FramePool::host(1, BufferSize::new(raw_len, 0)).expect("pool");
        let raw_fmt =
            MediaFormat::with_defaults(FourCc::RG16, Resolution::new(w, h).expect("non-empty"));
        let raw_layouts = packed_layouts(FourCc::RG16, w, h, Some(16), None).expect("layouts");
        let raw = pool
            .acquire(FrameEntry::new(1, 1_000, raw_fmt, raw_layouts))
            .expect("raw");
        let settings = IspSettings::neutral(0.0);
        let err = live
            .post(1, &settings, 0.01, &raw)
            .expect_err("non-lent frame must be refused without copy input stream");
        assert!(matches!(err, PispError::Busy(_)), "got {err:?}");
        assert_eq!(live.skipped(), 0);
        live.stop().expect("stop");
        drop(client);
        drop(sim);
    }
}
