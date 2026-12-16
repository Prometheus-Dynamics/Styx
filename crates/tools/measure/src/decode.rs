//! MJPEG decode as a consumer of the socket's frames (`read --decode`), and the same decoder over
//! JPEG files (`styx-measure decode`): what one decoding consumer costs on the board it runs on.
//!
//! Each `MJPG` (or `JPEG`) frame is decoded by styx-decode's [`MjpegDecoder`] into an RGB24
//! picture from an output pool of this process. The pool is sized once, from the first frame's
//! size; a frame after that takes a buffer the last one gave back. zune-jpeg allocates inside each
//! decode (its own state), turbojpeg does not.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use styx_codec_api::Decoder;
use styx_decode::MjpegDecoder;
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{
    BufferSize, FrameEntry, FrameLease, FramePool, Layouts, PlaneLayout, packed_layouts,
};

use crate::clock::{monotonic_ns, own_cpu_ns};
use crate::hist::Histogram;
use crate::stats::IspStats;

/// Output pictures in the pool. Each is dropped as soon as its frame is decoded.
const OUTPUT_BUFFERS: usize = 4;

/// Which library decodes: `zune` (pure Rust, always there) or `turbojpeg` (the system
/// libturbojpeg, when styx-measure was built with its `turbojpeg` feature and found it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Zune,
    Turbo,
}

impl FromStr for Engine {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "zune" => Ok(Engine::Zune),
            "turbojpeg" => Ok(Engine::Turbo),
            other => Err(format!("decoder {other}: zune or turbojpeg")),
        }
    }
}

impl Engine {
    /// The decoder's name in reports.
    pub fn name(self) -> &'static str {
        match self {
            Engine::Zune => "mjpeg-zune",
            Engine::Turbo => "mjpeg-turbojpeg",
        }
    }

    fn decoder(self, input: FourCc) -> Result<MjpegDecoder, DecodeError> {
        match self {
            Engine::Zune => Ok(MjpegDecoder::zune(input)),
            Engine::Turbo => {
                MjpegDecoder::turbojpeg(input).map_err(|e| DecodeError::Setup(e.to_string()))
            }
        }
    }
}

#[derive(Debug)]
pub enum DecodeError {
    /// The frames are not JPEG, or the decoder could not be made.
    Setup(String),
    /// The output pool could not be made.
    Pool(String),
    /// A frame did not decode.
    Frame(String),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Setup(why) => write!(f, "decode: {why}"),
            DecodeError::Pool(why) => write!(f, "decode output pool: {why}"),
            DecodeError::Frame(why) => write!(f, "decode frame: {why}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// The decoder and its output pool, made at the first frame.
pub struct DecodeRunner {
    engine: Engine,
    decoder: Option<MjpegDecoder>,
    pool: Option<FramePool<()>>,
    size: (u32, u32),
    times: Histogram,
    errors: u64,
}

impl fmt::Debug for DecodeRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodeRunner")
            .field("engine", &self.engine)
            .field("size", &self.size)
            .field("errors", &self.errors)
            .finish_non_exhaustive()
    }
}

impl DecodeRunner {
    pub fn new(engine: Engine) -> Self {
        Self {
            engine,
            decoder: None,
            pool: None,
            size: (0, 0),
            times: Histogram::new(),
            errors: 0,
        }
    }

    /// Decodes one frame. The first call makes the decoder and the pool.
    pub fn process(&mut self, input: &FrameLease<()>) -> Result<(), DecodeError> {
        if self.decoder.is_none() {
            self.setup(input)?;
        }
        let pool = self
            .pool
            .as_ref()
            .expect("the pool is made with the decoder");
        let decoder = self.decoder.as_mut().expect("the decoder is made first");
        let (w, h) = self.size;
        let res = Resolution::new(w, h).ok_or_else(|| DecodeError::Setup("no size".into()))?;
        let layouts = packed_layouts(FourCc::RG24, w, h, None, None)
            .map_err(|e| DecodeError::Setup(format!("{e:?}")))?;
        let entry = FrameEntry::new(
            input.id(),
            input.timestamp_ns(),
            MediaFormat::with_defaults(FourCc::RG24, res),
            layouts,
        );
        let Ok(mut out) = pool.acquire(entry) else {
            // Counted by the pool's own miss counter; the frame is not decoded.
            return Ok(());
        };
        let start = monotonic_ns();
        let result = decoder.decode(input, &mut out);
        let took = monotonic_ns().saturating_sub(start);
        drop(out);
        match result {
            Ok(()) => {
                self.times.record(took);
                Ok(())
            }
            Err(e) => {
                self.errors += 1;
                Err(DecodeError::Frame(format!("frame {}: {e}", input.id())))
            }
        }
    }

    fn setup(&mut self, input: &FrameLease<()>) -> Result<(), DecodeError> {
        let format = input.format();
        if !matches!(format.code, FourCc::MJPG | FourCc::JPEG) {
            return Err(DecodeError::Setup(format!(
                "the frames are {}, not MJPG or JPEG",
                format.code
            )));
        }
        let (w, h) = (
            format.resolution.width.get(),
            format.resolution.height.get(),
        );
        let decoder = self.engine.decoder(format.code)?;
        let layouts = packed_layouts(FourCc::RG24, w, h, None, None)
            .map_err(|e| DecodeError::Pool(format!("{e:?}")))?;
        let payload = layouts
            .span()
            .ok_or_else(|| DecodeError::Pool("the picture has no size".into()))?;
        let pool = FramePool::host(OUTPUT_BUFFERS, BufferSize::new(payload, 0))
            .map_err(|e| DecodeError::Pool(format!("{e:?}")))?;
        self.size = (w, h);
        self.decoder = Some(decoder);
        self.pool = Some(pool);
        Ok(())
    }

