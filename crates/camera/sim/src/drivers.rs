//! The simulated camera drivers: a sensor, a receiver and an ISP, each speaking its Lemnos contract.
//!
//! Copied from Lemnos `testing/crates/camera-proof/tests/sim/mod.rs` at 04d09360 (test code there;
//! here it is a library module of `styx-sim`). The bus and the proof helpers are left out.
//!
//! The sensor and the receiver share one clock and one set of settings per camera (`silicon`),
//! found by the name the board gives them in their `config` table. The receiver latches and
//! publishes a frame when the camera grants it (see `silicon` for the clock). The sensor applies
//! each posted value on the frame the mode's delay says, and the frame carries sequence, identity
//! and size, and no pixel content: `styx-sim` renders the pixels into the lease it is given.
//!
//! The drivers keep no state across a restart. Each contract call that changes something is
//! appended to a log.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use lemnos_contract_camera_isp::{
    CameraIsp, ConfigLayout, Counters as IspCounters, IspInfo, IspInput, IspOutput, OutputLayout,
};
use lemnos_contract_camera_receiver::{
    BayerOrder, CameraReceiver, Counters, FrameLayout, FrameStarts, Limits, LinkConfig,
    MAX_STREAM_NAME, Packing,
};
use lemnos_contract_camera_sensor::{
    AppliedLanding, CLAMP_ANALOGUE_GAIN, CLAMP_EXPOSURE, CLAMP_FRAME_LENGTH, CameraSensor,
    Controls, EmbeddedData, FrameValues, GainLaw, GainRange, InForce, Landing, Mode, Rect,
    SensorInfo, fps_milli_of,
};
use lemnos_core::{
    Config, ConfigError, Health, Key, Kind, Lifecycle, Result, Status, StreamHandle, driver,
};

/// The settings the simulated sensor and receivers read: the camera whose silicon they share.
const CAMERA_KEYS: &[Key] = &[Key::required("camera", Kind::Str)];
/// A new instance of a sensor binds to a device that is alive once the injected fault is gone.
fn alive(clock: Arc<Silicon>) -> Arc<Silicon> {
    if clock.fault().is_none() {
        clock.revive();
    }
    clock
}

/// How often the sensor is ticked, so its health is read (nanoseconds).
const SENSOR_TICK_NS: u64 = 1_000_000;
use lemnos_hal::blocks::StreamFrame;

use crate::memory::Memory;
use crate::silicon::{self, Fault, SensorTiming, Silicon};

/// Calls in the order they arrived, across every simulated device in this process.
static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn log(entry: &str) {
    LOG.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(entry.to_string());
}

