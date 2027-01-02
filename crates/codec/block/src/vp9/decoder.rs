//! Stateless VP9 decoder (`V4L2_PIX_FMT_VP9_FRAME` / `VP9F`) over a `codec.block/1` session.

use styx_codec_api::{
    Backend, Candidate, Codec, CodecDescriptor, CodecError, CodecKind, Decoder, FourCc, FrameLease,
    Implementation,
};

use crate::decoder::Session;
use crate::link::Link;
use crate::vp9::compressed_hdr::parse_compressed_header;
use crate::vp9::controls::{CID_COMPRESSED_HDR, CID_FRAME, PIX_FMT_VP9_FRAME};
use crate::vp9::dpb::Dpb;
use crate::vp9::header::{parse_uncompressed_header, split_superframe};
use crate::work::{self, Job, Setup, Stamps};

/// Registered decoder name.
pub const NAME: &str = "vp9-v4l2-stateless";
/// VP9 FourCc (`VP90`).
pub const VP90: FourCc = FourCc::new(*b"VP90");

/// Driver-specific VP9 stateless control profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vp9DriverProfile {
    /// Emit `V4L2_CID_STATELESS_VP9_COMPRESSED_HDR` (required by Hantro G2; optional on `rkvdec`).
    pub emit_compressed_hdr: bool,
}

impl Default for Vp9DriverProfile {
    fn default() -> Self {
        Self::hantro()
    }
}

impl Vp9DriverProfile {
    /// Hantro G2 profile: emits both `CID_FRAME` and `CID_COMPRESSED_HDR`.
    pub const fn hantro() -> Self {
        Self {
            emit_compressed_hdr: true,
        }
    }

    /// Rockchip `rkvdec` profile: emits `CID_FRAME` only (hardware parses compressed headers).
    pub const fn rkvdec() -> Self {
        Self {
            emit_compressed_hdr: false,
        }
    }
}

/// Stateless VP9 decoder running over a Lemnos `codec.block/1` session.
pub struct Vp9Decoder {
    descriptor: CodecDescriptor,
    link: Link,
    dpb: Dpb,
    profile: Vp9DriverProfile,
    work: Box<[u8]>,
    stamps: Stamps,
    last_shown_stamp_ns: Option<u64>,
}

impl Vp9Decoder {
    /// Creates a new VP9 stateless decoder. No session is opened until the first decoded frame.
    pub fn new(
        open: impl FnMut() -> Result<Box<dyn Session>, CodecError> + Send + 'static,
    ) -> Self {
        Self {
            descriptor: descriptor(),
            link: Link::new(Box::new(open)),
            dpb: Dpb::new(),
            profile: Vp9DriverProfile::default(),
            work: vec![0; work::WORK_BYTES].into_boxed_slice(),
            stamps: Stamps::default(),
            last_shown_stamp_ns: None,
        }
    }

    /// Sets the active driver profile (`hantro` vs `rkvdec`).
    pub fn set_driver_profile(&mut self, profile: Vp9DriverProfile) {
        self.profile = profile;
    }

    /// Returns the active driver profile.
    pub fn driver_profile(&self) -> Vp9DriverProfile {
        self.profile
    }

    /// Returns whether a block session is currently open.
    pub fn is_open(&self) -> bool {
        self.link.is_open()
    }

    /// Returns the consecutive session failure count.
    pub fn failures(&self) -> u32 {
        self.link.failures()
    }

    /// Returns a read-only view of the 8-slot reference pool and 4 frame contexts.
    pub fn dpb(&self) -> &Dpb {
        &self.dpb
    }

