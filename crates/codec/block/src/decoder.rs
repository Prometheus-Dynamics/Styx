//! The HEVC decoder: an access unit in, a picture out, through a block session.
//!
//! Supports full Main-profile I/P/B inter decoding with multi-SPS/multi-PPS tables, scaling lists,
//! POC tracking (H.265 8.3.1), DPB/RPS/ref-pic-list construction (H.265 8.3.2 & 8.3.4), dependent
//! slice inheritance, tile/WPP entry point offsets, and driver-specific control matrices
//! (`rkvdec`/`hantro`, `rpi-hevc-dec`, `sunxi-cedrus`).
//!
//! Each job is stamped by the decoder ([`crate::work::Stamps`]), not by the input's timestamp: the
//! block takes only whole microseconds, and a reference names its picture by stamp.
//!
//! Recovery is the block link's ([`crate::link`]): a failed session is reopened after a backoff
//! that starts at 250 ms and doubles to 8 s, and the decoder never gives up and never turns
//! itself off. A job the block refuses ([`CodecError::Rejected`]) leaves the session open and
//! sets no backoff.

use lemnos_linux_sys::v4l2::hevc as sys;
use styx_codec_api::{
    Backend, Candidate, Codec, CodecDescriptor, CodecError, CodecKind, Decoder, FourCc, FrameLease,
    Implementation,
};

use crate::hevc;
use crate::hevc::controls::{
    self, CID_ENTRY_POINT_OFFSETS, DecodeMode, DriverProfile, START_CODE_LEN, StartCode,
    pps_control, scaling_matrix_control, slice_control, sps_control,
};
use crate::link::Link;
use crate::work::{self, BUF_FLAG_M2M_HOLD_CAPTURE_BUF, Job, Setup, Stamps};

/// The name the decoder registers under.
pub const NAME: &str = "hevc-v4l2-stateless";

/// Broadcom SAND128 tiled NV12 (`V4L2_PIX_FMT_NV12_COL128`), 1-plane, width aligned to 128 and
/// height aligned to 16. Used by downstream BCM2712 `rpi-hevc-dec`.
pub const NC12: FourCc = FourCc::new(*b"NC12");

/// Upstream Linux `V4L2_PIX_FMT_NV12MT_COL128` (`Nc12`), 2-plane SAND128 tiled NV12 (separate Y
/// and CbCr buffers), width aligned to 128 and height aligned to 16. Used by mainline
/// `rpi-hevc-dec`.
pub const NC12_MPLANE: FourCc = FourCc::new(*b"Nc12");

/// Maximum SPS slots (H.265 `sps_seq_parameter_set_id` is 0..=15).
pub const MAX_SPS: usize = 16;
/// Maximum PPS slots (H.265 `pps_pic_parameter_set_id` is 0..=63).
pub const MAX_PPS: usize = 64;

/// A block session: where a decode job runs. The live one is the Lemnos job stream; tests use a
/// simulated one.
pub trait Session: Send {
    /// Runs one job whose work is `work`, and returns the completion's read-back count.
    ///
    /// [`CodecError::Rejected`] means the block refused the work: nothing reached the block and
    /// the session stays open. [`CodecError::Failed`] or [`CodecError::Unavailable`] means the
    /// block failed: the decoder closes the session and reopens it after a backoff.
    fn run(&mut self, work: &[u8]) -> Result<u32, CodecError>;

    /// Runs one job as [`Self::run`] does, and copies its read-back (the bytes after the
    /// completion's record: registers an encoder reads its results from) into `read_back`.
    /// Returns the read-back count. The read-back is the block's few status words, never a
    /// frame's bytes. A session that gives no read-back refuses the job
    /// ([`CodecError::Rejected`]), so no block runs it.
    fn run_reading(&mut self, work: &[u8], read_back: &mut [u8]) -> Result<u32, CodecError> {
        let _ = (work, read_back);
        Err(CodecError::Rejected(
            "this block session gives no read-back".into(),
        ))
    }
}