/// The contract calls the simulated drivers have taken, in arrival order, across every simulated
/// camera in this process.
pub fn call_log() -> Vec<String> {
    LOG.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Modes as (width, height). Every mode has the same pixel rate, so a mode's frame time follows
/// from its link alone, and its frame length is that time over the line time. No rate is listed:
/// the mode's frame length and line time give it.
pub(crate) const MODES: [(u32, u32); 2] = [(320, 40), (640, 40)];
const PIXEL_RATE_HZ: u64 = 1_536_000;
/// How often the receiver looks for a granted frame while it waits (nanoseconds).
const POLL_NS: u64 = 200_000;
/// Frames the receiver latches in one tick, at most.
const LATCH_PER_TICK: u32 = 64;

pub(crate) fn mode(index: usize, timing: SensorTiming) -> Option<Mode> {
    let (width, height) = *MODES.get(index)?;
    let link = LinkConfig {
        lanes: 2,
        virtual_channel: 0,
        data_type: 0x2b,
        bit_depth: 10,
        continuous_clock: false,
        width,
        height,
        pixel_rate_hz: PIXEL_RATE_HZ,
        link_rate_mbps: 1000,
    };
    // The shortest frame the mode runs: the frame time the link implies, in whole lines (rounded
    // down, so the frame never runs slower than the link carries it).
    // The frame's offset beyond its lines is one line time (see `frame_offset_ps` below), so the
    // lines of the shortest frame are the link's frame time less that offset, in whole lines.
    let line_time_ps = u64::from(silicon::LINE_TIME_PS as u32);
    let offset_ps = line_time_ps;
    let frame_length_min =
        (frame_interval_ns(&link) * 1_000).saturating_sub(offset_ps) / line_time_ps;
    let frame_length_min = u32::try_from(frame_length_min).ok()?;
    let line_time_ps = u32::try_from(line_time_ps).ok()?;
    let max_fps_milli = fps_milli_of(line_time_ps, offset_ps, frame_length_min)?;
    Some(Mode {
        link,
        bayer: BayerOrder::Rggb,
        max_fps_milli,
        line_time_ps,
        line_length: 1456,
        frame_length_min,
        frame_length_max: 52_000,
        exposure_min: 16,
        exposure_margin: 25,
        exposure_fraction_bits: silicon::EXPOSURE_FRACTION_BITS,
        crop: Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
        analogue_gain: GainRange {
            min: 16,
            max: 255,
            unity: silicon::GAIN_UNITY,
            step: 1,
            law: GainLaw::Linear,
        },
        digital_gain: GainRange::default(),
        exposure_delay: timing.exposure_delay,
        gain_delay: timing.gain_delay,
        frame_length_delay: timing.frame_length_delay,
        // One line time beyond the lines: a frame is `lines + 1` line times long, so the simulated
        // sensor's rates exercise the contract's offset (a reader that drops it runs 1 line in N short).
        frame_offset_ps: offset_ps,
        ..Mode::default()
    })
}

/// The shared clock named by a device's `camera` config entry.
fn clock(cfg: &Config<'_>) -> Result<Arc<Silicon>> {
    let name = cfg.str("camera").ok_or(Status::INVALID_ARGUMENT)?;
    silicon::lookup(name).ok_or(Status::NOT_FOUND)
}

#[driver("sim-sensor", provides = [CameraSensor])]
pub struct SimSensor {
    selected: Option<u16>,
    streaming: bool,
    applied: Option<FrameValues>,
    /// The `CLAMP_*` bits of the last request: the values the sensor could not take as asked.
    clamped: u8,
    clock: Option<Arc<Silicon>>,
    /// The reason this instance is dead, once an injected `Gone` fault reached it: the host binds
    /// the sensor again (a new instance, healthy). Set by the first `Gone` read and kept: a dead
    /// instance stays dead after the fault clears, so only a bind again brings the device back.
    gone: OnceLock<&'static str>,
}

impl Lifecycle for SimSensor {
    type Needs = SimSensorNeeds;
    // The sensor ticks so the host reads its health on a steady clock: a stall the test injects
    // is seen within a millisecond, not at the next contract call.
    const TICKS: bool = true;

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        Some(now_ns + SENSOR_TICK_NS)
    }

    fn health(&self) -> Health {
        if let Some(reason) = self.gone.get() {
            return Health::Gone(reason);
        }
        let fault = self.clock.as_deref().and_then(Silicon::fault);
        if let Some(silicon) = self.clock.as_deref() {
            silicon.note_health(fault.is_none());
        }
        match fault {
            Some(Fault::Failed(reason)) => Health::Failed(reason),
            // A device that stays dead: every bind reads it, until the fault is cleared.
            Some(Fault::Gone(reason)) => {
                if let Some(silicon) = self.clock.as_deref() {
                    silicon.mark_dead();
                }
                let _ = self.gone.set(reason);
                Health::Gone(reason)
            }
            None => {
                // A healthy read is the device alive again. An instance that started while the
                // fault was still set did not revive it at its start; without this, a fault
                // cleared between that start and this read left the device healthy and dead: it
                // made no frame again.
                if let Some(silicon) = self.clock.as_deref() {
                    silicon.revive();
                }
                Health::Ok
            }
        }
    }

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(CAMERA_KEYS)
    }

    fn start(_needs: SimSensorNeeds, cfg: &Config<'_>) -> Result<Self> {
        Ok(Self {
            selected: None,
            streaming: false,
            applied: None,
            clamped: 0,
            clock: Some(alive(clock(cfg)?)),
            gone: OnceLock::new(),
        })
    }
}

impl SimSensor {
    fn silicon(&self) -> Result<&Silicon> {
        self.clock.as_deref().ok_or(Status::INVALID_ARGUMENT)
    }