    /// Returns the stamp of the most recently shown frame (including `show_existing_frame`).
    pub fn last_shown_stamp_ns(&self) -> Option<u64> {
        self.last_shown_stamp_ns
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
        let frames = split_superframe(data).map_err(rejected)?;

        let base_ptr = data.as_ptr() as usize;
        for frame in frames {
            let source_offset = frame.as_ptr() as usize - base_ptr;
            let mut next_dpb = self.dpb.clone();
            let mut hdr = parse_uncompressed_header(frame, &next_dpb).map_err(rejected)?;

            if hdr.show_existing_frame {
                let shown = next_dpb
                    .show_existing(hdr.frame_to_show_map_idx)
                    .ok_or_else(|| rejected("show_existing_frame refers to an empty slot"))?;
                self.dpb = next_dpb;
                self.last_shown_stamp_ns = Some(shown.stamp_ns);
                continue;
            }

            if hdr.key_frame || hdr.intra_only || hdr.error_resilient_mode {
                next_dpb.reset_lf_deltas();
            }
            next_dpb.apply_context_reset(hdr.reset_frame_context, hdr.frame_context_idx);

            let ch_bytes = if self.profile.emit_compressed_hdr && hdr.compressed_header_size > 0 {
                let ch_start = usize::from(hdr.uncompressed_header_size);
                let ch_end = ch_start
                    .checked_add(usize::from(hdr.compressed_header_size))
                    .ok_or_else(|| rejected("compressed header size overflow"))?;
                let ch_slice = frame
                    .get(ch_start..ch_end)
                    .ok_or_else(|| rejected("compressed header extends past frame"))?;
                let (updated_ctx, ref_mode) = parse_compressed_header(
                    ch_slice,
                    &hdr,
                    next_dpb.context(hdr.frame_context_idx),
                )
                .map_err(rejected)?;
                hdr.ctrl.reference_mode = ref_mode;
                if hdr.refresh_frame_context && !hdr.error_resilient_mode && !hdr.parallel_dec_mode
                {
                    next_dpb.store_context(hdr.frame_context_idx, updated_ctx);
                }
                Some(updated_ctx.to_bytes())
            } else {
                None
            };

            let frame_bytes = hdr.ctrl.to_bytes();
            let mut ctl_list: Vec<(u32, &[u8])> = Vec::with_capacity(2);
            ctl_list.push((CID_FRAME, &frame_bytes));
            if let Some(ref ch) = ch_bytes {
                ctl_list.push((CID_COMPRESSED_HDR, &ch[..]));
            }

            let stamp_ns = self
                .stamps
                .advance()
                .ok_or_else(|| rejected("this decoder has no stamps left"))?;
            let job = Job {
                setup: Setup {
                    coded: PIX_FMT_VP9_FRAME,
                    width,
                    height,
                    picture: format.code.to_u32(),
                    planes: 1,
                },
                stamp_ns,
                source,
                source_len: u32::try_from(frame.len()).map_err(|_| rejected("frame length"))?,
                picture,
                picture_plane1: None,
                controls: &ctl_list,
            };
            let len = work::build_with_options(
                &mut self.work,
                &job,
                u32::try_from(source_offset).map_err(|_| rejected("frame offset"))?,
                0,
            )
            .map_err(|_| rejected("the VP9 job's work does not fit the block"))?;

            let work = std::mem::take(&mut self.work);
            let result = self.link.run(&work[..len]);
            self.work = work;
            result?;

            next_dpb.lf_ref_deltas = hdr.lf_ref_deltas;
            next_dpb.lf_mode_deltas = hdr.lf_mode_deltas;
            next_dpb.refresh(hdr.refresh_frame_flags, hdr.to_ref_slot(stamp_ns));
            if hdr.show_frame {
                next_dpb.last_shown_stamp_ns = Some(stamp_ns);
                self.last_shown_stamp_ns = Some(stamp_ns);
            }
            self.dpb = next_dpb;
        }
        Ok(())
    }
}

impl std::fmt::Debug for Vp9Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vp9Decoder")
            .field("link", &self.link)
            .field("profile", &self.profile)
            .field("last_shown_stamp_ns", &self.last_shown_stamp_ns)
            .finish()
    }
}

fn rejected(what: impl std::fmt::Display) -> CodecError {
    CodecError::Rejected(what.to_string())
}

impl<M> Codec<M> for Vp9Decoder {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Decoder<M> for Vp9Decoder {
    fn decode(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        self.decode_inner(input, output)
    }
}

/// Returns the VP9 stateless decoder descriptor (`VP90` -> `NV12`).
pub fn descriptor() -> CodecDescriptor {
    CodecDescriptor {
        kind: CodecKind::Decoder,
        input: VP90,
        output: FourCc::NV12,
        backend: Backend::Native,
        name: NAME,
    }
}

/// Builds a `styx-codec-api` registry candidate for [`Vp9Decoder`].
pub fn candidate<M: 'static>(
    open: impl Fn() -> Result<Box<dyn Session>, CodecError> + Send + Sync + Clone + 'static,
) -> Candidate<M> {
    Candidate::new(descriptor(), move || {
        let open = open.clone();
        Ok(Implementation::Decoder(Box::new(Vp9Decoder::new(open))))
    })
}
