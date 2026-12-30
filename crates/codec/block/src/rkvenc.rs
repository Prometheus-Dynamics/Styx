//! H.264 on a Rockchip VEPU541-class encoder block (`rk-mpp:rkvenc`, the VEPU540 among them),
//! through `codec.block/1`: NV12 frames in, an IDR access unit out.
//!
//! Lemnos owns the block and its register layout (`lemnos-driver-rkvenc`'s `RegisterSet`, the
//! job builder), and Styx owns the bitstream: the SPS and PPS ([`styx_h264::ParameterSets`]),
//! the values of the slice's syntax elements, and the QP. Each frame is one job: the register
//! values, a reference for each buffer the block reads or writes, and the read-back of the
//! block's status registers, from which the bitstream's length is taken.
//!
//! # No copy
//!
//! The input and output leases are buffers of the block's job stream (the session's pool): the
//! job names them by buffer and offset, and the block reads the picture and writes the bitstream
//! in place. Styx writes only the parameter sets, at the start of the output, before the block's
//! slice. Nothing else is copied: the work is written once into its own buffer, and the read-back
//! is the block's status words.
//!
//! # Hardware facts
//!
//! Register layouts and facts are Lemnos's (`docs/design.md`). All six VEPU540 encodings, scratch
//! buffer formulas, and intra-frame L1/L2 defaults from Lemnos `origin/next @ b4c78b43`
//! (`lemnos_driver_rkvenc::vepu541_h264::vepu540`, Apache-2.0 provenance from `rockchip-linux/mpp`
//! `9b56348c`) are wired into [`vepu540_facts`] (`MISSING` is now empty).
//!
//! What the gate proves: the job's shape (every L1 and L2 register the encoder sets, every buffer
//! reference on the input, output and scratch leases, the read-back window), that nothing is
//! copied, that steady-state frames allocate nothing, and the parameter set bytes. Not the
//! encoded picture: the played kernel runs no encoder.
//!
//! Hardware status: untested on board (ZERO 3E run owed).

use lemnos_contract_codec_block::BufferRef;
use lemnos_contract_codec_block::work::Builder;
use lemnos_driver_rkvenc::layout::{AddressReg, Field};
use lemnos_driver_rkvenc::vepu541_h264::{READ_BACK, RegisterSet, SetError, ret, set};
use styx_codec_api::{
    Backend, Candidate, Codec, CodecDescriptor, CodecError, CodecKind, Encoder, Implementation,
};
use styx_format::{FourCc, MediaFormat};
use styx_frame::{FrameEntry, FrameLease, Layouts, PlaneLayout};
use styx_h264::{ParameterSets, SHAPE};

use crate::decoder::Session;
use crate::link::Link;
use lemnos_driver_rkvenc::vepu541_h264::vepu540;

/// The name the encoder registers under.
pub const NAME: &str = "h264-rkvenc";

/// The block name `codec.block/1` gives the encoder (`rk-mpp`'s `codec` module).
pub const BLOCK: &str = "rk-mpp:rkvenc";

/// The rk-mpp block's work item that carries register values: the first register, then the
/// values (`lemnos-driver-rk-mpp`'s `codec::TAG_WRITE`; the tests check it is the same).
pub const TAG_WRITE: u32 = 1;
/// The rk-mpp block's work item that names the registers read back: the first and how many
/// (`codec::TAG_READ`).
pub const TAG_READ: u32 = 2;

/// The VEPU540 facts Lemnos was asked for: all six were answered in Lemnos `b4c78b43`
/// (`lemnos_driver_rkvenc::vepu541_h264::vepu540`), so none remain missing.
pub const MISSING: [&str; 0] = [];

/// A buffer the block writes for its own use: the register that names it, and its size for a
/// `width` x `height` picture.
pub use lemnos_driver_rkvenc::vepu541_h264::vepu540::ScratchSpec as Scratch;

/// Callback that applies picture-size-dependent L1 and L2 hardware defaults to a [`RegisterSet`].
pub type DefaultsFn = fn(&mut RegisterSet, u32, u32) -> Result<(), SetError>;