/// The HEVC stateless decoder over one block session.
pub struct HevcDecoder {
    descriptor: CodecDescriptor,
    link: Link,
    spss: Box<[Option<hevc::Sps>; MAX_SPS]>,
    ppss: Box<[Option<hevc::Pps>; MAX_PPS]>,
    poc: hevc::PocState,
    dpb: hevc::Dpb,
    prev_independent: Option<hevc::SliceHeader>,
    profile: DriverProfile,
    /// Unescaped RBSP scratch for the headers. Grows once to the largest slice seen.
    scratch: Vec<u8>,
    /// The work of one job, allocated once.
    work: Box<[u8]>,
    /// The stamps of this decoder's jobs.
    stamps: Stamps,
}

impl HevcDecoder {
    /// A decoder over the sessions `open` opens. Nothing is opened until the first frame.
    pub fn new(
        open: impl FnMut() -> Result<Box<dyn Session>, CodecError> + Send + 'static,
    ) -> Self {
        Self {
            descriptor: descriptor(),
            link: Link::new(Box::new(open)),
            spss: Box::new(std::array::from_fn(|_| None)),
            ppss: Box::new(std::array::from_fn(|_| None)),
            poc: hevc::PocState::new(),
            dpb: hevc::Dpb::new(),
            prev_independent: None,
            profile: DriverProfile::default(),
            scratch: Vec::new(),
            work: vec![0; work::WORK_BYTES].into_boxed_slice(),
            stamps: Stamps::default(),
        }
    }

    /// Sets the driver control profile (`rkvdec`/`hantro`, `rpi-hevc-dec`, `sunxi-cedrus`).
    pub fn set_driver_profile(&mut self, profile: DriverProfile) {
        self.profile = profile;
    }

    /// Returns the active driver control profile.
    pub fn driver_profile(&self) -> DriverProfile {
        self.profile
    }

    /// Whether a session is open.
    pub fn is_open(&self) -> bool {
        self.link.is_open()
    }

    /// Failed sessions in a row. 0 after a job completes.
    pub fn failures(&self) -> u32 {
        self.link.failures()
    }

    /// Returns a read-only view of the HEVC DPB.
    pub fn dpb(&self) -> &hevc::Dpb {
        &self.dpb
    }

    /// Returns a read-only view of the HEVC POC state.
    pub fn poc_state(&self) -> &hevc::PocState {
        &self.poc
    }

    /// Returns the stored SPS with `id`, if present.
    pub fn sps(&self, id: u8) -> Option<&hevc::Sps> {
        self.spss.get(usize::from(id))?.as_ref()
    }

    /// Returns the stored PPS with `id`, if present.
    pub fn pps(&self, id: u8) -> Option<&hevc::Pps> {
        self.ppss.get(usize::from(id))?.as_ref()
    }

    /// Reads VPS/SPS/PPS NAL units from an Annex B byte stream and stores them in the
    /// multi-SPS (`0..=15`) and multi-PPS (`0..=63`) tables.
    pub fn set_parameter_sets(&mut self, annexb: &[u8]) -> Result<(), CodecError> {
        let mut found_sps = 0usize;
        let mut found_pps = 0usize;
        if self.scratch.len() < annexb.len() {
            self.scratch.resize(annexb.len(), 0);
        }
        for nal in hevc::nal_units(annexb) {
            let n = hevc::unescape(nal.raw, &mut self.scratch)
                .map_err(|e| CodecError::Rejected(format!("parameter set: {e:?}")))?;
            match nal.unit_type {
                33 => {
                    let sps = hevc::parse_sps(&self.scratch[..n])
                        .map_err(|e| CodecError::Rejected(format!("SPS: {e:?}")))?;
                    let id = usize::from(sps.id);
                    if id >= MAX_SPS {
                        return Err(CodecError::Rejected("SPS id out of range".into()));
                    }
                    self.spss[id] = Some(sps);
                    found_sps += 1;
                }
                34 => {
                    let pps = hevc::parse_pps(&self.scratch[..n])
                        .map_err(|e| CodecError::Rejected(format!("PPS: {e:?}")))?;
                    let id = usize::from(pps.id);
                    if id >= MAX_PPS {
                        return Err(CodecError::Rejected("PPS id out of range".into()));
                    }
                    self.ppss[id] = Some(pps);
                    found_pps += 1;
                }
                _ => {}
            }
        }
        let has_sps = self.spss.iter().any(Option::is_some);
        let has_pps = self.ppss.iter().any(Option::is_some);
        if (found_sps == 0 && found_pps == 0) || !has_sps || !has_pps {
            return Err(CodecError::Rejected("the stream has no SPS and PPS".into()));
        }
        Ok(())
    }

