//! The bytes this crate puts on the ring and on the handshake socket. Little-endian, every field
//! at a fixed place. Styx defines these bytes; the ring carries them without reading them.

use core::num::NonZeroU32;

use styx_format::{ColorRange, ColorSpace, FourCc, MAX_PLANES, MediaFormat, Resolution};
use styx_frame::{FrameEntry, Layouts, MemoryKind, PlaneLayout};

use crate::geometry::Geometry;

/// Bytes of a frame's ring metadata before its planes.
const HEADER: usize = 24;
/// Bytes of one plane: offset, stride and length, each a `u64`.
const PLANE: usize = 24;
/// The most bytes of a frame's own metadata: its identity, format and planes.
pub(crate) const FRAME_META_MAX: usize = HEADER + MAX_PLANES * PLANE;
/// The most opaque bytes a producer may attach to a frame ([`crate::Producer::publish_with`]).
/// This crate does not read them: the producer's type writes them, the reader's type reads them.
pub const USER_MAX: usize = 512;
/// Bytes of the opaque part's length, after the planes.
const USER_LEN: usize = 2;
/// The most metadata bytes one frame's ring entry carries: the frame's own, then the opaque part.
pub(crate) const META_MAX: usize = FRAME_META_MAX + USER_LEN + USER_MAX;

/// Version of the handshake messages and of the ring entry's layout. A peer on any other version
/// is refused by name ([`crate::SocketError::Version`]). Version 4 added the opaque per-frame part
/// after the planes. Version 5 is the first built on Lemnos's layout-2 ring and marks page (word 10
/// of the ring is the end code). The layout check refuses most mixed pairs; a version 4 publisher's
/// marks page is one it does not, so the handshake refuses the version itself.
pub(crate) const VERSION: u32 = 5;
/// The offer: version, buffers, the reader's slot, the most buffers it may hold, history, the
/// metadata size, the payload, the slack and the number of descriptors the pool's buffers sit in.
/// Its descriptors are the ring's read end and the pool page, in that order. One [`Record`]
/// message per buffer follows it.
pub(crate) const OFFER_LEN: usize = 4 * 6 + 8 * 2 + 4;
/// One buffer's record: index, descriptor, kind, offset and length. Its descriptor is attached
/// only on the buffer that first names it.
pub(crate) const RECORD_LEN: usize = 28;
/// The reader's reply: version and its slot.
pub(crate) const ACK_LEN: usize = 8;
/// The most descriptors a pool's buffers may sit in: a buffer names its descriptor in one byte.
pub(crate) const MAX_DESCRIPTORS: usize = 256;

/// What an offer names: the reader's slot and limit, the geometry and the descriptor count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Offer {
    pub slot: u32,
    pub max_held: u32,
    pub geometry: Geometry,
    pub descriptors: u32,
}

/// Writes `offer` into `out`.
pub(crate) fn encode_offer(offer: &Offer) -> [u8; OFFER_LEN] {
    let geometry = &offer.geometry;
    let mut out = [0_u8; OFFER_LEN];
    out[0..4].copy_from_slice(&VERSION.to_le_bytes());
    out[4..8].copy_from_slice(&(geometry.buffers() as u32).to_le_bytes());
    out[8..12].copy_from_slice(&offer.slot.to_le_bytes());
    out[12..16].copy_from_slice(&offer.max_held.to_le_bytes());
    out[16..20].copy_from_slice(&geometry.history().to_le_bytes());
    out[20..24].copy_from_slice(&(geometry.meta_max() as u32).to_le_bytes());
    out[24..32].copy_from_slice(&(geometry.payload() as u64).to_le_bytes());
    out[32..40].copy_from_slice(&(geometry.slack() as u64).to_le_bytes());
    out[40..44].copy_from_slice(&offer.descriptors.to_le_bytes());
    out
}

/// The version a handshake message carries in its first word, when it is long enough to have one.
pub(crate) fn version_of(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?))
}