/// The encoder's facts about the block, as Lemnos states them.
#[derive(Clone, Copy, Debug)]
pub struct EncoderFacts {
    /// `SRC_CFMT` for NV12.
    pub source_nv12: i64,
    /// `ENC_STND` for H.264.
    pub standard_h264: i64,
    /// The register that holds the bitstream buffer's first byte.
    pub bitstream_base: AddressReg,
    /// The register that holds the end of the room the block may write to.
    pub bitstream_top: AddressReg,
    /// The register that holds the read pointer.
    pub bitstream_read: AddressReg,
    /// The register that holds where the block starts writing.
    pub bitstream_start: AddressReg,
    /// Whether the block writes the slice header itself, from the syntax registers.
    pub writes_slice_header: bool,
    /// `PIC_WD8_M1` for a width, and `PIC_HD8_M1` for a height.
    pub pic_d8_m1: fn(u32) -> i64,
    /// `PIC_WFILL` for a width, and `PIC_HFILL` for a height.
    pub fill: fn(u32) -> i64,
    /// The buffers the block writes for itself, carved from one scratch buffer in this order.
    pub scratch: &'static [Scratch],
    /// Static L1 fields the job sets, with their values.
    pub start: &'static [(Field, i64)],
    /// Optional picture-size-dependent L1 and L2 hardware defaults (`me_fields`, wide slice split,
    /// L2 weights/thresholds/lambdas) applied per frame.
    pub apply_defaults: Option<DefaultsFn>,
}

/// The VEPU540's facts, from Lemnos `b4c78b43` (`lemnos_driver_rkvenc::vepu541_h264::vepu540`).
///
/// # Errors
///
/// Never fails now that Lemnos supplies all six VEPU540 encodings.
pub fn vepu540_facts() -> Result<EncoderFacts, CodecError> {
    Ok(EncoderFacts {
        source_nv12: vepu540::SRC_CFMT_NV12,
        standard_h264: vepu540::ENC_STND_H264,
        bitstream_base: vepu540::BITSTREAM_BASE,
        bitstream_top: vepu540::BITSTREAM_TOP,
        bitstream_read: vepu540::BITSTREAM_READ,
        bitstream_start: vepu540::BITSTREAM_START,
        writes_slice_header: vepu540::WRITES_SLICE_HEADER,
        pic_d8_m1: vepu540::pic_d8_m1,
        fill: vepu540::pic_fill,
        scratch: vepu540::INTRA_SCRATCH,
        start: &[],
        apply_defaults: Some(vepu540::apply_intra_defaults),
    })
}

/// The VEPU541's facts (same register map as VEPU540).
pub fn vepu541_facts() -> Result<EncoderFacts, CodecError> {
    vepu540_facts()
}

/// VEPU580 (RK3588/RK3588S) H.264 scratch write targets (`ADR_RFPW_H`, `ADR_RFPW_B`, `ADR_DSPW`),
/// using `lemnos_driver_rkvenc::vepu580_h264::pic` register coordinates.
pub const VEPU580_INTRA_SCRATCH: &[Scratch] = &[
    Scratch {
        register: lemnos_driver_rkvenc::vepu580_h264::pic::reg0163::RFPW_H_ADDR,
        bytes: vepu540::rfpw_header_bytes,
    },
    Scratch {
        register: lemnos_driver_rkvenc::vepu580_h264::pic::reg0164::RFPW_B_ADDR,
        bytes: vepu540::rfpw_body_bytes,
    },
    Scratch {
        register: lemnos_driver_rkvenc::vepu580_h264::pic::reg0169::DSPW_ADDR,
        bytes: vepu540::dspw_bytes,
    },
];

/// The VEPU580's (RK3588/RK3588S) facts, using `lemnos_driver_rkvenc::vepu580_h264` register
/// coordinates alongside [`vepu540_facts`] and [`vepu541_facts`].
///
/// Note: `RkvencH264` currently builds jobs with `vepu541_h264::RegisterSet`; these facts carry
/// the VEPU580 `Region::Class(1)` coordinates ready for a `vepu580_h264::RegisterSet` runner.
///
/// # Errors
///
/// Never fails.
pub fn vepu580_facts() -> Result<EncoderFacts, CodecError> {
    use lemnos_driver_rkvenc::vepu580_h264::pic;
    Ok(EncoderFacts {
        source_nv12: vepu540::SRC_CFMT_NV12,
        standard_h264: vepu540::ENC_STND_H264,
        bitstream_base: pic::reg0173::BSBB_ADDR,
        bitstream_top: pic::reg0172::BSBT_ADDR,
        bitstream_read: pic::reg0174::BSBR_ADDR,
        bitstream_start: pic::reg0175::ADR_BSBS,
        writes_slice_header: true,
        pic_d8_m1: vepu540::pic_d8_m1,
        fill: vepu540::pic_fill,
        scratch: VEPU580_INTRA_SCRATCH,
        start: &[],
        apply_defaults: None,
    })
}

