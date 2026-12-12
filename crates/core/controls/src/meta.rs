//! The per-frame metadata: what was in force and what the frame measured.

use crate::control::{Control, ControlValue, Rect};

/// Version of the metadata's byte layout (see [`FrameMetadata::to_bytes`]). Version 2 adds the
/// achieved frame rate at the end, version 3 the hop stamps ([`FrameHops`]) after it, version 4
/// the [`Hop::Exposure`] stamp after those. [`FrameMetadata::from_bytes`] reads versions 1 to 3
/// too (version 3's frames have no exposure stamp, version 2's no hop stamps, and version 1's no
/// achieved rate: 0), and refuses any other.
pub const WIRE_VERSION: u8 = 4;

/// Bytes of one control's value on the wire: a tag, then 17 bytes of payload.
const VALUE_BYTES: usize = 18;
/// Bytes of a version 1 blob: the length [`FrameMetadata::from_bytes`] still reads.
pub const WIRE_BYTES_V1: usize = 32 + Control::COUNT * VALUE_BYTES;
/// Bytes of a version 2 blob: the length [`FrameMetadata::from_bytes`] still reads.
pub const WIRE_BYTES_V2: usize = WIRE_BYTES_V1 + 4;
/// Bytes of a version 3 blob (four hop stamps): the length [`FrameMetadata::from_bytes`] still reads.
pub const WIRE_BYTES_V3: usize = WIRE_BYTES_V2 + 4 * 8;
/// Bytes of [`FrameMetadata::to_bytes`]'s output, and the length of a version 4 blob.
pub const WIRE_BYTES: usize = WIRE_BYTES_V2 + HOP_COUNT * 8;

/// A step a frame passes between the sensor and its readers, each stamped once in its metadata
/// ([`FrameHops`]) on `CLOCK_MONOTONIC`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hop {
    /// The middle of the frame's exposure, worked out from the sensor's timing as it was set for
    /// the frame (native: the exposure in force, the line time, the readout and where the
    /// receiver's stamp falls in it; see `styx-native-controls`' `ExposureTiming`). When present it
    /// is also the frame's time ([`FrameMetadata::sensor_timestamp_ns`] and the lease's), and
    /// [`Hop::Sensor`] keeps the receiver's own stamp: [`FrameMetadata::exposure_offset_ns`] is
    /// the difference. Absent when the backend does not know where the exposure sits; then the
    /// frame's time is the backend's stamp as given. On a rolling-shutter sensor it is the middle
    /// row's exposure middle.
    Exposure,
    /// The sensor's time for the frame, as the backend gives it (native: the receiver's stamp,
    /// V4L2: the driver's monotonic stamp, libcamera: `SensorTimestamp`). Absent when the backend
    /// has no time of its own for the frame (a stamp on arrival is not one).
    Sensor,
    /// Styx took the frame from the backend (the capture adapter's dequeue).
    Dequeued,
    /// An ISP finished the picture (the service's PiSP job or soft ISP). Absent on a raw frame.
    IspDone,
    /// The service handed the frame to its readers (just before it publishes it on a socket).
    Queued,
}

/// Hops in a [`FrameHops`].
pub const HOP_COUNT: usize = 5;

impl Hop {
    /// Every hop, in the order a frame passes them (the exposure first).
    pub const ALL: [Self; HOP_COUNT] = [
        Self::Exposure,
        Self::Sensor,
        Self::Dequeued,
        Self::IspDone,
        Self::Queued,
    ];

    /// The hop's position on the wire and in a [`FrameHops`]: the order the hops were added in
    /// (version 3's four, then version 4's [`Hop::Exposure`]), not [`Hop::ALL`]'s.
    pub const fn index(self) -> usize {
        match self {
            Self::Sensor => 0,
            Self::Dequeued => 1,
            Self::IspDone => 2,
            Self::Queued => 3,
            Self::Exposure => 4,
        }
    }

    /// Stamps this hop at `ns` in `blob`, a [`FrameMetadata::to_bytes`] output, in place: for a
    /// stamp taken after the blob was written (the service's `Queued`, per output). Does nothing to
    /// a blob that is not a version 4 one.
    pub fn stamp(self, blob: &mut [u8], ns: u64) {
        if blob.len() == WIRE_BYTES && blob[0] == WIRE_VERSION {
            let at = WIRE_BYTES_V2 + self.index() * 8;
            blob[at..at + 8].copy_from_slice(&ns.to_le_bytes());
        }
    }

