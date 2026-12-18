//! The back end configuration for a stream of frames: [`IspSettings`] mapped into the Lemnos
//! library's [`BackEnd`] and prepared into the tiles config its jobs carry.
//!
//! The geometry (input, the two outputs, the temporal denoise buffers) is fixed when the builder
//! is made. Each frame's settings are applied to a copy of that template, which is cheap (the
//! template holds no heap), and prepared into the builder's own config buffer, so a frame after
//! the first allocates nothing here.

use std::sync::LazyLock;

use styx_aaa::{LensShading, Pwl, SharpenParams};
use styx_format::{ColorRange, ColorSpace, MediaFormat};
use styx_frame::Layouts;
use styx_settings::IspSettings;

use crate::PispError;
use crate::format::{format_or_refuse, is_yuv};
use styx_lemnos::pisp::be::defaults::{self, Encoding, ResampleFilter};
use styx_lemnos::pisp::be::lsc::{pack_lut, resample_table};
use styx_lemnos::pisp::be::{BackEnd, BeCacExtra, SplitJobs, split_tiles};
use styx_lemnos::pisp::format::compute_stride_align;
use styx_lemnos::pisp::uapi::{
    BayerOrder, BeCdnConfig, BeCropConfig, BeDpcConfig, BeGeqConfig, BeLscConfig, BeLscExtra,
    BeOutputFormatConfig, BeResampleExtra, BeSdnConfig, BeSharpenConfig, BeTdnConfig,
    BeTilesConfig, Branch, ImageFormatConfig, rgb_enable,
};

/// One back-end output: its picture (the size, the FourCc and the colour space and range) and the
/// stride it is laid out with, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Output {
    pub media: MediaFormat,
    /// Bytes each row is aligned to (the stride is at least the packed row).
    pub stride_align: u32,
}

impl Output {
    /// The library's image configuration for this output, with its strides.
    pub fn image(&self) -> Result<ImageFormatConfig, PispError> {
        let r = self.media.resolution;
        let width = u16::try_from(r.width.get())
            .map_err(|_| PispError::Config(format!("output width {} is too large", r.width)))?;
        let height = u16::try_from(r.height.get())
            .map_err(|_| PispError::Config(format!("output height {} is too large", r.height)))?;
        let mut image = ImageFormatConfig {
            width,
            height,
            format: format_or_refuse(self.media.code)?,
            stride: 0,
            stride2: 0,
        };
        compute_stride_align(&mut image, self.stride_align);
        Ok(image)
    }

    /// The colour encoding of this output's YCbCr conversion: `None` for an output with no
    /// chroma (RGB and grey). A YUV output takes the encoding its colour space and range name;
    /// a combination the library has no conversion for is refused, never guessed.
    pub fn encoding(&self) -> Result<Option<Encoding>, PispError> {
        if !is_yuv(self.media.code) {
            return Ok(None);
        }
        let encoding = match (self.media.color, self.media.range) {
            (ColorSpace::Bt601, ColorRange::Full) => Encoding::Jpeg,
            (ColorSpace::Bt601, ColorRange::Limited) => Encoding::Smpte170m,
            (ColorSpace::Bt709, ColorRange::Limited) => Encoding::Rec709,
            (ColorSpace::Bt709, ColorRange::Full) => Encoding::Rec709Full,
            (ColorSpace::Bt2020, ColorRange::Limited) => Encoding::Bt2020,
            (ColorSpace::Bt2020, ColorRange::Full) => Encoding::Bt2020Full,
            _ => {
                return Err(PispError::Unsupported(
                    "YUV output colour space and range the library has no conversion for",
                ));
            }
        };
        Ok(Some(encoding))
    }
}

/// The frame geometry the back end is set up for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// The raw input the front end gives (16-bit Bayer, the stride the front end writes).
    pub input: ImageFormatConfig,
    pub bayer: BayerOrder,
    /// Output 0 (full size) and output 1 (the 2x2 box at half size, or any size the resampler
    /// makes).
    pub outputs: [Output; 2],
    /// The temporal denoise buffers' format (the input's), when the buffers exist.
    pub tdn: Option<ImageFormatConfig>,
    /// The input row a frame is split at into two back-end jobs (see [`BackEndBuilder::split`]),
    /// `None` for one job per frame. The config is then prepared in horizontal stripes so the
    /// split can be made.
    pub slice_at: Option<u16>,
}

/// Settings a frame was given that the back end does not apply, each named with why. The frame is
/// made with everything else; the caller reports the set (it never refuses the frame).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeftOut(u8);

impl LeftOut {
    /// `denoise.dpc`: the back end has a defective pixel block, but what its coefficients mean
    /// for a correction strength is published by no source Styx may take values from (the uapi
    /// names the fields only), so Styx writes none and leaves the block off.
    pub const DPC: Self = Self(1);

    const ALL: [(Self, &'static str, &'static str); 1] = [(
        Self::DPC,
        "denoise.dpc",
        "no published meaning of the back end's defective pixel coefficients",
    )];

    /// Nothing left out.
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0 && other.0 != 0
    }

    fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Each setting left out: (its name in the settings, why).
    pub fn iter(self) -> impl Iterator<Item = (&'static str, &'static str)> {
        Self::ALL
            .into_iter()
            .filter(move |(f, ..)| self.contains(*f))
            .map(|(_, name, why)| (name, why))
    }
}

impl std::fmt::Display for LeftOut {
    /// `name (why), name (why)`; empty when nothing is left out.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, (name, why)) in self.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{name} ({why})")?;
        }
        Ok(())
    }
}