/// Total scratch buffer size (in bytes) required by `facts.scratch` for a `width` x `height`
/// NV12 picture, including each target's register alignment.
#[must_use]
pub fn scratch_bytes(facts: &EncoderFacts, width: u32, height: u32) -> Option<u32> {
    let mut at = 0u32;
    for target in facts.scratch {
        at = align_up(at, target.register.align)?;
        at = at.checked_add((target.bytes)(width, height))?;
    }
    Some(at)
}

/// How many bytes of work one job takes at most: the header, 64 references, three items and the
/// two register windows.
const WORK_BYTES: usize = 4096;

/// The read-back's bytes: every register from `READ_BACK.first`, four bytes each.
const READ_BACK_BYTES: usize = 4 * READ_BACK.count as usize;

/// The alignment the bitstream buffer's base needs ([`EncoderFacts::bitstream_base`]'s own,
/// checked again at each frame).
fn align_up(value: u32, align: u32) -> Option<u32> {
    value.checked_next_multiple_of(align.max(1))
}

fn rejected(what: impl std::fmt::Display) -> CodecError {
    CodecError::Rejected(format!("{NAME}: {what}"))
}

fn set_error(what: &str, error: SetError) -> CodecError {
    rejected(format!("{what}: {error:?}"))
}

/// The H.264 encoder on one rkvenc block session.
pub struct RkvencH264 {
    descriptor: CodecDescriptor,
    link: Link,
    facts: EncoderFacts,
    qp: u8,
    /// The job stream buffer the block's own writes go to, and its length. The caller holds a
    /// lease on it for as long as the encoder runs.
    scratch: (u32, u32),
    sets: ParameterSets,
    regs: RegisterSet,
    work: Vec<u8>,
    item: Vec<u8>,
    read_back: Vec<u8>,
    idr_pic_id: u32,
}

impl std::fmt::Debug for RkvencH264 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RkvencH264")
            .field("qp", &self.qp)
            .field("scratch", &self.scratch)
            .finish_non_exhaustive()
    }
}

impl RkvencH264 {
    /// An encoder on the session `open` makes, with `facts` about the block, at a fixed `qp`.
    /// `scratch` is a job stream buffer (number and length) the caller holds a lease on: the
    /// block's own writes ([`EncoderFacts::scratch`]) are carved from it.
    ///
    /// Everything a frame needs is allocated here, once.
    ///
    /// # Errors
    ///
    /// [`CodecError::Rejected`] for a QP above 51, or facts that do not let the encoder write a
    /// stream (a block that does not write the slice header).
    pub fn new(
        open: impl FnMut() -> Result<Box<dyn Session>, CodecError> + Send + 'static,
        facts: EncoderFacts,
        scratch: (u32, u32),
        qp: u8,
    ) -> Result<Self, CodecError> {
        if qp > 51 {
            return Err(rejected(format!("QP {qp} is above 51")));
        }
        if !facts.writes_slice_header {
            return Err(rejected(
                "the block does not write the slice header, and this encoder writes none",
            ));
        }
        Ok(Self {
            descriptor: descriptor(),
            link: Link::new(Box::new(open)),
            facts,
            qp,
            scratch,
            sets: ParameterSets::new(),
            regs: RegisterSet::new(),
            work: vec![0; WORK_BYTES],
            item: Vec::with_capacity(4 * (1 + lemnos_driver_rkvenc::vepu541_h264::L2_WORDS)),
            read_back: vec![0; READ_BACK_BYTES],
            idr_pic_id: 0,
        })
    }

    /// Whether the block session is open.
    pub fn is_open(&self) -> bool {
        self.link.is_open()
    }

    /// The register values of the last job (for the tests and for a board run's record).
    pub fn registers(&self) -> &RegisterSet {
        &self.regs
    }

