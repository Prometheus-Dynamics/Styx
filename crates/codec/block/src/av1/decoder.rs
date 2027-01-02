//! Stateless AV1 decoder (`V4L2_PIX_FMT_AV1_FRAME` / `AV1F`) over a `codec.block/1` session.

use styx_codec_api::{
    Backend, Candidate, Codec, CodecDescriptor, CodecError, CodecKind, Decoder, FourCc, FrameLease,
    Implementation,
};

use crate::av1::controls::{
    self, CID_FILM_GRAIN, CID_FRAME, CID_SEQUENCE, CID_TILE_GROUP_ENTRY, MAX_TILE_COUNT,
    PIX_FMT_AV1_FRAME, TileGroupEntry,
};
use crate::av1::dpb::Dpb;
use crate::av1::frame::{FrameHeader, parse_frame_header, parse_tile_group};
use crate::av1::obu::{
    OBU_FRAME, OBU_FRAME_HEADER, OBU_METADATA, OBU_PADDING, OBU_REDUNDANT_FRAME_HEADER,
    OBU_SEQUENCE_HEADER, OBU_TEMPORAL_DELIMITER, OBU_TILE_GROUP, split_obus,
};
use crate::av1::seq::{SequenceHeader, parse_sequence_header};
use crate::decoder::Session;
use crate::link::Link;
use crate::work::{self, Job, Setup, Stamps};

/// Registered decoder name.
pub const NAME: &str = "av1-v4l2-stateless";
/// AV1 FourCc (`AV01`).
pub const AV01: FourCc = FourCc::new(*b"AV01");

/// Stateless AV1 decoder running over a Lemnos `codec.block/1` session.
pub struct Av1Decoder {
    descriptor: CodecDescriptor,
    link: Link,
    seq: Option<SequenceHeader>,
    dpb: Dpb,
    prev_frame_id: u32,
    pending_header: Option<FrameHeader>,
    pending_tiles: Vec<TileGroupEntry>,
    work: Box<[u8]>,
    stamps: Stamps,
    last_shown_stamp_ns: Option<u64>,
}

impl Av1Decoder {
    /// Creates a new AV1 stateless decoder. No session is opened until the first decoded frame.
    pub fn new(
        open: impl FnMut() -> Result<Box<dyn Session>, CodecError> + Send + 'static,
    ) -> Self {
        Self {
            descriptor: descriptor(),
            link: Link::new(Box::new(open)),
            seq: None,
            dpb: Dpb::new(),
            prev_frame_id: 0,
            pending_header: None,
            pending_tiles: Vec::new(),
            work: vec![0; work::WORK_BYTES].into_boxed_slice(),
            stamps: Stamps::default(),
            last_shown_stamp_ns: None,
        }
    }

    /// Returns whether a block session is currently open.
    pub fn is_open(&self) -> bool {
        self.link.is_open()
    }

    /// Returns the consecutive session failure count.
    pub fn failures(&self) -> u32 {
        self.link.failures()
    }

    /// Returns the active parsed sequence header, if any.
    pub fn sequence_header(&self) -> Option<&SequenceHeader> {
        self.seq.as_ref()
    }

    /// Returns a read-only view of the 8-slot DPB.
    pub fn dpb(&self) -> &Dpb {
        &self.dpb
    }

    /// Returns the stamp of the most recently displayed frame (including `show_existing_frame`
    /// zero-decode re-display).
    pub fn last_shown_stamp_ns(&self) -> Option<u64> {
        self.last_shown_stamp_ns
    }

    /// Parses and installs an `OBU_SEQUENCE_HEADER` from either an OBU stream or raw payload.
    pub fn set_sequence_header(&mut self, data: &[u8]) -> Result<(), CodecError> {
        let payload = if let Ok(obus) = split_obus(data) {
            if let Some(seq_obu) = obus.into_iter().find(|o| o.obu_type == OBU_SEQUENCE_HEADER) {
                seq_obu.payload
            } else {
                data
            }
        } else {
            data
        };
        let seq = parse_sequence_header(payload).map_err(rejected)?;
        self.seq = Some(seq);
        self.dpb.reset();
        self.prev_frame_id = 0;
        self.pending_header = None;
        self.pending_tiles.clear();
        Ok(())
    }