/// Stripes are cut this many rows above the split line, so the first stripe's input ends by it.
const STRIPE_MARGIN: u16 = 32;

/// Temporal denoise restarts its average above this exposure ratio between frames (the
/// ratio register holds up to 4).
const TDN_MAX_RATIO: f64 = 4.0;

/// Whether two [`IspSettings`] produce the same back-end hardware configuration (every field read
/// by [`apply`] and [`BackEndBuilder::update`], ignoring `from_frame`, `histogram_weights` and
/// `flicker_bands` which is already folded into `lens_shading`).
fn same_be_settings(a: &IspSettings, b: &IspSettings) -> bool {
    a.black_level == b.black_level
        && a.black_channels == b.black_channels
        && a.wb == b.wb
        && a.digital_gain == b.digital_gain
        && a.flicker == b.flicker
        && a.ccm == b.ccm
        && a.gamma == b.gamma
        && a.lens_shading == b.lens_shading
        && a.denoise == b.denoise
        && a.sharpen == b.sharpen
        && a.outputs == b.outputs
}

/// Copies only the fields read by [`same_be_settings`] and [`apply`], skipping
/// `histogram_weights` and `flicker_bands` so they never allocate in the config cache.
fn clone_be_settings_from(dst: &mut IspSettings, src: &IspSettings) {
    dst.from_frame = src.from_frame;
    dst.black_level = src.black_level;
    dst.black_channels = src.black_channels;
    dst.wb = src.wb;
    dst.digital_gain = src.digital_gain;
    dst.flicker = src.flicker;
    dst.ccm = src.ccm;
    dst.gamma.clone_from(&src.gamma);
    dst.lens_shading.clone_from(&src.lens_shading);
    dst.denoise = src.denoise;
    dst.sharpen = src.sharpen;
    dst.outputs.clone_from(&src.outputs);
}

static DEFAULT_GAMMA_POINTS: LazyLock<[(u32, u32); 65]> = LazyLock::new(|| {
    let to16 = |v: f64| (v.clamp(0.0, 1.0) * 65535.0).round() as u32;
    std::array::from_fn(|i| {
        let x = (f64::from(i as u32) / 64.0).powi(2);
        let y = if x <= 0.003_130_8 {
            12.92 * x
        } else {
            1.055 * x.powf(1.0 / 2.4) - 0.055
        };
        (to16(x), to16(y))
    })
});

/// Two-entry config cache so dual-camera stereo sharing one PiSP back end keeps both cameras'
/// steady-state [`BeTilesConfig`] hot without thrashing on alternating jobs.
const CACHE_SLOTS: usize = 2;

#[derive(Debug)]
struct CachedConfig {
    config: Box<BeTilesConfig>,
    settings: Option<IspSettings>,
    tdn: Option<Option<(u16, bool)>>,
    left_out: LeftOut,
    generation: u64,
}

impl CachedConfig {
    fn empty() -> Self {
        Self {
            config: Box::<BeTilesConfig>::default(),
            settings: None,
            tdn: None,
            left_out: LeftOut::default(),
            generation: 0,
        }
    }
}

/// See the [module documentation](self).
#[derive(Debug)]
pub struct BackEndBuilder {
    template: BackEnd,
    cache: [CachedConfig; CACHE_SLOTS],
    /// Index in `cache` holding the config for the last [`Self::update`] (or template at init).
    active: usize,
    /// Monotonic generation stamped on each freshly prepared `BeTilesConfig`.
    next_generation: u64,
    /// The two outputs' images as the configuration has them (sizes, FourCc format, strides).
    images: [ImageFormatConfig; 2],
    /// The geometry's outputs, which the settings' `outputs` must agree with.
    outputs: [MediaFormat; 2],
    tdn_on: bool,
    /// Exposure of the last frame that read temporal denoise (`None`: the next starts over).
    tdn_last: Option<f64>,
    /// The tone curve's points, rebuilt into the same buffer for every frame.
    gamma: Vec<(u32, u32)>,
    /// The settings the last [`Self::update`] left out of the frame.
    left_out: LeftOut,
    /// Cached resampled/packed lens-shading table so WB/exposure/gamma updates skip `resample_table`.
    last_lsc: Option<(LensShading, BeLscConfig)>,
    /// True when `geometry.bayer == BayerOrder::Greyscale`: suppresses colour-only blocks
    /// (demosaic, false colour, GEQ, CDN), locks neutral WB gains and identity CCM.
    monochrome: bool,
    #[cfg(test)]
    builds: u64,
}