    fn set(&mut self, field: Field, value: i64, what: &str) -> Result<(), CodecError> {
        self.regs.set(field, value).map_err(|e| set_error(what, e))
    }

    fn address(
        &mut self,
        reg: AddressReg,
        buffer: u32,
        offset: u32,
        what: &str,
    ) -> Result<(), CodecError> {
        self.regs
            .set_stream_address(reg, buffer, offset)
            .map_err(|e| set_error(what, e))
    }

    /// The register values of one IDR picture of `width` x `height`, its source planes and its
    /// bitstream room.
    fn fill(
        &mut self,
        (width, height): (u32, u32),
        source: (u32, PlaneLayout, PlaneLayout),
        bitstream: (u32, u32, u32, u32),
    ) -> Result<(), CodecError> {
        let facts = self.facts;
        self.regs.clear();
        // The picture: its size in 8-pixel units less one, and its fill.
        self.set(set::reg013::ENC_STND, facts.standard_h264, "ENC_STND")?;
        self.set(
            set::reg012::PIC_WD8_M1,
            (facts.pic_d8_m1)(width),
            "PIC_WD8_M1",
        )?;
        self.set(
            set::reg012::PIC_HD8_M1,
            (facts.pic_d8_m1)(height),
            "PIC_HD8_M1",
        )?;
        self.set(set::reg012::PIC_WFILL, (facts.fill)(width), "PIC_WFILL")?;
        self.set(set::reg012::PIC_HFILL, (facts.fill)(height), "PIC_HFILL")?;
        self.set(set::reg013::PIC_QP, i64::from(self.qp), "PIC_QP")?;

        // The source: NV12, its two planes' strides and places in the input buffer.
        // VEPU540 takes chroma offset in both ADR_SRC1 and ADR_SRC2 for semi-planar NV12.
        let (input, luma, chroma) = source;
        self.set(set::reg017::SRC_CFMT, facts.source_nv12, "SRC_CFMT")?;
        self.set(set::reg069::SRC_STRD0, luma.stride as i64, "SRC_STRD0")?;
        self.set(set::reg069::SRC_STRD1, chroma.stride as i64, "SRC_STRD1")?;
        let offset = |p: PlaneLayout| u32::try_from(p.offset).map_err(|_| rejected("plane offset"));
        let chroma_off = offset(chroma)?;
        self.address(set::reg070::ADR_SRC0, input, offset(luma)?, "ADR_SRC0")?;
        self.address(set::reg071::ADR_SRC1, input, chroma_off, "ADR_SRC1")?;
        self.address(set::reg072::ADR_SRC2, input, chroma_off, "ADR_SRC2")?;

        // The slice's syntax elements, as Styx's parameter sets have them: an IDR, all I, CAVLC,
        // the frame number 0, the deblocking filter on.
        self.set(set::reg103::NAL_REF_IDC, 3, "NAL_REF_IDC")?;
        self.set(set::reg103::NAL_UNIT_TYPE, 5, "NAL_UNIT_TYPE")?;
        self.set(
            set::reg104::MAX_FNUM,
            i64::from(SHAPE.log2_max_frame_num - 4),
            "MAX_FNUM",
        )?;
        self.set(set::reg105::ETPY_MODE, i64::from(SHAPE.cabac), "ETPY_MODE")?;
        self.set(
            set::reg105::CSIP_FLAG,
            i64::from(SHAPE.constrained_intra_pred),
            "CSIP_FLAG",
        )?;
        self.set(
            set::reg105::NUM_REF0_IDX,
            i64::from(SHAPE.num_ref_idx_l0_default - 1),
            "NUM_REF0_IDX",
        )?;
        self.set(
            set::reg105::PIC_INIT_QP,
            i64::from(SHAPE.pic_init_qp),
            "PIC_INIT_QP",
        )?;
        self.set(
            set::reg105::DBF_CP_FLG,
            i64::from(SHAPE.deblocking_filter_control_present),
            "DBF_CP_FLG",
        )?;
        // slice_type 2: I.
        self.set(set::reg106::SLI_TYPE, 2, "SLI_TYPE")?;
        self.set(set::reg106::PPS_ID, i64::from(SHAPE.ids), "PPS_ID")?;
        self.set(set::reg106::FRM_NUM, 0, "FRM_NUM")?;
        self.set(
            set::reg107::IDR_PIC_ID,
            i64::from(self.idr_pic_id),
            "IDR_PIC_ID",
        )?;
        self.set(set::reg108::DIS_DBLK_IDC, 0, "DIS_DBLK_IDC")?;

        // The bitstream: the room in the output buffer, the start after the parameter sets.
        let (output, base, top, start) = bitstream;
        self.address(facts.bitstream_base, output, base, "the bitstream base")?;
        self.address(facts.bitstream_top, output, top, "the bitstream top")?;
        self.address(
            facts.bitstream_read,
            output,
            base,
            "the bitstream read pointer",
        )?;
        self.address(facts.bitstream_start, output, start, "the bitstream start")?;

        // The block's own writes, one after another in the scratch buffer at their alignments.
        let (scratch, room) = self.scratch;
        let mut at = 0u32;
        for target in facts.scratch {
            at = align_up(at, target.register.align).ok_or_else(|| rejected("scratch offset"))?;
            let bytes = (target.bytes)(width, height);
            let end = at
                .checked_add(bytes)
                .filter(|&end| end <= room)
                .ok_or_else(|| {
                    rejected(format!(
                        "the scratch buffer holds {room} bytes, the block's writes need more"
                    ))
                })?;
            self.address(target.register, scratch, at, "a scratch write")?;
            at = end;
        }

        for &(field, value) in facts.start {
            self.set(field, value, "a start field")?;
        }
        if let Some(apply) = facts.apply_defaults {
            apply(&mut self.regs, width, height)
                .map_err(|e| set_error("intra hardware defaults", e))?;
        }
        Ok(())
    }