/// Reads an offer; `None` for one this build does not understand or whose geometry it refuses.
pub(crate) fn decode_offer(bytes: &[u8]) -> Option<Offer> {
    if bytes.len() != OFFER_LEN {
        return None;
    }
    let u32_at = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let u64_at = |at: usize| Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?));
    if u32_at(0)? != VERSION {
        return None;
    }
    let geometry = Geometry::checked(
        u32_at(16)?,
        usize::try_from(u32_at(20)?).ok()?,
        usize::try_from(u32_at(4)?).ok()?,
        usize::try_from(u64_at(24)?).ok()?,
        usize::try_from(u64_at(32)?).ok()?,
    )
    .ok()?;
    let descriptors = u32_at(40)?;
    if descriptors == 0 || descriptors as usize > MAX_DESCRIPTORS {
        return None;
    }
    Some(Offer {
        slot: u32_at(8)?,
        max_held: u32_at(12)?,
        geometry,
        descriptors,
    })
}

/// One buffer of the pool as a reader maps it: which descriptor holds it, what kind of memory
/// that is, and where in the descriptor it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Record {
    pub index: u32,
    pub descriptor: u32,
    pub kind: MemoryKind,
    pub offset: u64,
    pub len: u64,
}

fn kind_code(kind: MemoryKind) -> Option<u8> {
    match kind {
        MemoryKind::Memfd => Some(0),
        MemoryKind::Dmabuf => Some(1),
        MemoryKind::Host | MemoryKind::Gpu => None,
    }
}

fn kind_from_code(code: u8) -> Option<MemoryKind> {
    match code {
        0 => Some(MemoryKind::Memfd),
        1 => Some(MemoryKind::Dmabuf),
        _ => None,
    }
}

/// Writes `record` into `out`. A kind that cannot cross processes is an error for the caller
/// to report; this returns `None` for it.
pub(crate) fn encode_record(record: &Record) -> Option<[u8; RECORD_LEN]> {
    let mut out = [0_u8; RECORD_LEN];
    out[0..4].copy_from_slice(&record.index.to_le_bytes());
    out[4..8].copy_from_slice(&record.descriptor.to_le_bytes());
    out[8] = kind_code(record.kind)?;
    out[12..20].copy_from_slice(&record.offset.to_le_bytes());
    out[20..28].copy_from_slice(&record.len.to_le_bytes());
    Some(out)
}

/// Reads a record; `None` for bytes this build does not understand.
pub(crate) fn decode_record(bytes: &[u8]) -> Option<Record> {
    if bytes.len() != RECORD_LEN {
        return None;
    }
    let u32_at = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let u64_at = |at: usize| Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?));
    if bytes[9..12] != [0, 0, 0] {
        return None;
    }
    Some(Record {
        index: u32_at(0)?,
        descriptor: u32_at(4)?,
        kind: kind_from_code(bytes[8])?,
        offset: u64_at(12)?,
        len: u64_at(20)?,
    })
}

fn range_code(range: ColorRange) -> u8 {
    match range {
        ColorRange::Full => 0,
        ColorRange::Limited => 1,
        ColorRange::Unknown => 2,
    }
}

fn range_from_code(code: u8) -> Option<ColorRange> {
    Some(match code {
        0 => ColorRange::Full,
        1 => ColorRange::Limited,
        2 => ColorRange::Unknown,
        _ => return None,
    })
}

/// Writes `entry`'s identity, format and plane layouts into `out`; returns the length.
fn encode_meta_into(entry: &FrameEntry, tone: u8, out: &mut [u8]) -> usize {
    let planes = entry.layouts.len();
    out[0..8].copy_from_slice(&entry.id.to_le_bytes());
    out[8..12].copy_from_slice(&entry.format.code.bytes());
    out[12..16].copy_from_slice(&entry.format.resolution.width.get().to_le_bytes());
    out[16..20].copy_from_slice(&entry.format.resolution.height.get().to_le_bytes());
    out[20] = entry.format.color_byte();
    out[21] = range_code(entry.format.range);
    out[22] = planes as u8;
    out[23] = tone;
    for (index, plane) in entry.layouts.iter().enumerate() {
        let at = HEADER + index * PLANE;
        out[at..at + 8].copy_from_slice(&(plane.offset as u64).to_le_bytes());
        out[at + 8..at + 16].copy_from_slice(&(plane.stride as u64).to_le_bytes());
        out[at + 16..at + 24].copy_from_slice(&(plane.len as u64).to_le_bytes());
    }
    HEADER + planes * PLANE
}