impl BackEndBuilder {
    /// The builder for `geometry`. Fails if the library refuses the configuration, or an output
    /// is a picture the library cannot make or a YUV colour it cannot convert (before any frame
    /// is sent).
    pub fn new(geometry: &Geometry) -> Result<Self, PispError> {
        let [o0, o1] = geometry.outputs;
        let images = [o0.image()?, o1.image()?];
        let encodings = [o0.encoding()?, o1.encoding()?];
        let input = geometry.input;
        let mut be = BackEnd::simple_bayer(
            input,
            geometry.bayer,
            0,
            (1.0, 1.0, 1.0),
            None,
            images[0].format,
            encodings[0].map(Encoding::forward),
        );
        for (i, image) in images.iter().enumerate() {
            let branch = branch(i);
            be.set_output_format(
                branch,
                BeOutputFormatConfig {
                    image: *image,
                    ..Default::default()
                },
            );
            if (image.width, image.height) != (input.width, input.height) {
                be.set_smart_resize(branch, image.width, image.height);
            }
            let rgb = be.config().global.rgb_enables | rgb_enable::output(i);
            be.config_mut().global.rgb_enables = rgb;
            be.set_crop(branch, BeCropConfig::default());
        }
        if let Some(e) = encodings[1] {
            be.set_csc_encoding(Branch::One, e);
        }
        set_blocks_with_defaults(&mut be, geometry.bayer)?;
        if (
            u32::from(images[1].width) * 2,
            u32::from(images[1].height) * 2,
        ) == (u32::from(input.width), u32::from(input.height))
        {
            set_box_half(&mut be);
        }
        if let Some(f) = geometry.tdn {
            be.set_tdn_format(f);
        }
        if let Some(line) = geometry.slice_at {
            if line == 0 || u32::from(line) >= u32::from(input.height) {
                return Err(PispError::Config(format!(
                    "slice point row {line} is outside the {} rows of the frame",
                    input.height
                )));
            }
            be.set_max_stripe_height(line.saturating_sub(STRIPE_MARGIN));
        }
        // Pre-populate the default sRGB gamma curve on the template so `s.gamma.is_none()`
        // frames skip recomputing 65 `powf` calls on every config cache miss.
        be.set_gamma_curve(&*DEFAULT_GAMMA_POINTS);
        let rgb = be.config().global.rgb_enables | rgb_enable::GAMMA;
        be.config_mut().global.rgb_enables = rgb;
        let template = be;
        let mut cache = [CachedConfig::empty(), CachedConfig::empty()];
        template
            .clone()
            .prepare_into(&mut cache[0].config)
            .map_err(prepare_error)?;
        cache[0].generation = 1;
        Ok(Self {
            template,
            cache,
            active: 0,
            next_generation: 2,
            images,
            outputs: [o0.media, o1.media],
            tdn_on: geometry.tdn.is_some(),
            tdn_last: None,
            gamma: Vec::with_capacity(65),
            left_out: LeftOut::default(),
            last_lsc: None,
            monochrome: geometry.bayer == BayerOrder::Greyscale,
            #[cfg(test)]
            builds: 0,
        })
    }

    /// The configuration of output `i` as the back end writes it (size, format, strides).
    pub fn image(&self, i: usize) -> ImageFormatConfig {
        self.images[i]
    }

    /// Output `i`'s planes in its buffer, as the back end lays them out: plane 0 at offset 0,
    /// each later plane after the planes before it, with the chroma strides and line counts.
    pub fn layouts(&self, i: usize) -> Result<Layouts, PispError> {
        image_layouts(&self.images[i])
    }

    /// The config as of the last [`Self::update`] (the template's before the first).
    pub fn config(&self) -> &BeTilesConfig {
        &self.cache[self.active].config
    }

    /// Monotonic generation identifying the exact bytes currently in [`Self::config`]. Unchanged
    /// on cache hits, so callers with persistent read-only config DMA buffers can skip
    /// re-serializing and syncing when a buffer already holds this generation.
    pub fn config_generation(&self) -> u64 {
        self.cache[self.active].generation
    }

    /// The settings the last [`Self::update`] left out of the frame (empty before one).
    pub fn left_out(&self) -> LeftOut {
        self.left_out
    }

    /// Lets temporal denoise start its average over with the next frame.
    pub fn reset_tdn(&mut self) {
        self.tdn_last = None;
        for slot in &mut self.cache {
            slot.tdn = None;
        }
    }

    /// Maps `settings` for a frame exposed for `exposure` (exposure time x analogue gain x
    /// flicker correction, in any consistent unit) onto the config. Temporal denoise scales its
    /// average by the exposure ratio to the previous frame that read it.
    ///
    /// `settings.outputs`, when given, must name the outputs this builder was made for (the
    /// colour space and range are part of the YCbCr conversion, so a change needs a new builder).
    pub fn update(&mut self, settings: &IspSettings, exposure: f64) -> Result<(), PispError> {
        // Temporal denoise's state moves only for a frame that is made: a refusal below restores it.
        let before = self.tdn_last;
        let tdn = self.tdn_for(settings, exposure);
        let tdn_key = tdn.map(|(ratio, read)| (field(ratio, 16, 14), read));
        for (i, slot) in self.cache.iter().enumerate() {
            if slot.tdn == Some(tdn_key)
                && slot
                    .settings
                    .as_ref()
                    .is_some_and(|cached| same_be_settings(cached, settings))
            {
                self.active = i;
                self.left_out = slot.left_out;
                return Ok(());
            }
        }
        for (i, given) in settings.outputs.iter().enumerate() {
            let Some(made) = self.outputs.get(i) else {
                self.tdn_last = before;
                return Err(PispError::Config(format!(
                    "settings name output {i}, which this builder does not make"
                )));
            };
            if given != made {
                self.tdn_last = before;
                return Err(PispError::Config(format!(
                    "settings' output {i} is {given:?}; the builder was made for {made:?}"
                )));
            }
        }
        let mut be = self.template.clone();
        let left_out = match apply(
            &mut be,
            settings,
            &mut self.gamma,
            &mut self.last_lsc,
            self.monochrome,
        ) {
            Ok(left_out) => left_out,
            Err(e) => {
                self.tdn_last = before;
                return Err(e);
            }
        };
        match tdn {
            Some((ratio, read)) => {
                let t = settings.denoise.tdn.expect("temporal denoise settings");
                let cfg = BeTdnConfig {
                    ratio: field(ratio, 16, 14),
                    noise_constant: field(t.noise_constant, 16, 0),
                    noise_slope: field(t.noise_slope, 16, 8),
                    threshold: field(t.threshold, 16, 16),
                    reset: u8::from(!read),
                    ..Default::default()
                };
                be.set_tdn(Some(cfg), read);
            }
            None => be.set_tdn(None, false),
        }
        // Evict the non-active slot once the active slot is populated so two alternating cameras
        // sharing one back end never evict each other.
        let target = if self.cache[self.active].settings.is_some() {
            1 - self.active
        } else {
            self.active
        };
        if let Err(e) = be.prepare_into(&mut self.cache[target].config) {
            self.tdn_last = before;
            return Err(prepare_error(e));
        }
        let slot = &mut self.cache[target];
        slot.left_out = left_out;
        let cached = slot
            .settings
            .get_or_insert_with(|| IspSettings::neutral(0.0));
        clone_be_settings_from(cached, settings);
        slot.tdn = Some(tdn_key);
        slot.generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.active = target;
        self.left_out = left_out;
        #[cfg(test)]
        {
            self.builds += 1;
        }
        Ok(())
    }