    /// The job's work in `codec.block/1`'s form, into `self.work`: a reference per address
    /// register, then the write side, the second window when set, and the read-back. Returns its
    /// length.
    fn build_work(&mut self) -> Result<usize, CodecError> {
        let job = self.regs.codec_job().map_err(|e| set_error("the job", e))?;
        let full = || rejected("the job's work does not fit its buffer");
        let mut builder = Builder::new(&mut self.work).ok_or_else(full)?;
        for r in job.refs {
            builder
                .reference(BufferRef {
                    slot: u32::from(r.register),
                    buffer: r.buffer,
                    offset: r.offset,
                    length: 0,
                })
                .ok_or_else(full)?;
        }
        self.item.clear();
        self.item.extend_from_slice(&0u32.to_le_bytes());
        for w in job.write {
            self.item.extend_from_slice(&w.to_le_bytes());
        }
        builder.item(TAG_WRITE, &self.item).ok_or_else(full)?;
        if let Some(run) = job.l2 {
            self.item.clear();
            self.item
                .extend_from_slice(&u32::from(run.first).to_le_bytes());
            for w in run.registers {
                self.item.extend_from_slice(&w.to_le_bytes());
            }
            builder.item(TAG_WRITE, &self.item).ok_or_else(full)?;
        }
        let mut read = [0u8; 8];
        read[..4].copy_from_slice(&u32::from(job.read.first).to_le_bytes());
        read[4..].copy_from_slice(&u32::from(job.read.count).to_le_bytes());
        builder.item(TAG_READ, &read).ok_or_else(full)?;
        Ok(builder.finish())
    }

    /// The bitstream's length from the read-back: `BS_LGTH` of the status registers.
    fn bitstream_len(&self, count: u32) -> Result<u32, CodecError> {
        let field = ret::st_bsl::BS_LGTH;
        let word = usize::from(field.word)
            .checked_sub(usize::from(READ_BACK.first))
            .ok_or_else(|| rejected("BS_LGTH is before the read-back window"))?;
        let bytes = self
            .read_back
            .get(4 * word..4 * word + 4)
            .filter(|_| 4 * word + 4 <= count as usize)
            .ok_or_else(|| {
                CodecError::Failed(format!(
                    "{NAME}: the read-back ({count} bytes) has no BS_LGTH"
                ))
            })?;
        let value = u32::from_le_bytes(bytes.try_into().expect("four bytes"));
        let mask = if field.width >= 32 {
            u32::MAX
        } else {
            (1u32 << field.width) - 1
        };
        Ok((value >> field.lsb) & mask)
    }
}