    /// Starts the times and errors over (after a warm-up).
    pub fn forget_times(&mut self) {
        self.times = Histogram::new();
        self.errors = 0;
    }

    /// The counts so far.
    pub fn stats(&self) -> IspStats {
        let pool = self.pool.as_ref().map(|p| p.stats()).unwrap_or_default();
        IspStats {
            times: self.times.clone(),
            errors: self.errors,
            pool_misses: pool.misses as u64,
            pool_acquired: pool.acquired as u64,
            pool_buffers: pool.buffers,
            output: format!("RG24 by {}", self.engine.name()),
            width: self.size.0,
            height: self.size.1,
        }
    }
}

/// `styx-measure decode`: what was asked.
#[derive(Debug, Clone, PartialEq)]
pub struct BenchArgs {
    /// JPEG files, or folders of them (`.jpg`, `.jpeg`).
    pub inputs: Vec<PathBuf>,
    pub engine: Engine,
    /// Times every image is decoded.
    pub rounds: u32,
}

/// What `styx-measure decode` measured.
#[derive(Debug)]
pub struct BenchReport {
    pub engine: Engine,
    pub images: usize,
    pub width: u32,
    pub height: u32,
    /// Mean bytes of an image.
    pub mean_bytes: u64,
    pub stats: IspStats,
    /// This process's CPU over the decodes, in ns.
    pub cpu_ns: u64,
    pub wall_ns: u64,
}

impl BenchReport {
    pub fn table(&self) -> String {
        let t = &self.stats.times;
        let frames = t.len().max(1);
        let opt = |v: Option<u64>| v.map_or("-".to_string(), |v| format!("{:.3}", v as f64 / 1e6));
        format!(
            "decoder {}\nimages {} of {}x{}, {} bytes each on average\ndecodes {} ({} errors)\n\
             decode ms min/median/p99/max {} / {} / {} / {}\n\
             CPU per decode {:.3} ms; decodes a second on one core {:.1}\n",
            self.engine.name(),
            self.images,
            self.width,
            self.height,
            self.mean_bytes,
            t.len(),
            self.stats.errors,
            opt(t.min()),
            opt(t.median()),
            opt(t.quantile(0.99)),
            opt(t.max()),
            self.cpu_ns as f64 / frames as f64 / 1e6,
            if self.cpu_ns == 0 {
                0.0
            } else {
                frames as f64 * 1e9 / self.cpu_ns as f64
            },
        )
    }
}

/// The JPEG files `inputs` names, a folder's in file-name order.
fn jpeg_files(inputs: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let is_jpeg = |p: &Path| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
    };
    let mut files = Vec::new();
    for input in inputs {
        if input.is_dir() {
            let mut found: Vec<PathBuf> = std::fs::read_dir(input)
                .map_err(|e| format!("{}: {e}", input.display()))?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| is_jpeg(p))
                .collect();
            found.sort();
            files.extend(found);
        } else {
            files.push(input.clone());
        }
    }
    if files.is_empty() {
        return Err("no JPEG images given".into());
    }
    Ok(files)
}

/// Decodes every image `rounds` times, one after another on this thread.
pub fn bench(args: &BenchArgs) -> Result<BenchReport, String> {
    let files = jpeg_files(&args.inputs)?;
    let images: Vec<Vec<u8>> = files
        .iter()
        .map(|p| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display())))
        .collect::<Result<_, _>>()?;
    let (width, height) = styx_record::jpeg_size(&images[0])
        .map_err(|why| format!("{}: {why}", files[0].display()))?;
    let largest = images.iter().map(Vec::len).max().unwrap_or(0);
    let input_pool = FramePool::<()>::host(images.len(), BufferSize::new(largest, 0))
        .map_err(|e| format!("input pool: {e:?}"))?;
    let res = Resolution::new(width, height).ok_or("an empty image")?;
    let format = MediaFormat::with_defaults(FourCc::MJPG, res);
    // Each image in an input frame of its own bytes, made once, before the clock starts.
    let mut inputs = Vec::with_capacity(images.len());
    for (n, image) in images.iter().enumerate() {
        let layouts = Layouts::new(&[PlaneLayout::new(0, image.len(), image.len())])
            .ok_or("one plane has no layout")?;
        let mut lease = input_pool
            .acquire(FrameEntry::new(n as u64, 0, format, layouts))
            .map_err(|e| format!("input frame: {e:?}"))?;
        lease.write().ok_or("a new frame is shared")?.bytes()[..image.len()].copy_from_slice(image);
        inputs.push(lease);
    }
    let mut runner = DecodeRunner::new(args.engine);
    // The first decode makes the decoder and its pool: outside the measured run.
    if let Err(e @ (DecodeError::Setup(_) | DecodeError::Pool(_))) = runner.process(&inputs[0]) {
        return Err(e.to_string());
    }
    runner.forget_times();
    let cpu0 = own_cpu_ns();
    let wall0 = monotonic_ns();
    for _ in 0..args.rounds {
        for input in &inputs {
            // A frame that does not decode is counted in the runner's errors.
            let _ = runner.process(input);
        }
    }
    let wall_ns = monotonic_ns().saturating_sub(wall0);
    let cpu_ns = own_cpu_ns().saturating_sub(cpu0);
    let mean_bytes = images.iter().map(|i| i.len() as u64).sum::<u64>() / images.len() as u64;
    Ok(BenchReport {
        engine: args.engine,
        images: images.len(),
        width,
        height,
        mean_bytes,
        stats: runner.stats(),
        cpu_ns,
        wall_ns,
    })
}