    /// The name a tool gives it (`exposure`, `sensor`, `dequeued`, `isp_done`, `queued`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::Exposure => "exposure",
            Self::Sensor => "sensor",
            Self::Dequeued => "dequeued",
            Self::IspDone => "isp_done",
            Self::Queued => "queued",
        }
    }
}

/// A frame's hop stamps: `CLOCK_MONOTONIC` nanoseconds per [`Hop`], each absent until stamped
/// (and absent for good where the step cannot give a time). Plain data, `Copy`, no heap. On the
/// wire an absent stamp is 0, so a stamp of 0 reads as absent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FrameHops {
    ns: [u64; HOP_COUNT],
}

impl FrameHops {
    /// The stamp of `hop`, `None` when it was not stamped.
    pub const fn get(&self, hop: Hop) -> Option<u64> {
        match self.ns[hop.index()] {
            0 => None,
            ns => Some(ns),
        }
    }

    /// Stamps `hop` at `ns` (0 leaves it absent).
    pub const fn set(&mut self, hop: Hop, ns: u64) {
        self.ns[hop.index()] = ns;
    }

    /// Every hop with its stamp, in order.
    pub fn iter(&self) -> impl Iterator<Item = (Hop, Option<u64>)> + '_ {
        Hop::ALL.into_iter().map(|hop| (hop, self.get(hop)))
    }
}

/// What made a frame's pixels, as wire byte 1 of the metadata says ([`MadeBy::of`]): the camera's
/// own frame (0), or a picture an ISP made from it. Written over a blob from
/// [`FrameMetadata::to_bytes`] with [`MadeBy::mark`]; [`FrameMetadata::from_bytes`] reads any of
/// these and leaves the byte out of the struct, so a processed frame carries its raw frame's
/// metadata unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MadeBy {
    /// The camera's frame as it came (byte 0, what every blob carried before).
    Camera,
    /// The PiSP back end made the picture.
    Pisp,
    /// The soft ISP made the picture.
    Soft,
}

impl MadeBy {
    const fn code(self) -> u8 {
        match self {
            Self::Camera => 0,
            Self::Pisp => 1,
            Self::Soft => 2,
        }
    }

    const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Camera),
            1 => Some(Self::Pisp),
            2 => Some(Self::Soft),
            _ => None,
        }
    }

    /// The name a status or tool gives it (`camera`, `pisp`, `soft`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::Camera => "camera",
            Self::Pisp => "pisp",
            Self::Soft => "soft",
        }
    }

    /// Marks `blob` (a [`FrameMetadata::to_bytes`] output) as made by `self`. Does nothing to a
    /// blob too short to be one.
    pub fn mark(self, blob: &mut [u8]) {
        if let Some(byte) = blob.get_mut(1) {
            *byte = self.code();
        }
    }

    /// What made the frame `blob` describes; `None` when it is not a metadata blob this version
    /// reads.
    pub fn of(blob: &[u8]) -> Option<Self> {
        FrameMetadata::from_bytes(blob)?;
        Self::from_code(blob[1])
    }
}

/// Metadata of one frame. Fixed size, plain data, no heap: it is the `M` of a
/// `styx_frame::FramePool<M>`, so writing it for every frame allocates nothing.
///
/// `controls` is what each control was set to when the frame was captured, indexed by
/// [`Control::index`]. The measured fields are what the sensor or ISP reports for that frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FrameMetadata {
    /// The control values in force on this frame, indexed by [`Control::index`].
    pub controls: [ControlValue; Control::COUNT],
    /// Sensor timestamp, `CLOCK_MONOTONIC` nanoseconds.
    pub sensor_timestamp_ns: u64,
    /// Exposure time the frame was captured with, in microseconds.
    pub exposure_us: u32,
    /// Analogue gain the frame was captured with, in thousandths (1000 is 1.0x).
    pub analogue_gain_milli: u32,
    /// Digital gain applied, in thousandths (1000 is 1.0x).
    pub digital_gain_milli: u32,
    /// Scene brightness estimate in lux, when the backend has one.
    pub lux: Option<f32>,
    /// Colour temperature of the scene in kelvin, when the backend has one.
    pub colour_temperature_k: Option<u32>,
    /// The frame rate this frame was captured at, in thousandths of a frame per second, as the
    /// backend reports it (native: the frame length over the line time). 0 when unknown.
    pub achieved_fps_milli: u32,
    /// When the frame passed each step from the sensor to its readers ([`Hop`]), where known.
    pub hops: FrameHops,
}