    fn decode_inner<M>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        let format = output.format();
        if format.code != FourCc::NV12 {
            return Err(rejected(format!("picture format {}", format.code)));
        }
        let (width, height) = (
            format.resolution.width.get(),
            format.resolution.height.get(),
        );
        let source =
            u32::try_from(input.buffer_index()).map_err(|_| rejected("bitstream buffer number"))?;
        let picture =
            u32::try_from(output.buffer_index()).map_err(|_| rejected("picture buffer number"))?;

        let view = input
            .read()
            .ok_or_else(|| rejected("the input has no CPU view"))?;
        let data = view
            .plane(0)
            .ok_or_else(|| rejected("the input has no plane"))?
            .data;
        let obus = split_obus(data).map_err(rejected)?;

        let mut header: Option<FrameHeader> = self.pending_header.take();
        let mut tiles: Vec<TileGroupEntry> = std::mem::take(&mut self.pending_tiles);

        for obu in obus {
            match obu.obu_type {
                OBU_TEMPORAL_DELIMITER | OBU_METADATA | OBU_PADDING | OBU_REDUNDANT_FRAME_HEADER => {}
                OBU_SEQUENCE_HEADER => {
                    let seq = parse_sequence_header(obu.payload).map_err(rejected)?;
                    self.seq = Some(seq);
                }
                OBU_FRAME_HEADER => {
                    let seq = self
                        .seq
                        .as_ref()
                        .ok_or_else(|| rejected("no AV1 sequence header"))?;
                    let fh = parse_frame_header(obu.payload, seq, &self.dpb, self.prev_frame_id)
                        .map_err(rejected)?;
                    if fh.show_existing_frame {
                        let shown = self
                            .dpb
                            .show_existing(fh.frame_to_show_map_idx)
                            .ok_or_else(|| {
                                rejected("show_existing_frame refers to an empty DPB slot")
                            })?;
                        self.last_shown_stamp_ns = Some(shown.stamp_ns);
                        return Ok(());
                    }
                    header = Some(fh);
                    tiles.clear();
                }
                OBU_TILE_GROUP => {
                    let fh = header
                        .as_ref()
                        .ok_or_else(|| rejected("tile group before frame header"))?;
                    let tg = parse_tile_group(obu.payload, &fh.ctrl.tile_info, obu.payload_offset)
                        .map_err(rejected)?;
                    if tiles.len() + tg.entries.len() > MAX_TILE_COUNT {
                        return Err(rejected("total tile count exceeds MAX_TILE_COUNT (512)"));
                    }
                    tiles.extend(tg.entries);
                }
                OBU_FRAME => {
                    let seq = self
                        .seq
                        .as_ref()
                        .ok_or_else(|| rejected("no AV1 sequence header"))?;
                    let fh = parse_frame_header(obu.payload, seq, &self.dpb, self.prev_frame_id)
                        .map_err(rejected)?;
                    if fh.show_existing_frame {
                        let shown = self
                            .dpb
                            .show_existing(fh.frame_to_show_map_idx)
                            .ok_or_else(|| {
                                rejected("show_existing_frame refers to an empty DPB slot")
                            })?;
                        self.last_shown_stamp_ns = Some(shown.stamp_ns);
                        return Ok(());
                    }
                    let tail = obu
                        .payload
                        .get(fh.header_bytes..)
                        .ok_or_else(|| rejected("truncated OBU_FRAME tile data"))?;
                    let tg = parse_tile_group(
                        tail,
                        &fh.ctrl.tile_info,
                        obu.payload_offset + fh.header_bytes,
                    )
                    .map_err(rejected)?;
                    if tg.entries.len() > MAX_TILE_COUNT {
                        return Err(rejected("total tile count exceeds MAX_TILE_COUNT (512)"));
                    }
                    tiles = tg.entries;
                    header = Some(fh);
                }
                _ => {}
            }
        }