    /// The request as the sensor takes it: each value moved to the nearest one the selected mode
    /// allows, and the `CLAMP_*` bits of what was moved (kept as the last request's report). The
    /// exposure ceiling is the frame length less the mode's margin, where the frame length is the
    /// one asked for or, when none is, the one last written; a shorter frame also clamps an exposure
    /// that was written before, so the report names it.
    fn fit(&mut self, controls: Controls) -> Result<Controls> {
        let index = self.selected.ok_or(Status::INVALID_ARGUMENT)?;
        let timing = self.silicon()?.timing();
        let mode = mode(usize::from(index), timing).ok_or(Status::NOT_FOUND)?;
        let silicon = self.silicon()?;
        let mut clamped = 0;

        let frame_length = controls.frame_length.map(|lines| {
            let fit = lines.clamp(mode.frame_length_min, mode.frame_length_max);
            if fit != lines {
                clamped |= CLAMP_FRAME_LENGTH;
            }
            fit
        });
        let frame_length_now = frame_length
            .or_else(|| silicon.last_written(silicon::FRAME_LENGTH))
            .unwrap_or(mode.frame_length_min);
        let exposure_max = frame_length_now
            .saturating_sub(mode.exposure_margin)
            .checked_shl(u32::from(silicon::EXPOSURE_FRACTION_BITS))
            .unwrap_or(u32::MAX)
            .max(mode.exposure_min);
        let exposure_asked = match controls.exposure {
            Some(code) => Some(code),
            None if frame_length.is_some() => silicon.last_written(silicon::EXPOSURE),
            None => None,
        };
        let exposure = exposure_asked.map(|code| {
            let fit = code.clamp(mode.exposure_min, exposure_max);
            if fit != code {
                clamped |= CLAMP_EXPOSURE;
            }
            fit
        });
        let analogue_gain = controls.analogue_gain.map(|code| {
            let fit = code.clamp(mode.analogue_gain.min, mode.analogue_gain.max);
            if fit != code {
                clamped |= CLAMP_ANALOGUE_GAIN;
            }
            fit
        });
        self.clamped = clamped;
        Ok(Controls {
            exposure,
            analogue_gain,
            frame_length,
            digital_gain: controls.digital_gain,
        })
    }
}

impl CameraSensor for SimSensor {
    // The simulated sensor has no frame-start counts, so it refuses landings and the
    // landing reads (NOT_SUPPORTED, as a driver without them answers).
    fn post_values_at(&mut self, _values: FrameValues) -> Result<Landing> {
        Err(Status::NOT_SUPPORTED)
    }

    fn applied_landing(&mut self) -> Result<Option<AppliedLanding>> {
        Err(Status::NOT_SUPPORTED)
    }

    fn post_values_for(&mut self, _frame: u64, _values: FrameValues) -> Result<Landing> {
        Err(Status::NOT_SUPPORTED)
    }

    /// The codes in force on the newest latched frame, in the contract's units (exposure in whole
    /// lines), with the clamp bits of the last request.
    fn in_force(&mut self) -> Result<InForce> {
        let held = self.silicon()?.latest_in_force().unwrap_or_default();
        Ok(InForce {
            exposure_lines: held
                .exposure
                .map(|code| code >> silicon::EXPOSURE_FRACTION_BITS),
            analogue_gain: held.gain,
            frame_length: held.frame_length,
            clamped: self.clamped,
        })
    }

    fn set_exposure(&mut self, _lines: u32) -> Result<Landing> {
        Err(Status::NOT_SUPPORTED)
    }

    fn set_analogue_gain(&mut self, _code: u32) -> Result<Landing> {
        Err(Status::NOT_SUPPORTED)
    }

    fn set_frame_length(&mut self, _lines: u32) -> Result<Landing> {
        Err(Status::NOT_SUPPORTED)
    }

    fn info(&mut self) -> Result<SensorInfo> {
        Ok(SensorInfo {
            modes: MODES.len() as u16,
            array_width: 1280,
            array_height: 800,
            test_patterns: 0,
            embedded_data: EmbeddedData::None,
        })
    }

    fn identity(&mut self, _into: &mut [u8]) -> Result<usize> {
        // No kernel names the simulated sensor, so its name is unknown and matches nothing.
        Err(Status::NOT_SUPPORTED)
    }