    /// Decodes one slice into a 2-plane capture picture (`NC12_MPLANE` / `Nc12`), with `output_y`
    /// carrying memory plane 0 (luma) and `output_uv` carrying memory plane 1 (chroma).
    pub fn decode_mplane<M>(
        &mut self,
        input: &FrameLease<M>,
        output_y: &mut FrameLease<M>,
        output_uv: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        let code_y = output_y.format().code;
        let code_uv = output_uv.format().code;
        if code_y != NC12_MPLANE || code_uv != NC12_MPLANE {
            return Err(rejected(format!(
                "decode_mplane requires {NC12_MPLANE} outputs, got {code_y} and {code_uv}"
            )));
        }
        let plane1 = u32::try_from(output_uv.buffer_index())
            .map_err(|_| rejected("chroma picture buffer number"))?;
        self.decode_planes(input, output_y, Some(plane1), false)
    }

    /// Decodes a single slice segment, optionally asserting `HOLD_CAPTURE_BUF` when
    /// `more_slices` is true and the active [`DriverProfile`] enables it.
    pub fn decode_slice<M>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
        more_slices: bool,
    ) -> Result<(), CodecError> {
        self.decode_planes(input, output, None, more_slices)
    }

    fn decode_planes<M>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
        picture_plane1: Option<u32>,
        explicit_more_slices: bool,
    ) -> Result<(), CodecError> {
        if self.spss.iter().all(Option::is_none) || self.ppss.iter().all(Option::is_none) {
            return Err(rejected("no parameter sets: call set_parameter_sets first"));
        }
        let format = output.format();
        if format.code != FourCc::NV12 && format.code != NC12 && format.code != NC12_MPLANE {
            return Err(rejected(format!("picture format {}", format.code)));
        }
        let planes = if format.code == NC12_MPLANE {
            if picture_plane1.is_none() {
                return Err(rejected(format!(
                    "{NC12_MPLANE} requires 2 capture plane buffers; use decode_mplane"
                )));
            }
            2
        } else {
            if picture_plane1.is_some() {
                return Err(rejected(format!(
                    "picture format {} takes 1 capture plane buffer",
                    format.code
                )));
            }
            1
        };
        let (width, height) = (
            format.resolution.width.get(),
            format.resolution.height.get(),
        );
        let picture =
            u32::try_from(output.buffer_index()).map_err(|_| rejected("picture buffer number"))?;
        if picture_plane1 == Some(picture) {
            return Err(rejected("capture planes must use distinct buffers"));
        }

        let au = input
            .read()
            .ok_or_else(|| rejected("the input has no CPU view"))?;
        let data = au
            .plane(0)
            .ok_or_else(|| rejected("the input has no plane"))?
            .data;
        let profile = self.profile;

        let (nal_unit_type, temporal_id_plus1, raw, source_offset, source_len, has_more_slices) =
            if profile.start_code == StartCode::None
                && data.get(..START_CODE_LEN) != Some(&[0, 0, 1])
            {
                let [first, second, ..] = *data else {
                    return Err(rejected("no NAL unit"));
                };
                let unit_type = (first >> 1) & 0x3f;
                let tid = second & 7;
                (unit_type, tid, data, 0usize, data.len(), explicit_more_slices)
            } else {
                if data.get(..START_CODE_LEN) != Some(&[0, 0, 1]) {
                    return Err(rejected("the slice does not start with a start code"));
                }
                let nal = hevc::nal_units(data)
                    .next()
                    .ok_or_else(|| rejected("no NAL unit"))?;
                if data.get(START_CODE_LEN..START_CODE_LEN + nal.raw.len()) != Some(nal.raw) {
                    return Err(rejected("the slice is not the input's first NAL unit"));
                }
                let mut end = START_CODE_LEN + nal.raw.len();
                let mut more_vcl = false;
                let base = data.as_ptr() as usize;
                for extra in hevc::nal_units(data).skip(1) {
                    if hevc::is_vcl(extra.unit_type) {
                        more_vcl = true;
                        if profile.decode_mode == DecodeMode::FrameBased {
                            let nal_end = (extra.raw.as_ptr() as usize - base) + extra.raw.len();
                            end = end.max(nal_end);
                        }
                    }
                }
                let source_offset = match profile.start_code {
                    StartCode::None => START_CODE_LEN,
                    StartCode::AnnexB => 0,
                };
                (
                    nal.unit_type,
                    nal.temporal_id_plus1,
                    nal.raw,
                    source_offset,
                    end - source_offset,
                    explicit_more_slices || more_vcl,
                )
            };

        let source =
            u32::try_from(input.buffer_index()).map_err(|_| rejected("bitstream buffer number"))?;

        if self.scratch.len() < raw.len() {
            self.scratch.resize(raw.len(), 0);
        }
        let n = hevc::unescape(raw, &mut self.scratch).map_err(rejected)?;
        let rbsp = &self.scratch[..n];
        let pps_id = hevc::peek_pps_id(rbsp, nal_unit_type).map_err(rejected)?;
        let pps = self
            .ppss
            .get(usize::from(pps_id))
            .and_then(Option::as_ref)
            .ok_or_else(|| rejected("the slice's PPS is not known"))?
            .clone();
        let sps = self
            .spss
            .get(usize::from(pps.sps_id))
            .and_then(Option::as_ref)
            .ok_or_else(|| rejected("the slice's SPS is not known"))?
            .clone();

        let header = hevc::parse_slice_header_with_prev(
            rbsp,
            nal_unit_type,
            &sps,
            &pps,
            self.prev_independent.as_ref(),
        )
        .map_err(rejected)?;

        let poc_res = self.poc.compute(
            nal_unit_type,
            header.poc_lsb,
            &sps,
            header.no_output_of_prior_pics,
        );
        let mut next_dpb = self.dpb.clone();
        let refs = next_dpb
            .prepare_slice(
                &header,
                nal_unit_type,
                poc_res.poc,
                poc_res.no_rasl_output,
                &sps,
            )
            .map_err(rejected)?;

        let sps_ctl = sps_control(&sps).map_err(rejected)?;
        let pps_ctl = pps_control(&pps).map_err(rejected)?;
        let scaling_ctl = scaling_matrix_control(&sps, &pps);
        let slice_ctl = if profile.send_slice_params {
            Some(
                slice_control(
                    &header,
                    raw,
                    nal_unit_type,
                    temporal_id_plus1,
                    source_len,
                    profile.start_code,
                    poc_res.poc,
                    refs.ref_idx_l0,
                    refs.ref_idx_l1,
                )
                .map_err(rejected)?,
            )
        } else {
            None
        };
        let ep_bytes = if profile.send_entry_point_offsets && header.num_entry_point_offsets > 0 {
            Some(controls::entry_point_offsets_bytes(&header))
        } else {
            None
        };

        let decode_mode_bytes = profile.decode_mode.cid_value().to_le_bytes();
        let start_code_bytes = profile.start_code.cid_value().to_le_bytes();
        let decode_bytes = refs.decode;

        let mut ctl_list: Vec<(u32, &[u8])> = Vec::with_capacity(8);
        ctl_list.push((sys::CID_SPS, sps_ctl.as_bytes()));
        ctl_list.push((sys::CID_PPS, pps_ctl.as_bytes()));
        if let Some(ref sc) = scaling_ctl {
            ctl_list.push((sys::CID_SCALING_MATRIX, sc.as_bytes()));
        }
        if let Some(ref sl) = slice_ctl {
            ctl_list.push((sys::CID_SLICE_PARAMS, sl.as_bytes()));
        }
        if let Some(ref ep) = ep_bytes {
            ctl_list.push((CID_ENTRY_POINT_OFFSETS, ep.as_slice()));
        }
        ctl_list.push((sys::CID_DECODE_PARAMS, decode_bytes.as_bytes()));
        ctl_list.push((sys::CID_DECODE_MODE, &decode_mode_bytes));
        ctl_list.push((sys::CID_START_CODE, &start_code_bytes));

        let stamp_ns = self
            .stamps
            .advance()
            .ok_or_else(|| rejected("this decoder has no stamps left"))?;
        let job_flags = if profile.decode_mode == DecodeMode::SliceBased
            && profile.hold_capture_buf
            && has_more_slices
        {
            BUF_FLAG_M2M_HOLD_CAPTURE_BUF
        } else {
            0
        };
        let job = Job {
            setup: Setup {
                coded: sys::PIX_FMT_HEVC_SLICE,
                width,
                height,
                picture: format.code.to_u32(),
                planes,
            },
            stamp_ns,
            source,
            source_len: u32::try_from(source_len).map_err(|_| rejected("slice length"))?,
            picture,
            picture_plane1,
            controls: &ctl_list,
        };
        let len = work::build_with_options(
            &mut self.work,
            &job,
            u32::try_from(source_offset).map_err(|_| rejected("slice offset"))?,
            job_flags,
        )
        .map_err(|_| rejected("the job's work does not fit the block"))?;

        // The work leaves `self` for the call, so the session can be borrowed with it.
        let work = std::mem::take(&mut self.work);
        let result = self.link.run(&work[..len]);
        self.work = work;
        result?;

        if !header.dependent {
            self.prev_independent = Some(header.clone());
        }
        // Only insert into the DPB and advance POC once the picture's final slice completes.
        if job_flags & BUF_FLAG_M2M_HOLD_CAPTURE_BUF == 0 {
            let tid = temporal_id_plus1.saturating_sub(1);
            next_dpb
                .insert(
                    poc_res.poc,
                    poc_res.lsb as u16,
                    stamp_ns,
                    header.pic_output,
                    sps.max_dec_pic_buffering_minus1,
                )
                .map_err(rejected)?;
            self.dpb = next_dpb;
            self.poc.commit(nal_unit_type, tid, poc_res);
        }
        Ok(())
    }
}