        let fh = match header {
            Some(h) => h,
            None => return Err(rejected("no AV1 frame header in access unit")),
        };
        if tiles.is_empty() {
            // Retain parsed header if tile group arrives in a subsequent lease.
            self.pending_header = Some(fh);
            self.pending_tiles = tiles;
            return Err(rejected("no AV1 tile group in access unit"));
        }

        let seq = self
            .seq
            .as_ref()
            .ok_or_else(|| rejected("no AV1 sequence header"))?;
        let seq_bytes = controls::sequence_control(seq).to_bytes();
        let frame_bytes = fh.ctrl.to_bytes();
        let tile_bytes = controls::tile_group_entries_bytes(&tiles);
        let fg_bytes = fh.film_grain.map(|fg| fg.to_bytes());

        let mut ctl_list: Vec<(u32, &[u8])> = Vec::with_capacity(4);
        ctl_list.push((CID_SEQUENCE, &seq_bytes));
        ctl_list.push((CID_FRAME, &frame_bytes[..]));
        ctl_list.push((CID_TILE_GROUP_ENTRY, &tile_bytes));
        if let Some(ref fg) = fg_bytes {
            ctl_list.push((CID_FILM_GRAIN, fg));
        }

        let stamp_ns = self
            .stamps
            .advance()
            .ok_or_else(|| rejected("this decoder has no stamps left"))?;
        let job = Job {
            setup: Setup {
                coded: PIX_FMT_AV1_FRAME,
                width,
                height,
                picture: format.code.to_u32(),
                planes: 1,
            },
            stamp_ns,
            source,
            source_len: u32::try_from(data.len()).map_err(|_| rejected("bitstream length"))?,
            picture,
            picture_plane1: None,
            controls: &ctl_list,
        };
        let len = work::build(&mut self.work, &job)
            .map_err(|_| rejected("the AV1 job's work does not fit the block"))?;

        let work = std::mem::take(&mut self.work);
        let result = self.link.run(&work[..len]);
        self.work = work;
        result?;

        let slot_entry = fh.to_dpb_slot(seq, stamp_ns);
        self.dpb.refresh(fh.refresh_frame_flags, slot_entry);
        self.prev_frame_id = fh.current_frame_id;
        if fh.show_frame {
            self.last_shown_stamp_ns = Some(stamp_ns);
        }
        Ok(())
    }
}

impl std::fmt::Debug for Av1Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Av1Decoder")
            .field("link", &self.link)
            .field("has_seq", &self.seq.is_some())
            .field("last_shown_stamp_ns", &self.last_shown_stamp_ns)
            .finish()
    }
}

fn rejected(what: impl std::fmt::Display) -> CodecError {
    CodecError::Rejected(what.to_string())
}

impl<M> Codec<M> for Av1Decoder {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Decoder<M> for Av1Decoder {
    fn decode(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        self.decode_inner(input, output)
    }
}

/// Returns the AV1 stateless decoder descriptor (`AV01` -> `NV12`).
pub fn descriptor() -> CodecDescriptor {
    CodecDescriptor {
        kind: CodecKind::Decoder,
        input: AV01,
        output: FourCc::NV12,
        backend: Backend::Native,
        name: NAME,
    }
}

/// Builds a `styx-codec-api` registry candidate for [`Av1Decoder`].
pub fn candidate<M: 'static>(
    open: impl Fn() -> Result<Box<dyn Session>, CodecError> + Send + Sync + Clone + 'static,
) -> Candidate<M> {
    Candidate::new(descriptor(), move || {
        let open = open.clone();
        Ok(Implementation::Decoder(Box::new(Av1Decoder::new(open))))
    })
}