/// Writes `entry`'s identity, format and plane layouts into `out`; returns the length.
#[cfg(test)]
pub(crate) fn encode_meta(entry: &FrameEntry, out: &mut [u8; FRAME_META_MAX]) -> usize {
    encode_meta_into(entry, 0, out)
}

/// Writes a frame's entry directly into `out`: frame metadata, then the opaque part as a length
/// (`u16`) and its bytes. Returns the length written, or `None` when `user` is longer than
/// [`USER_MAX`] or `out` is too small.
///
/// Byte 23 is the tone stamp: the low byte of the producer's tone sequence when the frame was
/// published ([`crate::Producer::set_tone`]), 0 before any curve.
pub(crate) fn encode_entry(
    entry: &FrameEntry,
    tone: u8,
    user: &[u8],
    out: &mut [u8],
) -> Option<usize> {
    if user.len() > USER_MAX {
        return None;
    }
    let meta_len = HEADER + entry.layouts.len() * PLANE;
    let total = meta_len + USER_LEN + user.len();
    if out.len() < total {
        return None;
    }
    let len = encode_meta_into(entry, tone, out);
    out[len..len + USER_LEN].copy_from_slice(&(user.len() as u16).to_le_bytes());
    out[len + USER_LEN..len + USER_LEN + user.len()].copy_from_slice(user);
    Some(total)
}

/// Decodes the fixed header and plane layouts, returning `(id, format, layouts, tone_stamp, end_of_meta)`.
fn decode_meta_parts(bytes: &[u8]) -> Option<(u64, MediaFormat, Layouts, u8, usize)> {
    if bytes.len() < HEADER {
        return None;
    }
    let read_u32 = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let read_u64 = |at: usize| Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?));
    let id: u64 = read_u64(0)?;
    let code = FourCc::new(bytes.get(8..12)?.try_into().ok()?);
    let width = NonZeroU32::new(read_u32(12)?)?;
    let height = NonZeroU32::new(read_u32(16)?)?;
    let range = range_from_code(bytes[21])?;
    let planes = usize::from(bytes[22]);
    let tone_stamp = bytes[23];
    let user_at = HEADER + planes * PLANE;
    if planes > MAX_PLANES || bytes.len() < user_at {
        return None;
    }
    let mut items = [PlaneLayout::default(); MAX_PLANES];
    for (index, item) in items.iter_mut().take(planes).enumerate() {
        let at = HEADER + index * PLANE;
        *item = PlaneLayout::new(
            usize::try_from(read_u64(at)?).ok()?,
            usize::try_from(read_u64(at + 8)?).ok()?,
            usize::try_from(read_u64(at + 16)?).ok()?,
        );
    }
    let layouts = Layouts::new(&items[..planes])?;
    let mut format = MediaFormat::new(
        code,
        Resolution { width, height },
        ColorSpace::Unknown,
        range,
    );
    format.set_color_byte(bytes[20]);
    Some((id, format, layouts, tone_stamp, user_at))
}

/// Reads a frame's entry in one pass: `(id, format, layouts, tone_stamp, user)`.
pub(crate) fn decode_entry(bytes: &[u8]) -> Option<(u64, MediaFormat, Layouts, u8, &[u8])> {
    let (id, format, layouts, tone_stamp, user_at) = decode_meta_parts(bytes)?;
    let user_len = usize::from(u16::from_le_bytes(
        bytes.get(user_at..user_at + USER_LEN)?.try_into().ok()?,
    ));
    if user_len > USER_MAX {
        return None;
    }
    let user = bytes.get(user_at + USER_LEN..user_at + USER_LEN + user_len)?;
    Some((id, format, layouts, tone_stamp, user))
}