    /// The temporal denoise ratio and whether the frame reads the average, or `None` when the
    /// frame has no temporal denoise.
    fn tdn_for(&mut self, settings: &IspSettings, exposure: f64) -> Option<(f64, bool)> {
        let exposure =
            Some(exposure).filter(|e| *e > 0.0 && self.tdn_on && settings.denoise.tdn.is_some());
        let Some(e) = exposure else {
            self.tdn_last = None;
            return None;
        };
        let ratio = self.tdn_last.map(|last| e / last);
        self.tdn_last = Some(e);
        match ratio {
            Some(r) if r < TDN_MAX_RATIO => Some((r, true)),
            _ => Some((1.0, false)),
        }
    }

    /// The frame split at row `line`: the first job runs once the rows up to `line` are in, the
    /// rest at the frame's end. `None` when the library cannot split it there.
    pub fn split(&self, line: u32) -> Option<SplitJobs> {
        split_tiles(self.config(), line)
    }
}

/// The library's branch for output `i`.
fn branch(i: usize) -> Branch {
    if i == 0 { Branch::Zero } else { Branch::One }
}

fn prepare_error(e: styx_lemnos::pisp::be::PrepareError) -> PispError {
    PispError::Config(format!("{e}"))
}

/// Applies `s` to `be`: the blocks the algorithms move, in the order that makes the black level
/// the denoise blocks read. Returns the settings it left out (see [`LeftOut`]).
fn apply(
    be: &mut BackEnd,
    s: &IspSettings,
    gamma: &mut Vec<(u32, u32)>,
    last_lsc: &mut Option<(LensShading, BeLscConfig)>,
    monochrome: bool,
) -> Result<LeftOut, PispError> {
    let mut left_out = LeftOut::default();
    be.set_black_levels(s.black_cfa().map(level16));
    let d = &s.denoise;
    if d.dpc != 0 {
        left_out.insert(LeftOut::DPC);
    }
    be.set_dpc(None::<BeDpcConfig>);
    be.set_geq(
        (!monochrome)
            .then_some(d.geq)
            .flatten()
            .map(|g| BeGeqConfig {
                offset: field(g.offset, 16, 0),
                slope_sharper: field(g.slope, 10, 10),
                min: 0,
                max: 0xffff,
            }),
    );
    be.set_sdn(d.sdn.map(|s| BeSdnConfig {
        leakage: field(1.0 - s.strength, 8, 8) as u8,
        noise_constant: field(s.noise_constant, 16, 0),
        noise_slope: field(s.noise_slope, 16, 8),
        noise_constant2: field(s.noise_constant2, 16, 0),
        noise_slope2: field(s.noise_slope2, 16, 8),
        ..Default::default()
    }));
    be.set_cdn(
        (!monochrome)
            .then_some(d.cdn)
            .flatten()
            .map(|c| BeCdnConfig {
                thresh: field(c.threshold, 16, 0),
                iir_strength: field(c.strength, 8, 8) as u8,
                g_adjust: 0,
            }),
    );
    match &s.sharpen {
        None => be.set_sharpen(Some(defaults::SHARPEN_DEFAULT)),
        Some(p) => be.set_sharpen(Some(sharpen_scaled(p))),
    }
    .map_err(|e| PispError::Config(format!("sharpen: {e}")))?;
    if let Some(ls) = &s.lens_shading {
        let cached_lut = last_lsc
            .as_ref()
            .filter(|(prev, _)| prev == ls)
            .map(|(_, cfg)| cfg);
        if let Some(cfg) = cached_lut {
            be.set_lsc(*cfg, BeLscExtra::default());
        } else {
            let (w, h) = (ls.width as usize, ls.height as usize);
            let lsc =
                |t: &[f64]| resample_table(t, w, h).map_err(|e| PispError::Config(format!("{e}")));
            let table = if monochrome {
                let g = lsc(&ls.g)?;
                [g, g, g]
            } else {
                [lsc(&ls.r)?, lsc(&ls.g)?, lsc(&ls.b)?]
            };
            let cfg = pack_lut(&table);
            match last_lsc {
                Some((prev, prev_cfg)) => {
                    prev.clone_from(ls);
                    *prev_cfg = cfg;
                }
                None => *last_lsc = Some((ls.clone(), cfg)),
            }
            be.set_lsc(cfg, BeLscExtra::default());
        }
    }
    if monochrome {
        let dg = s.digital_gain * s.flicker;
        be.set_wb_gains(dg, dg, dg);
        be.set_ccm([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
    } else {
        let g = s.channel_gains();
        be.set_wb_gains(g[0], g[1], g[2]);
        be.set_ccm(s.ccm);
    }
    if let Some(curve) = s.gamma.as_ref().filter(|p| p.points().len() >= 2) {
        fill_gamma_points(Some(curve), gamma);
        be.set_gamma_curve(gamma);
        // Lemnos's `prepare_into` refuses an all-zero gamma LUT as an unconfigured block. When
        // brightness/contrast collapses the whole curve to black (for example `brightness = -1.0`),
        // raise the final knot by 1 LSB on the 16-bit scale (still 0 in 8-bit) with matching slope
        // from the previous knot so the curve stays monotonic and valid while outputting black.
        let lut = &mut be.config_mut().gamma.lut;
        if lut.iter().all(|&v| v == 0) {
            let last = lut.len() - 1;
            lut[last - 1] |= 1 << 16;
            lut[last] = 1;
        }
    }
    Ok(left_out)
}

/// The back end's blocks that have no settings of their own, each at the library's own default
/// (`be::defaults`), enabled or left off as dev's configuration has them. Sharpening is on with
/// its default unless the settings scale it (see [`apply`]).
///
/// The YCbCr conversion around sharpening and false colour is libpisp's full-range BT.601
/// (`jpeg`), as dev has it. Debinning is off, both directions included (its filter coefficients
/// are the library's, as dev writes them); demosaic and false colour run with their defaults;
/// tone mapping, saturation control, chromatic aberration and HOG are off. Both outputs'
/// resampler filters start at the library's Lanczos 3 coefficients (smart resize keeps them when
/// it turns on for ratios <= 2.1x, or writes a trapezoid above that); exact 2x2 half-size output 1
/// replaces its filter with the box filter ([`set_box_half`]).
fn set_blocks_with_defaults(be: &mut BackEnd, bayer: BayerOrder) -> Result<(), PispError> {
    be.set_ycbcr_encoding(Some(Encoding::Jpeg));
    be.set_debin(None)
        .map_err(|e| PispError::Config(format!("debin: {e}")))?;
    // The block is off, and so are its directions: dev's configuration has both enables at 0.
    let debin = &mut be.config_mut().debin;
    debin.h_enable = 0;
    debin.v_enable = 0;
    let demosaic = (bayer != BayerOrder::Greyscale).then_some(defaults::DEMOSAIC_DEFAULT);
    be.set_demosaic(demosaic);
    let false_colour = (bayer != BayerOrder::Greyscale).then_some(defaults::FALSE_COLOUR_DEFAULT);
    be.set_false_colour(false_colour);
    let mut combine = be.config().sh_fc_combine;
    combine.y_factor = defaults::SHFC_Y_FACTOR_DEFAULT;
    be.set_sh_fc_combine(combine);
    be.set_sharpen(Some(defaults::SHARPEN_DEFAULT))
        .map_err(|e| PispError::Config(format!("sharpen: {e}")))?;
    be.set_resample_default(Branch::Zero, ResampleFilter::Lanczos3);
    be.set_resample_default(Branch::One, ResampleFilter::Lanczos3);
    be.set_sat_control(None);
    be.set_tonemap(None)
        .map_err(|e| PispError::Config(format!("tone map: {e}")))?;
    be.set_cac(None, BeCacExtra::default());
    be.set_hog(None);
    Ok(())
}

/// The library's sharpening defaults scaled by the settings' three factors: the threshold factor
/// on each filter's threshold, the strength factor on both response strengths, the limit factor
/// on both limits. Styx's own mapping of the factors onto the library's fields; the factors are
/// 1 for the library's defaults, so the default block is unchanged.
pub fn sharpen_scaled(p: &SharpenParams) -> BeSharpenConfig {
    let mut s = defaults::SHARPEN_DEFAULT;
    let scale = |v: u16, k: f64| (f64::from(v) * k).round().clamp(0.0, f64::from(u16::MAX)) as u16;
    for t in &mut s.thresholds {
        t[0] = scale(t[0], p.threshold);
    }
    s.positive_strength = scale(s.positive_strength, p.strength);
    s.negative_strength = scale(s.negative_strength, p.strength);
    s.positive_limit = scale(s.positive_limit, p.limit);
    s.negative_limit = scale(s.negative_limit, p.limit);
    s
}

/// The planes of an image in its buffer, as the back end lays them out (see
/// [`BackEndBuilder::layouts`]): plane 0 at offset 0 with `stride` bytes a line, then each
/// later plane with `stride2` bytes a line and its own line count (halved for 4:2:0).
pub fn image_layouts(image: &ImageFormatConfig) -> Result<Layouts, PispError> {
    let planes = styx_lemnos::pisp::format::num_planes(image.format);
    let mut out = Vec::with_capacity(planes);
    let mut offset = 0usize;
    for plane in 0..planes {
        let stride = if plane == 0 {
            image.stride
        } else {
            image.stride2
        };
        let stride = usize::try_from(stride)
            .map_err(|_| PispError::Config("negative stride".to_string()))?;
        let len = styx_lemnos::pisp::format::plane_size(image, plane);
        out.push(styx_frame::PlaneLayout::new(offset, stride, len));
        offset += len;
    }
    Layouts::new(&out).ok_or_else(|| PispError::Config("too many planes".to_string()))
}

/// A normalised level on the 16-bit scale the PiSP works in.
pub fn level16(v: f64) -> u16 {
    (v * 65536.0).round().clamp(0.0, 65535.0) as u16
}

/// `v` as an unsigned fixed-point register field of `bits` bits with `frac` fractional bits,
/// rounded and clamped.
fn field(v: f64, bits: u32, frac: u32) -> u16 {
    let max = f64::from((1u32 << bits) - 1);
    (v * f64::from(1u32 << frac)).round().clamp(0.0, max) as u16
}

/// The tone curve as `(x, y)` points on 16-bit scales; the sRGB curve (65 points) when `None`.
pub fn gamma_points(curve: Option<&Pwl>) -> Vec<(u32, u32)> {
    let mut points = Vec::new();
    fill_gamma_points(curve, &mut points);
    points
}

/// [`gamma_points`] into `points`, which is cleared first: no allocation once it has held the
/// longest curve (the builder keeps one for every frame's configuration).
pub fn fill_gamma_points(curve: Option<&Pwl>, points: &mut Vec<(u32, u32)>) {
    let to16 = |v: f64| (v.clamp(0.0, 1.0) * 65535.0).round() as u32;
    points.clear();
    match curve {
        Some(p) if p.points().len() >= 2 => {
            points.extend(p.points().iter().map(|&(x, y)| (to16(x), to16(y))));
        }
        _ => points.extend_from_slice(&*DEFAULT_GAMMA_POINTS),
    }
}

/// Output 1 as a 2x2 box average of output 1's input: the resampler at a step of exactly 2 with
/// two equal taps (`[0, 0, 512, 512, 0, 0]` per phase), as the library's `box2` and the CPU's
/// half-size filter.
fn set_box_half(be: &mut BackEnd) {
    let out = be.config().output_format[1].image;
    let (w, h) = (out.width, out.height);
    be.set_resample_step(Branch::One, None);
    be.set_smart_resize(Branch::One, 0, 0);
    let mut rgb =
        be.config().global.rgb_enables & !(rgb_enable::downscale(1) | rgb_enable::resample(1));
    be.set_resample(
        Branch::One,
        BeResampleExtra {
            scaled_width: w,
            scaled_height: h,
            ..Default::default()
        },
    );
    let step = 2u16 << 12;
    be.set_resample_step(Branch::One, Some((step, step)));
    be.set_resample_filter(Branch::One, &styx_lemnos::pisp::be::ops::BOX2);
    rgb |= rgb_enable::resample(1);
    be.config_mut().global.rgb_enables = rgb;
}

#[cfg(test)]
mod gamma_tests {
    use super::*;
    use std::time::Duration;
    use styx_aaa::algos::Contrast;
    use styx_aaa::tuning::ContrastTuning;
    use styx_aaa::{Algorithm, FrameMetadata, Params, StatsAccumulator};
    use styx_format::{FourCc, Resolution};

    #[test]
    fn extreme_brightness_and_contrast_curves_prepare_cleanly_for_pisp() {
        let res = Resolution::new(640, 400).expect("non-empty");
        let raw = MediaFormat::with_defaults(FourCc::BGGR10P, res);
        let out_media = MediaFormat::with_defaults(FourCc::NV12, res);
        let input = crate::InputForm::of(&raw)
            .expect("form")
            .image(&raw)
            .expect("image");
        let output = Output {
            media: out_media,
            stride_align: 64,
        };
        let geometry = Geometry {
            input,
            bayer: BayerOrder::Bggr,
            outputs: [output, output],
            tdn: None,
            slice_at: None,
        };
        let mut builder = BackEndBuilder::new(&geometry).expect("builder");

        let mut acc = StatsAccumulator::new(4, 4, 64, 0.99);
        for zy in 0..4 {
            for zx in 0..4 {
                acc.add(zx, zy, 0.25, 0.25, 0.25);
            }
        }
        let stats = acc.finish();
        let mut contrast_algo = Contrast::new(ContrastTuning::default());

        for (brightness, contrast) in [
            (-1.0, 1.0),
            (-0.98, 1.0),
            (0.0, 1.0),
            (1.0, 1.0),
            (-0.5, 0.0),
        ] {
            let mut meta = FrameMetadata::new(1, Duration::from_millis(4), 1.0, Duration::ZERO);
            meta.controls.brightness = brightness;
            meta.controls.contrast = contrast;
            let mut params = Params::default();
            contrast_algo.process(&stats, &meta, &mut params);

            let mut settings = IspSettings::neutral(0.0);
            settings.gamma = params.gamma;
            builder.update(&settings, 4000.0).unwrap_or_else(|e| {
                panic!("pisp prepare failed for brightness={brightness}, contrast={contrast}: {e}")
            });
            let lut = &builder.config().config.gamma.lut;
            assert!(
                lut.iter().any(|&v| v != 0),
                "gamma LUT must stay non-zero for PiSP (brightness={brightness}, contrast={contrast})"
            );
            if brightness == -1.0 {
                // Still black (<= 1 LSB on the 16-bit scale -> 0 in 8-bit) and monotonic.
                assert!(lut.iter().all(|&v| (v & 0xffff) <= 1), "{lut:?}");
                assert_eq!(lut[lut.len() - 2] >> 16, 1);
                assert_eq!(lut[lut.len() - 1] & 0xffff, 1);
            }
        }
    }

    #[test]
    fn monochrome_raw_disables_colour_blocks_and_prepares_for_pisp() {
        use styx_lemnos::pisp::uapi::bayer_enable;

        for (code, expected_form, expected_bits) in [
            (FourCc::Y10P, crate::InputForm::Raw10Unpacked, 10),
            (FourCc::GREY, crate::InputForm::Bayer8, 8),
        ] {
            let res = Resolution::new(1280, 800).expect("non-empty");
            let raw = MediaFormat::with_defaults(code, res);
            let form = crate::InputForm::of(&raw).expect("mono form");
            assert_eq!(form, expected_form);
            let bayer = crate::InputForm::bayer(&raw).expect("mono bayer");
            assert_eq!(bayer, BayerOrder::Greyscale);
            let stats = form.stats_config(&raw).expect("mono stats");
            assert_eq!(stats.cfa, styx_aaa::Cfa::Mono);
            assert_eq!(stats.bits, expected_bits);

            let input = form.image(&raw).expect("input image");
            let out_media = MediaFormat::with_defaults(FourCc::NV12, res);
            let output = Output {
                media: out_media,
                stride_align: 64,
            };
            let geometry = Geometry {
                input,
                bayer,
                outputs: [output, output],
                tdn: None,
                slice_at: None,
            };
            let mut builder = BackEndBuilder::new(&geometry).expect("mono builder");
            let mut settings = IspSettings::neutral(0.0625);
            settings.wb = [1.8, 1.0, 2.2];
            settings.digital_gain = 1.5;
            settings.ccm = [1.4, -0.2, -0.2, -0.1, 1.2, -0.1, -0.2, -0.2, 1.4];
            settings.denoise.geq = Some(styx_aaa::GeqParams {
                offset: 100.0,
                slope: 0.01,
            });
            settings.denoise.cdn = Some(styx_aaa::CdnParams {
                threshold: 200.0,
                strength: 0.5,
            });
            builder.update(&settings, 4000.0).expect("mono update");
            let g = builder.config().config.global;
            assert_eq!(g.bayer_enables & bayer_enable::GEQ, 0, "{code}");
            assert_eq!(g.bayer_enables & bayer_enable::DEMOSAIC, 0, "{code}");
            assert_eq!(g.bayer_enables & bayer_enable::CDN, 0, "{code}");
            assert_eq!(g.rgb_enables & rgb_enable::FALSE_COLOUR, 0, "{code}");
            // WB gains locked neutral (all equal to digital_gain), CCM locked identity.
            let wb = builder.config().config.wbg;
            assert_eq!(wb.gain_r, wb.gain_g, "{code}");
            assert_eq!(wb.gain_b, wb.gain_g, "{code}");
        }
    }

    #[test]
    fn ov4688_4mp_bggr10_geometry_prepares_for_pisp() {
        let full = Resolution::new(2688, 1520).expect("4MP");
        let half = Resolution::new(1344, 760).expect("2MP");
        let raw = MediaFormat::with_defaults(FourCc::BGGR10P, full);
        let form = crate::InputForm::of(&raw).expect("bggr10p form");
        assert_eq!(form, crate::InputForm::Raw10Unpacked);
        assert_eq!(
            crate::InputForm::bayer(&raw).expect("bggr"),
            BayerOrder::Bggr
        );
        let geometry = Geometry {
            input: form.image(&raw).expect("input"),
            bayer: BayerOrder::Bggr,
            outputs: [
                Output {
                    media: MediaFormat::with_defaults(FourCc::NV12, full),
                    stride_align: 64,
                },
                Output {
                    media: MediaFormat::with_defaults(FourCc::NV12, half),
                    stride_align: 64,
                },
            ],
            tdn: None,
            slice_at: None,
        };
        let mut builder = BackEndBuilder::new(&geometry).expect("4MP builder");
        builder
            .update(&IspSettings::neutral(0.0625), 5000.0)
            .expect("4MP update");
    }

    #[test]
    fn compressed_tdn_sets_compress_decompress_blocks_and_reuses_steady_config() {
        use styx_lemnos::pisp::format::{compute_stride_align, formats};
        use styx_lemnos::pisp::uapi::bayer_enable;

        let full = Resolution::new(1280, 800).expect("1280x800");
        let half = Resolution::new(640, 400).expect("640x400");
        let raw = MediaFormat::with_defaults(FourCc::BGGR10P, full);
        let form = crate::InputForm::of(&raw).expect("form");
        let input = form.image(&raw).expect("input");
        let mut tdn = ImageFormatConfig {
            width: input.width,
            height: input.height,
            format: formats::PISP_COMP1,
            stride: 0,
            stride2: 0,
        };
        compute_stride_align(&mut tdn, 64);
        assert_eq!(tdn.stride, 1280);

        let geometry = Geometry {
            input,
            bayer: BayerOrder::Bggr,
            outputs: [
                Output {
                    media: MediaFormat::with_defaults(FourCc::NV12, full),
                    stride_align: 64,
                },
                Output {
                    media: MediaFormat::with_defaults(FourCc::NV12, half),
                    stride_align: 64,
                },
            ],
            tdn: Some(tdn),
            slice_at: None,
        };
        let mut builder = BackEndBuilder::new(&geometry).expect("compressed TDN builder");
        let mut settings = IspSettings::neutral(0.0625);
        settings.denoise.tdn = Some(styx_aaa::TdnParams {
            noise_constant: 15.0,
            noise_slope: 3.0,
            threshold: 0.5,
        });

        // Frame 0: TDN reset (writes compressed average, does not read/decompress).
        builder.update(&settings, 8000.0).expect("frame 0");
        let en0 = builder.config().config.global.bayer_enables;
        assert_ne!(en0 & bayer_enable::TDN_COMPRESS, 0);
        assert_ne!(en0 & bayer_enable::TDN_OUTPUT, 0);
        assert_eq!(en0 & bayer_enable::TDN_INPUT, 0);
        assert_eq!(en0 & bayer_enable::TDN_DECOMPRESS, 0);
        assert_eq!(builder.builds, 1);

        // Frame 1: reads and writes compressed average.
        builder.update(&settings, 8000.0).expect("frame 1");
        let en1 = builder.config().config.global.bayer_enables;
        assert_ne!(en1 & bayer_enable::TDN_INPUT, 0);
        assert_ne!(en1 & bayer_enable::TDN_DECOMPRESS, 0);
        assert_ne!(en1 & bayer_enable::TDN_COMPRESS, 0);
        assert_eq!(builder.builds, 2);

        // Frame 2: identical settings (only `from_frame` moved) + same exposure -> cache hit.
        settings.from_frame = 2;
        builder.update(&settings, 8000.0).expect("frame 2");
        assert_eq!(
            builder.builds, 2,
            "steady-state unchanged settings must skip BeTilesConfig rebuild"
        );

        // Frame 3: WB change invalidates cache.
        settings.wb = [1.5, 1.0, 1.3];
        builder.update(&settings, 8000.0).expect("frame 3");
        assert_eq!(builder.builds, 3);

        // Frame 4: exposure ratio change invalidates cache.
        builder.update(&settings, 4000.0).expect("frame 4");
        assert_eq!(builder.builds, 4);

        // Refused job -> reset_tdn forces reset = 1 (TDN_INPUT clear) on next frame.
        builder.reset_tdn();
        builder.update(&settings, 4000.0).expect("frame 5");
        assert_eq!(builder.builds, 5);
        let en5 = builder.config().config.global.bayer_enables;
        assert_eq!(en5 & bayer_enable::TDN_INPUT, 0);
        assert_eq!(en5 & bayer_enable::TDN_DECOMPRESS, 0);
    }

    #[test]
    fn dual_alternating_settings_hit_two_slot_cache_without_thrashing() {
        let mut input = ImageFormatConfig {
            width: 320,
            height: 240,
            format: styx_lemnos::pisp::format::formats::BAYER16,
            stride: 0,
            stride2: 0,
        };
        compute_stride_align(&mut input, 64);
        let out = |w, h| Output {
            media: MediaFormat::new(
                FourCc::NV12,
                Resolution::new(w, h).unwrap(),
                ColorSpace::Bt709,
                ColorRange::Limited,
            ),
            stride_align: 16,
        };
        let geometry = Geometry {
            input,
            bayer: BayerOrder::Rggb,
            outputs: [out(320, 240), out(160, 120)],
            tdn: None,
            slice_at: None,
        };
        let mut builder = BackEndBuilder::new(&geometry).expect("builder");
        let mut cam0 = IspSettings::neutral(0.0625);
        cam0.wb = [1.4, 1.0, 1.8];
        let mut cam1 = IspSettings::neutral(0.0625);
        cam1.wb = [1.2, 1.0, 2.1];

        // First frame for each camera populates the two cache slots.
        builder.update(&cam0, 0.0).expect("cam0 frame 0");
        let gain0 = builder.config().config.wbg.gain_r;
        builder.update(&cam1, 0.0).expect("cam1 frame 0");
        let gain1 = builder.config().config.wbg.gain_r;
        assert_ne!(gain0, gain1);
        assert_eq!(builder.builds, 2);

        // Alternating 20 more frames between cam0 and cam1 hits the 2-slot cache every time.
        for f in 1..=20u64 {
            cam0.from_frame = f;
            builder.update(&cam0, 0.0).expect("cam0 steady");
            assert_eq!(builder.config().config.wbg.gain_r, gain0);

            cam1.from_frame = f;
            builder.update(&cam1, 0.0).expect("cam1 steady");
            assert_eq!(builder.config().config.wbg.gain_r, gain1);
        }
        assert_eq!(
            builder.builds, 2,
            "two alternating cameras on one shared PiSP back end must not thrash config cache"
        );
    }

    #[test]
    fn lsc_cache_and_default_gamma_preserve_prepared_config_bytes() {
        use styx_lemnos::pisp::uapi::Wire as _;

        let mut input = ImageFormatConfig {
            width: 320,
            height: 240,
            format: styx_lemnos::pisp::format::formats::BAYER16,
            stride: 0,
            stride2: 0,
        };
        compute_stride_align(&mut input, 64);
        let out = |w, h| Output {
            media: MediaFormat::new(
                FourCc::NV12,
                Resolution::new(w, h).unwrap(),
                ColorSpace::Bt601,
                ColorRange::Full,
            ),
            stride_align: 16,
        };
        let geometry = Geometry {
            input,
            bayer: BayerOrder::Rggb,
            outputs: [out(320, 240), out(160, 120)],
            tdn: None,
            slice_at: None,
        };
        let mut cached = BackEndBuilder::new(&geometry).expect("cached builder");
        let mut fresh = BackEndBuilder::new(&geometry).expect("fresh builder");

        let mut s = IspSettings::neutral(0.0625);
        s.lens_shading = Some(LensShading {
            width: 4,
            height: 4,
            r: vec![1.2; 16],
            g: vec![1.0; 16],
            b: vec![1.3; 16],
            generation: 1,
        });
        s.histogram_weights = Some(styx_aaa::ZoneGrid::new(4, 4));

        // First call populates `last_lsc`; second call changes `wb` (cache miss, LSC cache hit).
        cached.update(&s, 0.0).expect("populate");
        s.wb = [1.5, 1.0, 1.7];
        cached.update(&s, 0.0).expect("wb miss with lsc hit");
        fresh.update(&s, 0.0).expect("fresh build");

        let mut got = vec![0u8; BeTilesConfig::SIZE];
        let mut want = vec![0u8; BeTilesConfig::SIZE];
        cached.config().write_to(&mut got).expect("write cached");
        fresh.config().write_to(&mut want).expect("write fresh");
        assert_eq!(got, want);
    }
}