impl<M> Codec<M> for RkvencH264 {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Encoder<M> for RkvencH264 {
    /// One IDR access unit: the SPS and PPS Styx writes at the start of the output's plane, then
    /// the block's slice. The output's plane is the bitstream's room; its offset in the buffer
    /// must take the base register's alignment.
    fn encode(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        let format = *input.format();
        if format.code != FourCc::NV12 {
            return Err(rejected(format!("encodes NV12, not {}", format.code)));
        }
        let (width, height) = (
            format.resolution.width.get(),
            format.resolution.height.get(),
        );
        let planes = &input.entry().layouts;
        let (Some(&luma), Some(&chroma)) = (planes.first(), planes.get(1)) else {
            return Err(rejected("an NV12 input has two planes"));
        };
        let input_buffer =
            u32::try_from(input.buffer_index()).map_err(|_| rejected("input buffer number"))?;
        let output_buffer =
            u32::try_from(output.buffer_index()).map_err(|_| rejected("output buffer number"))?;
        let room = *output
            .entry()
            .layouts
            .first()
            .ok_or_else(|| rejected("the output has no plane"))?;
        let base = u32::try_from(room.offset).map_err(|_| rejected("output offset"))?;
        let base_align = self.facts.bitstream_base.align.max(1);
        if !base.is_multiple_of(base_align) {
            return Err(rejected(format!(
                "the output plane starts at {base}, not on {base_align} bytes"
            )));
        }

        // The parameter sets, written once into the output's own bytes.
        let sets = self.sets.write(width as usize, height as usize)?;
        let header = sets.len();
        {
            let mut write = output
                .write()
                .ok_or_else(|| rejected("the output is shared or not writable"))?;
            let plane = write
                .plane(0)
                .ok_or_else(|| rejected("the output has no plane"))?;
            plane
                .data
                .get_mut(..header)
                .ok_or_else(|| rejected("the output is smaller than the parameter sets"))?
                .copy_from_slice(sets);
        }
        let room_len = u32::try_from(room.len).map_err(|_| rejected("output length"))?;
        let top_align = self.facts.bitstream_top.align.max(1);
        let top = base + room_len / top_align * top_align;
        let start = base + header as u32;
        if start >= top {
            return Err(rejected("the output has no room after the parameter sets"));
        }

        self.fill(
            (width, height),
            (input_buffer, luma, chroma),
            (output_buffer, base, top, start),
        )?;
        let len = self.build_work()?;
        let work = std::mem::take(&mut self.work);
        let mut read_back = std::mem::take(&mut self.read_back);
        let ran = self.link.run_reading(&work[..len], &mut read_back);
        self.work = work;
        self.read_back = read_back;
        let count = ran?;
        let slice = self.bitstream_len(count)?;
        let total = header + slice as usize;
        if total > room.len {
            return Err(CodecError::Failed(format!(
                "{NAME}: the block wrote {slice} bytes past {header} into {} of room",
                room.len
            )));
        }
        self.idr_pic_id ^= 1;
        let layouts = Layouts::new(&[PlaneLayout::new(room.offset, total, total)])
            .ok_or_else(|| CodecError::Failed("one plane does not fit a layout".into()))?;
        let entry = FrameEntry::new(
            input.id(),
            input.timestamp_ns(),
            MediaFormat::new(FourCc::H264, format.resolution, format.color, format.range),
            layouts,
        );
        output
            .set_entry(entry)
            .map_err(|error| rejected(error.to_string()))
    }
}

/// The encoder's descriptor: NV12 pictures in, H.264 out, on the native backend.
pub fn descriptor() -> CodecDescriptor {
    CodecDescriptor {
        kind: CodecKind::Encoder,
        input: FourCc::NV12,
        output: FourCc::H264,
        backend: Backend::Native,
        name: NAME,
    }
}

/// The encoder as a registry candidate, built with [`vepu540_facts`].
pub fn candidate<M: 'static>(
    open: impl Fn() -> Result<Box<dyn Session>, CodecError> + Send + Sync + Clone + 'static,
    scratch: (u32, u32),
    qp: u8,
) -> Candidate<M> {
    Candidate::new(descriptor(), move || {
        let facts = vepu540_facts()?;
        Ok(Implementation::Encoder(Box::new(RkvencH264::new(
            open.clone(),
            facts,
            scratch,
            qp,
        )?)))
    })
}