impl FrameMetadata {
    /// The value of `control` in force on this frame.
    pub const fn control(&self, control: Control) -> ControlValue {
        self.controls[control.index()]
    }

    /// How far the frame's time was moved back from the receiver's stamp to the middle of its
    /// exposure, in nanoseconds: [`Hop::Sensor`] less [`Hop::Exposure`]. Negative where the
    /// exposure's middle is after the stamp (a rolling shutter's short exposure). `None` when
    /// either stamp is absent: the frame's time is then the backend's stamp as given.
    pub fn exposure_offset_ns(&self) -> Option<i64> {
        let sensor = i128::from(self.hops.get(Hop::Sensor)?);
        let exposure = i128::from(self.hops.get(Hop::Exposure)?);
        i64::try_from(sensor - exposure).ok()
    }
}

impl FrameMetadata {
    /// Writes the metadata into `out` as its fixed little-endian layout, [`WIRE_VERSION`] first,
    /// and returns [`WIRE_BYTES`]. Returns 0, writing nothing, when `out` is shorter than that.
    /// No heap is used.
    ///
    /// Layout: version (1), made by (1, [`MadeBy`]; zero here), sensor timestamp (u64), exposure (u32), analogue
    /// gain (u32), digital gain (u32), lux (present byte, then f32 bits), colour temperature
    /// (present byte, then u32), then each control in [`Control::index`] order as a tag (0 auto,
    /// 1 manual, 2 flag, 3 crop) and 17 bytes of payload (a u32, a flag byte, or a crop's present
    /// byte and four u32s), zero where unused; then (version 2) the achieved frame rate (u32); then
    /// each hop stamp in [`Hop::index`] order (u64, 0 when absent): version 3's four, then
    /// (version 4) [`Hop::Exposure`].
    pub fn to_bytes(&self, out: &mut [u8]) -> usize {
        let Some(out) = out.get_mut(..WIRE_BYTES) else {
            return 0;
        };
        out.fill(0);
        out[0] = WIRE_VERSION;
        out[WIRE_BYTES_V1..WIRE_BYTES_V2].copy_from_slice(&self.achieved_fps_milli.to_le_bytes());
        for (k, ns) in self.hops.ns.iter().enumerate() {
            let at = WIRE_BYTES_V2 + k * 8;
            out[at..at + 8].copy_from_slice(&ns.to_le_bytes());
        }
        out[2..10].copy_from_slice(&self.sensor_timestamp_ns.to_le_bytes());
        out[10..14].copy_from_slice(&self.exposure_us.to_le_bytes());
        out[14..18].copy_from_slice(&self.analogue_gain_milli.to_le_bytes());
        out[18..22].copy_from_slice(&self.digital_gain_milli.to_le_bytes());
        if let Some(lux) = self.lux {
            out[22] = 1;
            out[23..27].copy_from_slice(&lux.to_bits().to_le_bytes());
        }
        if let Some(k) = self.colour_temperature_k {
            out[27] = 1;
            out[28..32].copy_from_slice(&k.to_le_bytes());
        }
        for (index, value) in self.controls.iter().enumerate() {
            let at = 32 + index * VALUE_BYTES;
            let slot = &mut out[at..at + VALUE_BYTES];
            match *value {
                ControlValue::Auto => slot[0] = 0,
                ControlValue::Manual(v) => {
                    slot[0] = 1;
                    slot[1..5].copy_from_slice(&v.to_le_bytes());
                }
                ControlValue::Flag(on) => {
                    slot[0] = 2;
                    slot[1] = u8::from(on);
                }
                ControlValue::Crop(rect) => {
                    slot[0] = 3;
                    if let Some(r) = rect {
                        slot[1] = 1;
                        slot[2..6].copy_from_slice(&r.x.to_le_bytes());
                        slot[6..10].copy_from_slice(&r.y.to_le_bytes());
                        slot[10..14].copy_from_slice(&r.width.to_le_bytes());
                        slot[14..18].copy_from_slice(&r.height.to_le_bytes());
                    }
                }
            }
        }
        WIRE_BYTES
    }