/// What [`encode_meta`] wrote, read back. `None` for bytes this build does not understand.
#[cfg(test)]
pub(crate) fn decode_meta(bytes: &[u8]) -> Option<(u64, MediaFormat, Layouts)> {
    let (id, format, layouts, _, _) = decode_meta_parts(bytes)?;
    Some((id, format, layouts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_round_trips_format_and_planes() {
        let format = MediaFormat::new(
            FourCc::NV12,
            Resolution::new(640, 480).expect("resolution"),
            ColorSpace::Bt709,
            ColorRange::Limited,
        );
        let layouts =
            styx_frame::packed_layouts(FourCc::NV12, 640, 480, None, None).expect("layouts");
        let entry = FrameEntry::new(42, 1_234_567, format, layouts);
        let mut out = [0_u8; FRAME_META_MAX];
        let len = encode_meta(&entry, &mut out);
        let (id, decoded, planes) = decode_meta(&out[..len]).expect("decodes");
        assert_eq!(id, 42);
        assert_eq!(decoded, format);
        assert_eq!(planes, layouts);
        for transfer in [
            styx_format::Transfer::Linear,
            styx_format::Transfer::Bt709,
            styx_format::Transfer::Curve,
        ] {
            let format = format.with_transfer(transfer);
            let entry = FrameEntry::new(42, 1_234_567, format, layouts);
            let len = encode_meta(&entry, &mut out);
            let (_, decoded, _) = decode_meta(&out[..len]).expect("decodes");
            assert_eq!(decoded, format, "{transfer:?}");
        }
    }

    #[test]
    fn an_offer_round_trips_its_slot_limit_geometry_and_descriptors() {
        let geometry = crate::geometry::Geometry::new(4096, 300, 8).expect("geometry");
        let offer = Offer {
            slot: 3,
            max_held: 5,
            geometry,
            descriptors: 2,
        };
        assert_eq!(decode_offer(&encode_offer(&offer)), Some(offer));
        let mut bytes = encode_offer(&offer);
        bytes[0] = 2;
        assert!(decode_offer(&bytes).is_none(), "another version is refused");
        let mut none = encode_offer(&offer);
        none[40..44].copy_from_slice(&0_u32.to_le_bytes());
        assert!(
            decode_offer(&none).is_none(),
            "a pool with no descriptor is refused"
        );
    }

    #[test]
    fn a_buffer_record_round_trips_and_refuses_what_cannot_cross_processes() {
        let record = Record {
            index: 7,
            descriptor: 1,
            kind: MemoryKind::Dmabuf,
            offset: 4096,
            len: 8192,
        };
        let bytes = encode_record(&record).expect("a dma-buf crosses");
        assert_eq!(decode_record(&bytes), Some(record));
        assert!(
            encode_record(&Record {
                kind: MemoryKind::Host,
                ..record
            })
            .is_none()
        );
        let mut junk = bytes;
        junk[10] = 1;
        assert!(decode_record(&junk).is_none(), "reserved bytes are zero");
        let mut bad_kind = bytes;
        bad_kind[8] = 9;
        assert!(decode_record(&bad_kind).is_none());
    }

    #[test]
    fn metadata_with_an_unknown_range_or_too_many_planes_is_refused() {
        let mut bytes = [0_u8; META_MAX];
        bytes[12..16].copy_from_slice(&8_u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&8_u32.to_le_bytes());
        bytes[21] = 9;
        assert!(decode_meta(&bytes).is_none());
        bytes[21] = 2;
        bytes[22] = (MAX_PLANES + 1) as u8;
        assert!(decode_meta(&bytes).is_none());
        assert!(decode_meta(&bytes[..10]).is_none());
    }

    #[test]
    fn entry_round_trips_tone_and_user_bytes() {
        let format = MediaFormat::new(
            FourCc::NV12,
            Resolution::new(640, 480).expect("resolution"),
            ColorSpace::Bt709,
            ColorRange::Limited,
        );
        let layouts =
            styx_frame::packed_layouts(FourCc::NV12, 640, 480, None, None).expect("layouts");
        let entry = FrameEntry::new(7, 999, format, layouts);
        let user = b"sensor-ts=1234";
        let mut out = [0_u8; META_MAX];
        let len = encode_entry(&entry, 5, user, &mut out).expect("encodes entry");
        let (id, decoded, planes, tone, decoded_user) =
            decode_entry(&out[..len]).expect("decodes entry");
        assert_eq!(id, 7);
        assert_eq!(decoded, format);
        assert_eq!(planes, layouts);
        assert_eq!(tone, 5);
        assert_eq!(decoded_user, user);
        assert!(decode_entry(&out[..HEADER + 2 * PLANE]).is_none());
    }
}