    fn mode(&mut self, index: u16) -> Result<Mode> {
        let timing = self.silicon()?.timing();
        mode(usize::from(index), timing).ok_or(Status::NOT_FOUND)
    }

    fn select_mode(&mut self, index: u16) -> Result<()> {
        if self.streaming {
            return Err(Status::BUSY);
        }
        if mode(usize::from(index), SensorTiming::default()).is_none() {
            return Err(Status::NOT_FOUND);
        }
        log("sensor.select_mode");
        self.selected = Some(index);
        Ok(())
    }

    fn selected(&mut self) -> Result<Option<u16>> {
        Ok(self.selected)
    }

    fn start(&mut self) -> Result<()> {
        if self.selected.is_none() {
            return Err(Status::INVALID_ARGUMENT);
        }
        log("sensor.start");
        self.streaming = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        log("sensor.stop");
        self.streaming = false;
        Ok(())
    }

    /// Writes `controls` to show on the next frame to be latched.
    fn set_controls(&mut self, controls: Controls) -> Result<()> {
        if self.selected.is_none() {
            return Err(Status::INVALID_ARGUMENT);
        }
        log("sensor.set_controls");
        let controls = self.fit(controls)?;
        let silicon = self.silicon()?;
        if let Some(code) = controls.exposure {
            silicon.set_now(silicon::EXPOSURE, Some(code));
        }
        if let Some(code) = controls.analogue_gain {
            silicon.set_now(silicon::GAIN, Some(code));
        }
        if let Some(code) = controls.frame_length {
            silicon.set_now(silicon::FRAME_LENGTH, Some(code));
        }
        Ok(())
    }

    /// Posts `values` during the last latched frame: each control shows from that frame plus its
    /// delay. Exposure and gain posted together show together only when their delays are equal.
    fn post_values(&mut self, values: FrameValues) -> Result<()> {
        if self.selected.is_none() {
            return Err(Status::INVALID_ARGUMENT);
        }
        let controls = self.fit(values.controls)?;
        let silicon = self.silicon()?;
        if let Some(code) = controls.exposure {
            silicon.post(silicon::EXPOSURE, Some(code));
        }
        if let Some(code) = controls.analogue_gain {
            silicon.post(silicon::GAIN, Some(code));
        }
        if let Some(code) = controls.frame_length {
            silicon.post(silicon::FRAME_LENGTH, Some(code));
        }
        self.applied = Some(FrameValues {
            identity: values.identity,
            controls,
        });
        Ok(())
    }

    fn applied(&mut self) -> Result<Option<FrameValues>> {
        Ok(self.applied)
    }

    fn set_flips(&mut self, _horizontal: bool, _vertical: bool) -> Result<BayerOrder> {
        Err(Status::NOT_SUPPORTED)
    }

    fn set_test_pattern(&mut self, code: u16) -> Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(Status::INVALID_ARGUMENT)
        }
    }
}

#[driver("sim-receiver", provides = [CameraReceiver])]
pub struct SimReceiver {
    #[needs(free)]
    frames: StreamHandle,
    configured: Option<LinkConfig>,
    layout: Option<FrameLayout>,
    /// Frame time of the link, and the timestamp of the next frame made, while running.
    running: Option<Running>,
    counters: Counters,
    clock: Option<Arc<Silicon>>,
}

#[derive(Clone, Copy)]
struct Running {
    interval_ns: u64,
    next_ns: Option<u64>,
}