    /// Reads metadata written by [`FrameMetadata::to_bytes`], version 4, or versions 3 to 1 (version
    /// 3's frames have no exposure stamp, version 2's no hop stamps, and version 1's no achieved
    /// rate: `achieved_fps_milli` is 0).
    /// `None` for another length, another
    /// version, a made-by byte this version does not know ([`MadeBy`]), or a tag or flag this
    /// version does not know.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let achieved = || {
            Some(u32::from_le_bytes(
                bytes[WIRE_BYTES_V1..WIRE_BYTES_V2].try_into().ok()?,
            ))
        };
        let mut hops = FrameHops::default();
        let mut read_hops = |count: usize| -> Option<()> {
            for (k, ns) in hops.ns.iter_mut().enumerate().take(count) {
                let at = WIRE_BYTES_V2 + k * 8;
                *ns = u64::from_le_bytes(bytes[at..at + 8].try_into().ok()?);
            }
            Some(())
        };
        let achieved_fps_milli: u32 = match (bytes.len(), bytes.first()) {
            (WIRE_BYTES, Some(&WIRE_VERSION)) => {
                read_hops(HOP_COUNT)?;
                achieved()?
            }
            (WIRE_BYTES_V3, Some(&3)) => {
                read_hops(4)?;
                achieved()?
            }
            (WIRE_BYTES_V2, Some(&2)) => achieved()?,
            (WIRE_BYTES_V1, Some(&1)) => 0,
            _ => return None,
        };
        MadeBy::from_code(bytes[1])?;
        let u32_at = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
        let u64_at = |at: usize| Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?));
        let lux = match bytes[22] {
            0 => None,
            1 => Some(f32::from_bits(u32_at(23)?)),
            _ => return None,
        };
        let colour_temperature_k = match bytes[27] {
            0 => None,
            1 => Some(u32_at(28)?),
            _ => return None,
        };
        let mut controls = [ControlValue::Auto; Control::COUNT];
        for (index, value) in controls.iter_mut().enumerate() {
            let at = 32 + index * VALUE_BYTES;
            let slot = &bytes[at..at + VALUE_BYTES];
            *value = match slot[0] {
                0 => ControlValue::Auto,
                1 => ControlValue::Manual(u32_at(at + 1)?),
                2 => match slot[1] {
                    0 => ControlValue::Flag(false),
                    1 => ControlValue::Flag(true),
                    _ => return None,
                },
                3 => match slot[1] {
                    0 => ControlValue::Crop(None),
                    1 => ControlValue::Crop(Some(Rect {
                        x: u32_at(at + 2)?,
                        y: u32_at(at + 6)?,
                        width: u32_at(at + 10)?,
                        height: u32_at(at + 14)?,
                    })),
                    _ => return None,
                },
                _ => return None,
            };
        }
        Some(Self {
            controls,
            sensor_timestamp_ns: u64_at(2)?,
            exposure_us: u32_at(10)?,
            analogue_gain_milli: u32_at(14)?,
            digital_gain_milli: u32_at(18)?,
            lux,
            colour_temperature_k,
            achieved_fps_milli,
            hops,
        })
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    fn sample() -> FrameMetadata {
        let mut controls = [ControlValue::Auto; Control::COUNT];
        controls[Control::Exposure.index()] = ControlValue::Manual(5_000);
        controls[Control::Gain.index()] = ControlValue::Manual(2_500);
        controls[Control::HFlip.index()] = ControlValue::Flag(true);
        controls[Control::Crop.index()] = ControlValue::Crop(Some(Rect {
            x: 1,
            y: 2,
            width: 3,
            height: 4,
        }));
        FrameMetadata {
            controls,
            sensor_timestamp_ns: 9_876_543_210,
            exposure_us: 5_000,
            analogue_gain_milli: 2_500,
            digital_gain_milli: 1_000,
            lux: Some(312.5),
            colour_temperature_k: Some(5_600),
            achieved_fps_milli: 119_880,
            hops: {
                let mut hops = FrameHops::default();
                hops.set(Hop::Sensor, 1_000);
                hops.set(Hop::Dequeued, 2_000);
                hops.set(Hop::Queued, 4_000);
                hops
            },
        }
    }

    #[test]
    fn a_version_two_blob_still_reads_and_its_hops_are_absent() {
        let meta = sample();
        let mut v3 = [0_u8; WIRE_BYTES];
        meta.to_bytes(&mut v3);
        let mut v2 = v3[..WIRE_BYTES_V2].to_vec();
        v2[0] = 2;
        let read = FrameMetadata::from_bytes(&v2).expect("version 2 reads");
        assert_eq!(
            FrameMetadata {
                hops: FrameHops::default(),
                ..meta
            },
            read
        );
        assert!(read.hops.iter().all(|(_, ns)| ns.is_none()));
        // A version 2 byte on a version 3 length, and the other way round, are refused.
        let mut wrong = v3;
        wrong[0] = 2;
        assert_eq!(FrameMetadata::from_bytes(&wrong), None);
        v2[0] = WIRE_VERSION;
        assert_eq!(FrameMetadata::from_bytes(&v2), None);
    }

    #[test]
    fn hop_stamps_round_trip_and_an_unstamped_hop_reads_absent() {
        let meta = sample();
        let mut out = [0_u8; WIRE_BYTES];
        meta.to_bytes(&mut out);
        let read = FrameMetadata::from_bytes(&out).expect("reads");
        assert_eq!(read.hops.get(Hop::Sensor), Some(1_000));
        assert_eq!(read.hops.get(Hop::Dequeued), Some(2_000));
        assert_eq!(read.hops.get(Hop::IspDone), None);
        assert_eq!(read.hops.get(Hop::Queued), Some(4_000));
        let mut stamped = out;
        Hop::IspDone.stamp(&mut stamped, 3_000);
        let read = FrameMetadata::from_bytes(&stamped).expect("reads");
        assert_eq!(read.hops.get(Hop::IspDone), Some(3_000));
        assert_eq!(read.hops.get(Hop::Queued), Some(4_000));
        let mut short = [0_u8; 8];
        Hop::Queued.stamp(&mut short, 1);
        assert_eq!(short, [0; 8]);
        let names: [&str; HOP_COUNT] = Hop::ALL.map(Hop::name);
        assert_eq!(
            names,
            ["exposure", "sensor", "dequeued", "isp_done", "queued"]
        );
    }

    #[test]
    fn the_exposure_stamp_round_trips_and_gives_the_offset_from_the_sensor_stamp() {
        let mut meta = sample();
        assert_eq!(
            meta.exposure_offset_ns(),
            None,
            "no exposure stamp: no offset"
        );
        meta.hops.set(Hop::Exposure, 400);
        meta.sensor_timestamp_ns = 400;
        let mut out = [0_u8; WIRE_BYTES];
        assert_eq!(meta.to_bytes(&mut out), WIRE_BYTES);
        let read = FrameMetadata::from_bytes(&out).expect("reads");
        assert_eq!(read, meta);
        assert_eq!(read.hops.get(Hop::Exposure), Some(400));
        assert_eq!(read.exposure_offset_ns(), Some(600));
        // A rolling shutter's short exposure: the middle after the stamp.
        meta.hops.set(Hop::Exposure, 1_250);
        assert_eq!(meta.exposure_offset_ns(), Some(-250));
        // The service's late stamp lands in its own place on a version 4 blob.
        Hop::Exposure.stamp(&mut out, 500);
        let read = FrameMetadata::from_bytes(&out).expect("reads");
        assert_eq!(read.hops.get(Hop::Exposure), Some(500));
        assert_eq!(read.hops.get(Hop::Queued), Some(4_000));
    }

    #[test]
    fn a_version_three_blob_still_reads_with_its_four_hops_and_no_exposure_stamp() {
        let mut meta = sample();
        meta.hops.set(Hop::Exposure, 400);
        let mut v4 = [0_u8; WIRE_BYTES];
        meta.to_bytes(&mut v4);
        let mut v3 = v4[..WIRE_BYTES_V3].to_vec();
        v3[0] = 3;
        let read = FrameMetadata::from_bytes(&v3).expect("version 3 reads");
        let mut want = meta;
        want.hops.set(Hop::Exposure, 0);
        assert_eq!(read, want);
        assert_eq!(read.exposure_offset_ns(), None);
        // A version 3 byte on a version 4 length, and the other way round, are refused, and the
        // service's late stamp leaves a version 3 blob alone.
        let mut wrong = v4;
        wrong[0] = 3;
        assert_eq!(FrameMetadata::from_bytes(&wrong), None);
        let before = v3.clone();
        Hop::Queued.stamp(&mut v3, 9);
        assert_eq!(v3, before);
        v3[0] = WIRE_VERSION;
        assert_eq!(FrameMetadata::from_bytes(&v3), None);
    }

    #[test]
    fn a_version_one_blob_still_reads_and_its_achieved_rate_is_unknown() {
        let meta = sample();
        let mut v3 = [0_u8; WIRE_BYTES];
        meta.to_bytes(&mut v3);
        let mut v1 = v3[..WIRE_BYTES_V1].to_vec();
        v1[0] = 1;
        let read = FrameMetadata::from_bytes(&v1).expect("version 1 reads");
        assert_eq!(read.achieved_fps_milli, 0);
        assert_eq!(
            FrameMetadata {
                achieved_fps_milli: 0,
                hops: FrameHops::default(),
                ..meta
            },
            read
        );
        let mut v1_long = v1.clone();
        v1_long.push(0);
        assert_eq!(FrameMetadata::from_bytes(&v1_long), None);
    }

    #[test]
    fn metadata_round_trips_every_field() {
        let meta = sample();
        let mut out = [0_u8; WIRE_BYTES];
        assert_eq!(meta.to_bytes(&mut out), WIRE_BYTES);
        assert_eq!(FrameMetadata::from_bytes(&out), Some(meta));
        let bare = FrameMetadata::default();
        let mut out = [0_u8; WIRE_BYTES];
        bare.to_bytes(&mut out);
        assert_eq!(FrameMetadata::from_bytes(&out), Some(bare));
    }

    #[test]
    fn a_short_buffer_a_wrong_version_and_a_wrong_length_are_refused() {
        let meta = sample();
        let mut small = [0_u8; WIRE_BYTES - 1];
        assert_eq!(meta.to_bytes(&mut small), 0);
        let mut out = [0_u8; WIRE_BYTES];
        meta.to_bytes(&mut out);
        let mut other_version = out;
        other_version[0] = WIRE_VERSION + 1;
        assert_eq!(FrameMetadata::from_bytes(&other_version), None);
        assert_eq!(FrameMetadata::from_bytes(&out[..WIRE_BYTES - 1]), None);
        let mut longer = out.to_vec();
        longer.push(0);
        assert_eq!(FrameMetadata::from_bytes(&longer), None);
        let mut bad_tag = out;
        bad_tag[32] = 9;
        assert_eq!(FrameMetadata::from_bytes(&bad_tag), None);
    }

    #[test]
    fn the_made_by_byte_marks_a_processed_frame_and_leaves_its_metadata_as_it_was() {
        let meta = sample();
        let mut out = [0_u8; WIRE_BYTES];
        meta.to_bytes(&mut out);
        assert_eq!(MadeBy::of(&out), Some(MadeBy::Camera));
        for made in [MadeBy::Pisp, MadeBy::Soft, MadeBy::Camera] {
            made.mark(&mut out);
            assert_eq!(MadeBy::of(&out), Some(made));
            assert_eq!(
                FrameMetadata::from_bytes(&out),
                Some(meta),
                "{}",
                made.name()
            );
        }
        let mut unknown = out;
        unknown[1] = 3;
        assert_eq!(FrameMetadata::from_bytes(&unknown), None);
        assert_eq!(MadeBy::of(&unknown), None);
        MadeBy::Pisp.mark(&mut []);
    }
}