impl std::fmt::Debug for HevcDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HevcDecoder")
            .field("link", &self.link)
            .field("profile", &self.profile)
            .finish()
    }
}

/// The reason a frame is refused.
fn rejected(what: impl std::fmt::Display) -> CodecError {
    CodecError::Rejected(what.to_string())
}

impl<M> Codec<M> for HevcDecoder {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Decoder<M> for HevcDecoder {
    fn decode(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        self.decode_planes(input, output, None, false)
    }
}

/// The decoder's descriptor: HEVC bitstream in, NV12 pictures out, on the native backend.
pub fn descriptor() -> CodecDescriptor {
    CodecDescriptor {
        kind: CodecKind::Decoder,
        input: FourCc::HEVC,
        output: FourCc::NV12,
        backend: Backend::Native,
        name: NAME,
    }
}

/// A registry candidate for the decoder. `open` opens a session on the block; the candidate
/// builds a fresh decoder over it each time the registry asks.
pub fn candidate<M: 'static>(
    open: impl Fn() -> Result<Box<dyn Session>, CodecError> + Send + Sync + Clone + 'static,
) -> Candidate<M> {
    Candidate::new(descriptor(), move || {
        let open = open.clone();
        Ok(Implementation::Decoder(Box::new(HevcDecoder::new(open))))
    })
}