impl Lifecycle for SimReceiver {
    type Needs = SimReceiverNeeds;
    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(CAMERA_KEYS)
    }
    const TICKS: bool = true;

    fn start(needs: SimReceiverNeeds, cfg: &Config<'_>) -> Result<Self> {
        Ok(Self {
            frames: needs.frames,
            configured: None,
            layout: None,
            running: None,
            counters: Counters::default(),
            clock: Some(clock(cfg)?),
        })
    }

    /// Latches and publishes each frame the camera has granted, and asks to be looked at again
    /// soon: a frame is made when it is granted, not when its time comes.
    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        let running = self.running?;
        let silicon = self.clock.clone()?;
        let size = self.layout.map_or(0, |layout| layout.size);
        let mut next = running.next_ns.unwrap_or(now_ns);
        // At most this many frames per tick: a free-running camera would otherwise hold the tick for
        // ever; the next tick takes up the rest.
        for _ in 0..LATCH_PER_TICK {
            let Some(id) = silicon.latch() else { break };
            match self.frames.next_buffer() {
                Ok(Some(buffer)) => {
                    let frame = StreamFrame {
                        buffer,
                        bytes: size,
                        sequence: id,
                        identity: id,
                        timestamp_ns: next,
                        ..Default::default()
                    };
                    match self.frames.publish(frame) {
                        Ok(()) => self.counters.frames += 1,
                        Err(_) => self.counters.errors += 1,
                    }
                }
                Ok(None) => self.counters.dropped += 1,
                Err(_) => self.counters.errors += 1,
            }
            next = next.saturating_add(running.interval_ns);
        }
        if let Some(running) = self.running.as_mut() {
            running.next_ns = Some(next);
        }
        Some(now_ns.saturating_add(POLL_NS))
    }
}

impl CameraReceiver for SimReceiver {
    // Added at Lemnos 41736042 (U2d): this simulated receiver has no inputs, so NOT_SUPPORTED.
    fn inputs(&mut self, _into: &mut [u8]) -> core::result::Result<usize, lemnos_core::Status> {
        Err(lemnos_core::Status::NOT_SUPPORTED)
    }

    fn input(&mut self) -> core::result::Result<u32, lemnos_core::Status> {
        Err(lemnos_core::Status::NOT_SUPPORTED)
    }

    fn frame_starts(&mut self) -> Result<Option<FrameStarts>> {
        Err(Status::NOT_SUPPORTED)
    }

    fn limits(&mut self) -> Result<Limits> {
        Ok(Limits {
            max_lanes: 2,
            max_link_rate_mbps: 1500,
            max_width: 4096,
            max_height: 4096,
        })
    }

    fn configure(&mut self, link: LinkConfig, packing: Packing) -> Result<FrameLayout> {
        if self.running.is_some() {
            return Err(Status::BUSY);
        }
        if link.lanes == 0
            || link.lanes > 2
            || link.width == 0
            || link.height == 0
            || link.pixel_rate_hz == 0
            || !matches!(link.bit_depth, 8 | 10 | 12)
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        log("receiver.configure");
        let line = match packing {
            Packing::Packed => (u64::from(link.width) * u64::from(link.bit_depth)).div_ceil(8),
            Packing::Unpacked16 => u64::from(link.width) * 2,
        };
        let stride = line.next_multiple_of(16);
        let layout = FrameLayout {
            width: link.width,
            height: link.height,
            bit_depth: link.bit_depth,
            packing,
            stride: u32::try_from(stride).map_err(|_| Status::INVALID_ARGUMENT)?,
            size: u32::try_from(stride * u64::from(link.height))
                .map_err(|_| Status::INVALID_ARGUMENT)?,
        };
        self.configured = Some(link);
        self.layout = Some(layout);
        Ok(layout)
    }

    fn link(&mut self) -> Result<Option<LinkConfig>> {
        Ok(self.configured)
    }

    fn frame_stream(&mut self, into: &mut [u8]) -> Result<usize> {
        let name = b"frames";
        debug_assert!(name.len() <= MAX_STREAM_NAME);
        into.get_mut(..name.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?
            .copy_from_slice(name);
        Ok(name.len())
    }

    fn start(&mut self) -> Result<()> {
        let link = self.configured.ok_or(Status::INVALID_ARGUMENT)?;
        if self.running.is_some() {
            return Err(Status::BUSY);
        }
        log("receiver.start");
        self.counters = Counters::default();
        self.running = Some(Running {
            interval_ns: frame_interval_ns(&link),
            next_ns: None,
        });
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        log("receiver.stop");
        self.running = None;
        Ok(())
    }

    fn counters(&mut self) -> Result<Counters> {
        Ok(self.counters)
    }

    fn feeds(&mut self, _into: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    fn embedded_stream(&mut self, _into: &mut [u8]) -> Result<usize> {
        // The simulated receiver captures no embedded lines.
        Ok(0)
    }

    fn source(&mut self, _into: &mut [u8]) -> Result<usize> {
        // No kernel describes the simulated input, so what is wired to it is unknown.
        Err(Status::NOT_SUPPORTED)
    }

    fn layout(&mut self) -> Result<Option<FrameLayout>> {
        Ok(self.layout)
    }
}

/// Frame time in nanoseconds for a link: its active pixels at its pixel rate.
fn frame_interval_ns(link: &LinkConfig) -> u64 {
    let pixels = u128::from(link.width) * u128::from(link.height);
    let rate = u128::from(link.pixel_rate_hz.max(1));
    u64::try_from(pixels * 1_000_000_000 / rate)
        .unwrap_or(u64::MAX)
        .max(1)
}

#[driver("sim-isp", provides = [CameraIsp])]
pub struct SimIsp {
    input: Option<IspInput>,
    running: bool,
}

impl Lifecycle for SimIsp {
    type Needs = SimIspNeeds;

    fn start(_needs: SimIspNeeds, _cfg: &Config<'_>) -> Result<Self> {
        Ok(Self {
            input: None,
            running: false,
        })
    }
}

impl CameraIsp for SimIsp {
    fn input_layout(&mut self) -> Result<Option<OutputLayout>> {
        Err(Status::NOT_SUPPORTED)
    }

    fn output_layout(&mut self, _output: u8) -> Result<Option<OutputLayout>> {
        Err(Status::NOT_SUPPORTED)
    }

    fn info(&mut self) -> Result<IspInfo> {
        Ok(IspInfo {
            max_outputs: 0,
            max_width: 4096,
            max_height: 4096,
            config_layouts: 0,
            statistics_layout: 0,
            statistics_bytes: 0,
            ..Default::default()
        })
    }

    fn config_layout(&mut self, _index: u8) -> Result<ConfigLayout> {
        Err(Status::NOT_FOUND)
    }

    fn set_input(&mut self, input: IspInput) -> Result<()> {
        if self.running {
            return Err(Status::BUSY);
        }
        log("isp.set_input");
        self.input = Some(input);
        Ok(())
    }

    fn set_output(&mut self, _output: u8, _image: IspOutput) -> Result<OutputLayout> {
        Err(Status::NOT_FOUND)
    }

    fn clear_output(&mut self, _output: u8) -> Result<()> {
        Err(Status::NOT_FOUND)
    }

    fn config_stream(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn statistics_stream(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn input_stream(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn output_stream(&mut self, _output: u8, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_FOUND)
    }

    fn start(&mut self) -> Result<()> {
        if self.input.is_none() {
            return Err(Status::INVALID_ARGUMENT);
        }
        log("isp.start");
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        log("isp.stop");
        self.running = false;
        Ok(())
    }

    fn counters(&mut self) -> Result<IspCounters> {
        Ok(IspCounters::default())
    }
}

/// A board with one sensor, one receiver it links to, and the ISP that receiver links to. A decoy
/// receiver with no link is listed before the real one, so a tool that takes the first receiver
/// fails. `sensor_link` replaces the sensor's link when given. Every simulated device names the
/// camera `camera`, whose clock and timing they share. The receivers' streams are made of
/// `memory`.
pub(crate) fn board(camera: &str, sensor_link: Option<&str>, memory: Memory) -> String {
    let link = match sensor_link {
        Some(target) => format!("link = \"{target}\""),
        None => String::new(),
    };
    let memory = memory.line();
    format!(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"sim-camera\"\n\
         [[devices]]\nid = \"isp0\"\ndriver = \"sim-isp\"\n\
         [[devices]]\nid = \"csi-spare\"\ndriver = \"sim-receiver\"\n\
         config = {{ camera = \"{camera}\" }}\n\
         [devices.streams.frames]\nbuffers = 8\nbuffer_bytes = 32000\n{memory}\
         [[devices]]\nid = \"csi0\"\ndriver = \"sim-receiver\"\nlink = \"isp0\"\n\
         config = {{ camera = \"{camera}\" }}\n\
         [devices.streams.frames]\nbuffers = 8\nbuffer_bytes = 32000\n{memory}\
         [[devices]]\nid = \"cam0-sensor\"\ndriver = \"sim-sensor\"\n{link}\n\
         config = {{ camera = \"{camera}\" }}\n"
    )
}
