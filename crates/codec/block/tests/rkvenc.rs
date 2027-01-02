//! The rkvenc H.264 encoder's job path, on the rk-mpp block of Lemnos run over its played kernel:
//! what Lemnos's own encoder tests run jobs on. Nothing here reaches a device.
//!
//! The job stream is sealed memfds (the stand-ins for its dma-bufs that rk-mpp's tests use), the
//! same descriptors under Styx's pool and under Lemnos's mock stream, so a lease's buffer number is
//! the stream's. Each frame is one job, through `codec.block/1`'s job server and rk-mpp's
//! `MppBlock`, which checks the work the way it does on a board.
//!
//! Uses the real VEPU540 hardware facts ([`vepu540_facts`], from Lemnos `b4c78b43`). The played
//! kernel runs no encoder, so the bitstream's length is put in the read-back by [`StandIn`], which
//! stands in for the hardware and is marked as such. What this proves: the job's shape (every L1
//! and L2 register the encoder sets and every buffer it names on the leases), that nothing is
//! copied, that a frame allocates nothing on Styx's side, and the parameter set bytes. Not the
//! encoded picture.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io;
use std::os::fd::BorrowedFd;
use std::sync::{Arc, Mutex};

use lemnos_contract_codec_block::{
    COMPLETION_BYTES, Completion, DATA_OFFSET, JOB_BYTES, Job, JobStatus,
};
use lemnos_core::{Decode, Encode, Reader, Writer};
use lemnos_driver_codec_jobs::{POLL_NS, Server};
use lemnos_driver_rk_mpp::played::Kernel;
use lemnos_driver_rk_mpp::{Block, Device, Message, MppBlock};
use lemnos_driver_rkvenc::layout::{Field, Region};
use lemnos_driver_rkvenc::vepu541_h264::{READ_BACK, l2, ret, set};
use lemnos_hal::mock::MockStream;
use lemnos_linux_sys::dma_buf::{self, sealed_memfd};
use styx_block::Session;
use styx_block::bitstream::{annexb_units, unescape};
use styx_block::h264::ps::{parse_pps, parse_sps};
use styx_block::rkvenc::{
    self, EncoderFacts, HwRcConfig, MISSING, RkvencH264, TAG_READ, TAG_WRITE,
    VEPU580_READ_BACK_BYTES, Vepu540, parse_vepu580_status, ping_pong_scratch_bytes,
    scratch_bytes, vepu540_facts, vepu580_facts,
};
use styx_h264::RateTarget;
use styx_codec_api::{CodecError, CodecKind, Encoder, FourCc, Registry, Request};
use styx_format::{MediaFormat, Resolution};
use styx_frame::{
    BufferMemory, BufferSize, FdMemory, FrameEntry, FramePool, Layouts, PlaneLayout, copy_counters,
    packed_layouts,
};

// ---------------------------------------------------------------------------------------------
// Counting Styx's allocations, per thread, while a test turns it on.

struct Counting;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn count() {
    let _ = COUNTING.try_with(|on| {
        if on.get() {
            let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        }
    });
}

// SAFETY: forwards every call to the system allocator unchanged; only adds a counter.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller upholds GlobalAlloc::alloc's contract; System is the allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller passes back a pointer and layout System handed out.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        // SAFETY: as dealloc; System reallocates the block the caller owns.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static COUNTER: Counting = Counting;

/// Runs `f` with counting off: the stand-in block's own allocations are Lemnos's job server and
/// mock stream, not Styx's.
fn uncounted<T>(f: impl FnOnce() -> T) -> T {
    let was = COUNTING.with(|on| on.replace(false));
    let out = f();
    COUNTING.with(|on| on.set(was));
    out
}

// ---------------------------------------------------------------------------------------------
// The played kernel, and the stand-in for the hardware.

/// The bitstream length the stand-in reports for each job: what a block would put in `BS_LGTH`.
/// A stand-in's number, not a measurement.
const STAND_IN_SLICE_BYTES: u32 = 1000;

/// The played kernel, with the hardware's one result stood in: the session's read-back is the
/// kernel's, with `BS_LGTH` set to [`STAND_IN_SLICE_BYTES`]. **A stand-in for the hardware.**
struct StandIn(Arc<Mutex<Kernel>>);

impl lemnos_driver_rk_mpp::Session for StandIn {
    fn send(&mut self, messages: &mut [Message<'_>]) -> io::Result<()> {
        self.0.lock().unwrap().call(messages)
    }

    fn read_back(&mut self, slot: usize, into: &mut [u8]) {
        let n = into.len();
        into.copy_from_slice(&self.0.lock().unwrap().areas[slot][..n]);
        let at = 4 * usize::from(ret::st_bsl::BS_LGTH.word - READ_BACK.first);
        if let Some(word) = into.get_mut(at..at + 4) {
            word.copy_from_slice(&STAND_IN_SLICE_BYTES.to_le_bytes());
        }
    }
}

struct PlayedDevice(Arc<Mutex<Kernel>>);

impl Device for PlayedDevice {
    type Session = StandIn;

    fn open(&mut self) -> io::Result<StandIn> {
        let mut kernel = self.0.lock().unwrap();
        kernel.opens += 1;
        kernel.client = None;
        Ok(StandIn(Arc::clone(&self.0)))
    }

    fn confined(&mut self, block: Block) -> io::Result<bool> {
        let mut kernel = self.0.lock().unwrap();
        kernel.bound = Some(block);
        Ok(kernel.confined)
    }

    fn buffer_size(&mut self, fd: BorrowedFd<'_>) -> io::Result<u64> {
        dma_buf::size(fd)
    }
}

// ---------------------------------------------------------------------------------------------
// The job stream: Styx's pool and Lemnos's mock stream over the same memfds.

const BUFFERS: usize = 8;
const BYTES: usize = 32 * 1024;
/// The stream buffers the test session keeps for the work and the result; no lease takes them.
const WORK: u32 = 6;
const RESULT: u32 = 7;
/// The buffer the block's own writes go to, held by a lease for the encoder's life.
const SCRATCH: usize = 3;

/// A `styx_block::Session` that runs each job on rk-mpp's block through the job server.
struct PlayedSession {
    server: Server,
    block: MppBlock<PlayedDevice>,
    stream: MockStream,
    consumer: MockStream,
    now: u64,
    identity: u64,
    /// Every job's status and read-back count.
    log: Arc<Mutex<Vec<(JobStatus, u32)>>>,
}

impl Session for PlayedSession {
    fn run(&mut self, work: &[u8]) -> Result<u32, CodecError> {
        self.run_reading(work, &mut [])
    }

    fn run_reading(&mut self, work: &[u8], read_back: &mut [u8]) -> Result<u32, CodecError> {
        uncounted(|| {
            self.consumer.fill(WORK, work);
            self.identity += 1;
            let job = Job {
                identity: self.identity,
                work: WORK,
                work_bytes: work.len() as u32,
                result: RESULT,
            };
            let mut encoded = [0u8; JOB_BYTES];
            job.encode(&mut Writer::new(&mut encoded)).unwrap();
            self.consumer.post_job(&encoded);
            self.now += POLL_NS;
            self.server
                .serve(&mut self.stream, &mut self.block, self.now)
                .unwrap();
            let frame = self.consumer.take_frame().expect("a completion");
            assert_eq!((frame.identity, frame.buffer), (self.identity, RESULT));
            let contents = self.consumer.contents(RESULT);
            let record =
                Completion::decode(&mut Reader::new(&contents[..COMPLETION_BYTES])).unwrap();
            self.consumer.return_buffer(RESULT).unwrap();
            self.log.lock().unwrap().push((record.status, record.count));
            match record.status {
                JobStatus::Done => {
                    let count = record.count as usize;
                    read_back
                        .get_mut(..count)
                        .ok_or_else(|| CodecError::Failed("read-back too long".into()))?
                        .copy_from_slice(&contents[DATA_OFFSET..DATA_OFFSET + count]);
                    Ok(record.count)
                }
                JobStatus::Refused => Err(CodecError::Rejected("the block refused".into())),
                other => Err(CodecError::Failed(format!("the job ended {other:?}"))),
            }
        })
    }
}

struct Rig {
    pool: FramePool<usize>,
    kernel: Arc<Mutex<Kernel>>,
    log: Arc<Mutex<Vec<(JobStatus, u32)>>>,
    session: Option<PlayedSession>,
}

fn all_blocks() -> u32 {
    Block::ALL
        .into_iter()
        .fold(0, |bits, b| bits | 1 << b.facts().client)
}

impl Rig {
    fn new() -> Self {
        let fds: Vec<_> = (0..BUFFERS)
            .map(|_| sealed_memfd(c"styx-rkvenc-test", BYTES as u64).unwrap())
            .collect();
        let memories = fds.iter().map(|fd| {
            Box::new(FdMemory::memfd(fd.try_clone().unwrap(), BYTES, true).unwrap())
                as Box<dyn BufferMemory>
        });
        let pool = FramePool::new(BufferSize::new(BYTES, 0), memories).unwrap();
        let stream = MockStream::with_handles(fds);
        let kernel = Arc::new(Mutex::new(Kernel::new(all_blocks())));
        let log = Arc::new(Mutex::new(Vec::new()));
        let session = PlayedSession {
            server: Server::new(),
            block: MppBlock::new(PlayedDevice(Arc::clone(&kernel)), Block::Rkvenc),
            consumer: stream.clone(),
            stream,
            now: 0,
            identity: 0,
            log: Arc::clone(&log),
        };
        Self {
            pool,
            kernel,
            log,
            session: Some(session),
        }
    }

    fn encoder(&mut self, facts: EncoderFacts) -> Result<RkvencH264, CodecError> {
        let mut once = self.session.take();
        RkvencH264::new(
            move || {
                once.take()
                    .map(|s| Box::new(s) as Box<dyn Session>)
                    .ok_or_else(|| {
                        CodecError::Unavailable("the test's one session is in use".into())
                    })
            },
            facts,
            (SCRATCH as u32, BYTES as u32),
            30,
        )
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers.

const fn picture(width: u32, height: u32) -> u32 {
    width * height * 3 / 2
}

const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;

fn nv12() -> MediaFormat {
    MediaFormat::with_defaults(FourCc::NV12, Resolution::new(WIDTH, HEIGHT).unwrap())
}

fn field(encoder: &RkvencH264, field: Field) -> u32 {
    field
        .read(Region::Set, encoder.registers().words(), 0)
        .expect("a write-side field")
}

fn l2_field(encoder: &RkvencH264, field: Field) -> u32 {
    let job = encoder.registers().codec_job().expect("job");
    let run = job.l2.expect("L2 window populated");
    field
        .read(Region::L2, run.registers, 0)
        .expect("an L2 field")
}

// ---------------------------------------------------------------------------------------------

#[test]
fn vepu540_facts_build_and_select_in_registry() {
    assert!(MISSING.is_empty());
    let facts = vepu540_facts().expect("Lemnos VEPU540 facts are wired");
    assert_eq!(facts.source_nv12, 6);
    assert_eq!(facts.standard_h264, 0);
    assert!(facts.writes_slice_header);
    assert_eq!((facts.fill)(1080), 8);
    assert_eq!((facts.fill)(1920), 0);
    assert_eq!((facts.pic_d8_m1)(1080), 135);
    assert_eq!((facts.pic_d8_m1)(1920), 239);

    // Scratch buffer sizing for 64x32 and 1920x1080 (RFPW_H + RFPW_B + DSPW, aligned).
    assert_eq!(scratch_bytes(&facts, WIDTH, HEIGHT), Some(24_576));
    assert_eq!(
        scratch_bytes(&facts, 1920, 1080),
        Some(40_960 + 3_179_520 + 131_072)
    );

    // The registry candidate builds with VEPU540 facts and is selected for NV12 -> H.264.
    let candidate = rkvenc::candidate::<usize>(
        || Err(CodecError::Unavailable("no block in this test".into())),
        (0, 0),
        30,
    );
    let mut registry = Registry::<usize>::new();
    registry.register(candidate);
    let picked = registry
        .select(Request::new(CodecKind::Encoder, FourCc::NV12, FourCc::H264))
        .expect("VEPU540 candidate selects cleanly");
    assert_eq!(picked.implementation().descriptor().name, rkvenc::NAME);

    // A block that does not write the slice header is still refused.
    let mut rig = Rig::new();
    let no_hdr = EncoderFacts {
        writes_slice_header: false,
        ..facts
    };
    assert!(matches!(rig.encoder(no_hdr), Err(CodecError::Rejected(_))));
}

#[test]
fn the_work_items_are_rk_mpps() {
    assert_eq!(TAG_WRITE, lemnos_driver_rk_mpp::codec::TAG_WRITE);
    assert_eq!(TAG_READ, lemnos_driver_rk_mpp::codec::TAG_READ);
    assert_eq!(
        rkvenc::BLOCK,
        lemnos_driver_rk_mpp::codec::block_name(Block::Rkvenc)
    );
}

#[test]
fn frames_run_as_jobs_on_the_leases_with_no_copy_and_no_allocation() {
    let mut rig = Rig::new();
    let facts = vepu540_facts().expect("VEPU540 facts");
    let mut encoder = rig.encoder(facts).expect("an encoder on VEPU540 facts");

    // The block's own writes go to a buffer the caller holds for the encoder's life.
    let scratch_layout = Layouts::new(&[PlaneLayout::new(0, BYTES, BYTES)]).unwrap();
    let _scratch = rig
        .pool
        .acquire_at(SCRATCH, FrameEntry::new(0, 0, nv12(), scratch_layout))
        .expect("the scratch buffer");

    let bitstream =
        MediaFormat::with_defaults(FourCc::H264, Resolution::new(WIDTH, HEIGHT).unwrap());
    let room = 8192usize;
    let mut idr = Vec::new();
    for frame in 0..4u64 {
        let measuring = frame >= 2;
        let mut input = rig
            .pool
            .acquire_at(
                0,
                FrameEntry::new(
                    frame,
                    1_000 * frame,
                    nv12(),
                    packed_layouts(FourCc::NV12, WIDTH, HEIGHT, None, None).unwrap(),
                ),
            )
            .expect("the picture");
        input.write().unwrap().bytes()[..(picture(WIDTH, HEIGHT) as usize)].fill(0x80);
        let mut output = rig
            .pool
            .acquire_at(
                1,
                FrameEntry::new(
                    frame,
                    1_000 * frame,
                    bitstream,
                    Layouts::new(&[PlaneLayout::new(0, room, room)]).unwrap(),
                ),
            )
            .expect("the bitstream room");

        if measuring {
            ALLOCATIONS.with(|n| n.set(0));
            COUNTING.with(|on| on.set(true));
        }
        let ran = encoder.encode(&input, &mut output);
        COUNTING.with(|on| on.set(false));
        ran.expect("the job runs");
        if measuring {
            assert_eq!(
                ALLOCATIONS.with(Cell::get),
                0,
                "frame {frame} allocated on Styx's side"
            );
        }

        // The output: H.264, the parameter sets, then the block's slice of the stand-in's length.
        let out = output.entry();
        assert_eq!(out.format.code, FourCc::H264);
        assert_eq!((out.id, out.timestamp_ns), (frame, 1_000 * frame));
        let read = output.read().unwrap();
        let bytes = read.plane(0).unwrap().data;
        let header = bytes.len() - STAND_IN_SLICE_BYTES as usize;
        check_parameter_sets(&bytes[..header]);

        // The job: every buffer it names is a lease's, at the offset the lease's layout gives.
        let refs = encoder.registers().stream_refs();
        let named = |reg: u16| {
            refs.iter()
                .find(|r| r.register == reg)
                .map(|r| (r.buffer, r.offset))
        };
        let uv = packed_layouts(FourCc::NV12, WIDTH, HEIGHT, None, None).unwrap()[1].offset as u32;
        assert_eq!(named(set::reg070::ADR_SRC0.word), Some((0, 0)));
        assert_eq!(named(set::reg071::ADR_SRC1.word), Some((0, uv)));
        assert_eq!(named(set::reg072::ADR_SRC2.word), Some((0, uv)));
        assert_eq!(named(set::reg084::BSBB_ADDR.word), Some((1, 0)));
        assert_eq!(named(set::reg085::BSBR_ADDR.word), Some((1, 0)));
        assert_eq!(named(set::reg083::BSBT_ADDR.word), Some((1, room as u32)));
        assert_eq!(named(set::reg086::ADR_BSBS.word), Some((1, header as u32)));
        // VEPU540 scratch layout for 64x32: RFPW_H=8192 @ 0, RFPW_B=7680 @ 8192, DSPW=8192 @ 16384.
        assert_eq!(
            named(set::reg074::RFPW_H_ADDR.word),
            Some((SCRATCH as u32, 0))
        );
        assert_eq!(
            named(set::reg075::RFPW_B_ADDR.word),
            Some((SCRATCH as u32, 8192))
        );
        assert_eq!(
            named(set::reg080::DSPW_ADDR.word),
            Some((SCRATCH as u32, 16_384))
        );
        // CMVW and MEIW stay omitted (0) for intra-only H.264.
        assert_eq!(named(set::reg078::CMVW_ADDR.word), None);
        assert_eq!(named(set::reg082::MEIW_ADDR.word), None);
        assert_eq!(refs.len(), 10);

        // The registers Styx sets: picture, syntax, and VEPU540 L1/L2 intra defaults.
        assert_eq!(field(&encoder, set::reg013::ENC_STND), 0);
        assert_eq!(field(&encoder, set::reg017::SRC_CFMT), 6);
        assert_eq!(field(&encoder, set::reg012::PIC_WD8_M1), WIDTH / 8 - 1);
        assert_eq!(field(&encoder, set::reg012::PIC_HD8_M1), HEIGHT / 8 - 1);
        assert_eq!(field(&encoder, set::reg012::PIC_WFILL), 0);
        assert_eq!(field(&encoder, set::reg012::PIC_HFILL), 0);
        assert_eq!(field(&encoder, set::reg013::PIC_QP), 30);
        assert_eq!(field(&encoder, set::reg013::BS_SCP), 1);
        assert_eq!(field(&encoder, set::reg013::CUR_FRM_REF), 1);
        assert_eq!(field(&encoder, set::reg001::RKVENC_CMD), 1);
        assert_eq!(field(&encoder, set::reg015::BSW_BUS_EDIN), 7);
        assert_eq!(field(&encoder, set::reg016::VEPU540_DSPR_OTSD), 1);
        assert_eq!(field(&encoder, set::reg023::SLI_CRS_EN), 1);
        assert_eq!(field(&encoder, set::reg069::SRC_STRD0), WIDTH);
        assert_eq!(field(&encoder, set::reg069::SRC_STRD1), WIDTH);
        assert_eq!(field(&encoder, set::reg103::NAL_UNIT_TYPE), 5);
        assert_eq!(field(&encoder, set::reg106::SLI_TYPE), 2);
        assert_eq!(field(&encoder, set::reg105::PIC_INIT_QP), 26);
        // L2 window populated with VEPU540 lambda/bias/ATR tables.
        assert_eq!(l2_field(&encoder, l2::qnt_bias_comb::QNT_BIAS_I), 683);
        assert_eq!(l2_field(&encoder, l2::wgt_qp_grpa::WGT_QP_GRPA[0]), 0x0e);
        assert_eq!(l2_field(&encoder, l2::atr1_thd1_h264::ATR1_THD2), 49);
        idr.push(field(&encoder, set::reg107::IDR_PIC_ID));
    }
    // Two IDRs in a row differ in idr_pic_id.
    assert_eq!(idr, [0, 1, 0, 1]);

    // Every job ran, and the read-back was the block's window.
    let log = rig.log.lock().unwrap();
    assert_eq!(log.len(), 4);
    for &(status, count) in log.iter() {
        assert_eq!(status, JobStatus::Done);
        assert_eq!(count, 4 * u32::from(READ_BACK.count));
    }
    assert!(rig.kernel.lock().unwrap().calls > 0);

    for counter in copy_counters() {
        assert_eq!(counter.copies(), 0, "{} copied", counter.site());
    }
}

#[test]
fn vepu540_non_macroblock_and_wide_frames_set_fill_and_slice_split() {
    let facts = vepu540_facts().expect("VEPU540 facts");
    let apply = facts.apply_defaults.expect("apply_defaults");

    // 1920x1080: height is not a multiple of 16 -> pic_d8_m1(1080) == 135, pic_fill(1080) == 8,
    // no wide slice split.
    let mut regs = lemnos_driver_rkvenc::vepu541_h264::RegisterSet::new();
    apply(&mut regs, 1920, 1080).expect("1080p defaults");
    assert_eq!(
        set::reg023::SLI_CRS_EN
            .read(Region::Set, regs.words(), 0)
            .unwrap(),
        1
    );
    assert_eq!(
        set::reg087::SLI_SPLT
            .read(Region::Set, regs.words(), 0)
            .unwrap(),
        0
    );
    assert_eq!(
        set::reg091::CME_LINEBUF_W
            .read(Region::Set, regs.words(), 0)
            .unwrap(),
        30
    );

    // 2560x1440 (> 1920 wide): forced per-row slice split enabled and SLI_CRS_EN cleared.
    regs.clear();
    apply(&mut regs, 2560, 1440).expect("wide defaults");
    assert_eq!(
        set::reg087::SLI_SPLT
            .read(Region::Set, regs.words(), 0)
            .unwrap(),
        1
    );
    assert_eq!(
        set::reg087::SLI_SPLT_CNUM_M1
            .read(Region::Set, regs.words(), 0)
            .unwrap(),
        159
    );
    assert_eq!(
        set::reg023::SLI_CRS_EN
            .read(Region::Set, regs.words(), 0)
            .unwrap(),
        0
    );
}

#[test]
fn inputs_the_block_cannot_take_are_refused_before_a_job() {
    let mut rig = Rig::new();
    let mut encoder = rig
        .encoder(vepu540_facts().expect("VEPU540 facts"))
        .expect("an encoder on VEPU540 facts");
    let bitstream =
        MediaFormat::with_defaults(FourCc::H264, Resolution::new(WIDTH, HEIGHT).unwrap());
    let yuyv = MediaFormat::with_defaults(FourCc::YUYV, Resolution::new(WIDTH, HEIGHT).unwrap());

    let input = rig
        .pool
        .acquire_at(
            0,
            FrameEntry::new(
                0,
                0,
                yuyv,
                packed_layouts(FourCc::YUYV, WIDTH, HEIGHT, None, None).unwrap(),
            ),
        )
        .unwrap();
    let mut output = rig
        .pool
        .acquire_at(
            1,
            FrameEntry::new(
                0,
                0,
                bitstream,
                Layouts::new(&[PlaneLayout::new(0, 4096, 4096)]).unwrap(),
            ),
        )
        .unwrap();
    assert!(matches!(
        encoder.encode(&input, &mut output),
        Err(CodecError::Rejected(_))
    ));
    drop((input, output));

    // An output plane off the base register's alignment.
    let input = rig
        .pool
        .acquire_at(
            0,
            FrameEntry::new(
                0,
                0,
                nv12(),
                packed_layouts(FourCc::NV12, WIDTH, HEIGHT, None, None).unwrap(),
            ),
        )
        .unwrap();
    let mut output = rig
        .pool
        .acquire_at(
            1,
            FrameEntry::new(
                0,
                0,
                bitstream,
                Layouts::new(&[PlaneLayout::new(64, 4096, 4096)]).unwrap(),
            ),
        )
        .unwrap();
    assert!(matches!(
        encoder.encode(&input, &mut output),
        Err(CodecError::Rejected(_))
    ));
    assert!(
        rig.log.lock().unwrap().is_empty(),
        "no job reached the block"
    );
}

/// The SPS and PPS Styx wrote: two NAL units, parsed back with this crate's own H.264 parser, in
/// the shape `styx_h264::SHAPE` states.
fn check_parameter_sets(bytes: &[u8]) {
    let shape = styx_h264::SHAPE;
    let mut rbsp = [0u8; 64];
    let units: Vec<&[u8]> = annexb_units(bytes).collect();
    assert_eq!(units.len(), 2, "an SPS and a PPS");
    assert_eq!(units[0][0] & 0x1f, 7);
    assert_eq!(units[1][0] & 0x1f, 8);
    let n = unescape(units[0], &mut rbsp).unwrap();
    let sps = parse_sps(&rbsp[..n]).expect("an SPS");
    assert_eq!(sps.profile_idc, shape.profile_idc);
    assert_eq!(u32::from(sps.poc_type), shape.pic_order_cnt_type);
    assert_eq!(u32::from(sps.log2_max_frame_num), shape.log2_max_frame_num);
    assert_eq!(sps.frame_size(), (WIDTH, HEIGHT));
    let n = unescape(units[1], &mut rbsp).unwrap();
    let pps = parse_pps(&rbsp[..n], |_| Some(1)).expect("a PPS");
    assert_eq!(pps.cabac, shape.cabac);
    assert_eq!(pps.pic_init_qp, i32::from(shape.pic_init_qp));
    assert_eq!(
        pps.deblocking_filter_control_present,
        shape.deblocking_filter_control_present
    );
    assert_eq!(pps.constrained_intra_pred, shape.constrained_intra_pred);
}

#[test]
fn rkjpege_matches_lemnos_rk_mpp_constants() {
    assert_eq!(
        styx_block::rkjpege::BLOCK,
        lemnos_driver_rk_mpp::codec::block_name(Block::JpegEncoder)
    );
    assert_eq!(styx_block::rkjpege::TAG_WRITE, lemnos_driver_rk_mpp::codec::TAG_WRITE);
    assert_eq!(styx_block::rkjpege::TAG_READ, lemnos_driver_rk_mpp::codec::TAG_READ);
    assert_eq!(
        usize::from(styx_block::rkjpege::REG_COUNT),
        Block::JpegEncoder.facts().words()
    );
}

#[test]
fn vepu540_pframes_ping_pong_and_rate_control() {
    struct VariableStandIn {
        next_bytes: Arc<Mutex<u32>>,
    }
    impl Session for VariableStandIn {
        fn run(&mut self, _work: &[u8]) -> Result<u32, CodecError> {
            Err(CodecError::Rejected("expected run_reading".into()))
        }
        fn run_reading(&mut self, _work: &[u8], read_back: &mut [u8]) -> Result<u32, CodecError> {
            read_back.fill(0);
            let bs = *self.next_bytes.lock().unwrap();
            let at = 4 * usize::from(ret::st_bsl::BS_LGTH.word - READ_BACK.first);
            read_back[at..at + 4].copy_from_slice(&bs.to_le_bytes());
            Ok(4 * u32::from(READ_BACK.count))
        }
    }

    let pp_bytes = ping_pong_scratch_bytes(WIDTH, HEIGHT).expect("ping-pong size");
    let pool: FramePool<usize> =
        FramePool::host(4, BufferSize::new((pp_bytes as usize).max(16 * 1024), 0)).unwrap();
    let next_bytes = Arc::new(Mutex::new(1500u32));
    let nb_clone = Arc::clone(&next_bytes);
    let facts = vepu540_facts().expect("facts");
    let target = RateTarget {
        bits_per_second: 300_000, // 10_000 bits/frame @ 30 fps = 1250 bytes/frame
        fps: 30.0,
    };
    let hw_rc = HwRcConfig::for_target(target, WIDTH, HEIGHT, 16, 44);
    let mut enc = Vepu540::new(
        move || Ok(Box::new(VariableStandIn { next_bytes: Arc::clone(&nb_clone) })),
        facts,
        (SCRATCH as u32, pp_bytes),
        28,
    )
    .expect("Vepu540")
    .with_gop(3)
    .with_rate_control(target)
    .with_hw_rc(hw_rc);

    let in_lease = pool
        .acquire_at(
            0,
            FrameEntry::new(
                0,
                0,
                nv12(),
                packed_layouts(FourCc::NV12, WIDTH, HEIGHT, None, None).unwrap(),
            ),
        )
        .unwrap();
    let bs_fmt = MediaFormat::with_defaults(FourCc::H264, Resolution::new(WIDTH, HEIGHT).unwrap());

    let mut wr_rfp = Vec::new();
    let mut rd_rfp = Vec::new();
    let mut qps = Vec::new();

    // Feed oversized frames so Phase 1 RateControl raises QP.
    *next_bytes.lock().unwrap() = 5000;
    for i in 0..4u64 {
        let mut out_lease = pool
            .acquire_at(
                1,
                FrameEntry::new(i, i * 1000, bs_fmt, Layouts::new(&[PlaneLayout::new(0, 8192, 8192)]).unwrap()),
            )
            .unwrap();
        enc.encode(&in_lease, &mut out_lease).expect("encode");
        qps.push(enc.last_qp());
        let is_idr = i % 3 == 0;
        assert_eq!(enc.last_frame_is_idr(), is_idr);
        assert_eq!(
            set::reg013::ENC_STND.read(Region::Set, enc.registers().words(), 0).unwrap(),
            0
        );

        let refs = enc.registers().stream_refs();
        let named = |reg: u16| refs.iter().find(|r| r.register == reg).map(|r| r.offset);
        wr_rfp.push(named(set::reg074::RFPW_H_ADDR.word).expect("RFPW_H"));
        rd_rfp.push(named(set::reg076::RFPR_H_ADDR.word));

        if is_idr {
            assert_eq!(
                set::reg103::NAL_UNIT_TYPE.read(Region::Set, enc.registers().words(), 0).unwrap(),
                5
            );
            assert_eq!(
                set::reg106::SLI_TYPE.read(Region::Set, enc.registers().words(), 0).unwrap(),
                2
            );
            assert_eq!(
                set::reg090::COLMV_STOR.read(Region::Set, enc.registers().words(), 0).unwrap(),
                1
            );
            assert_eq!(
                set::reg090::COLMV_LOAD.read(Region::Set, enc.registers().words(), 0).unwrap(),
                0
            );
            assert!(named(set::reg076::RFPR_H_ADDR.word).is_none());
        } else {
            assert_eq!(
                set::reg103::NAL_UNIT_TYPE.read(Region::Set, enc.registers().words(), 0).unwrap(),
                1
            );
            assert_eq!(
                set::reg106::SLI_TYPE.read(Region::Set, enc.registers().words(), 0).unwrap(),
                0
            );
            assert_eq!(
                set::reg089::DLT_FRM_NUM.read(Region::Set, enc.registers().words(), 0).unwrap(),
                1
            );
            assert_eq!(
                set::reg106::FRM_NUM.read(Region::Set, enc.registers().words(), 0).unwrap(),
                i as u32
            );
            assert_eq!(
                set::reg107::POC_LSB.read(Region::Set, enc.registers().words(), 0).unwrap(),
                (i as u32) * 2
            );
            assert_eq!(
                set::reg090::COLMV_STOR.read(Region::Set, enc.registers().words(), 0).unwrap(),
                1
            );
            assert_eq!(
                set::reg090::COLMV_LOAD.read(Region::Set, enc.registers().words(), 0).unwrap(),
                1
            );
            assert!(named(set::reg079::CMVR_ADDR.word).is_some());
            assert!(named(set::reg081::DSPR_ADDR.word).is_some());
        }

        // Phase 2 HW CTU RC registers populated.
        assert_eq!(
            set::reg050::RC_EN.read(Region::Set, enc.registers().words(), 0).unwrap(),
            1
        );
        assert_eq!(
            set::reg050::AQ_EN.read(Region::Set, enc.registers().words(), 0).unwrap(),
            1
        );
        assert_eq!(
            set::reg051::RC_MIN_QP.read(Region::Set, enc.registers().words(), 0).unwrap(),
            16
        );
        assert_eq!(
            set::reg051::RC_MAX_QP.read(Region::Set, enc.registers().words(), 0).unwrap(),
            44
        );
        assert_eq!(
            set::reg052::CTU_EBIT.read(Region::Set, enc.registers().words(), 0).unwrap(),
            hw_rc.ctu_ebit
        );
    }

    // Ping-pong alternation: frame 0 writes slot 0, frame 1 writes slot 1 and reads slot 0,
    // frame 2 writes slot 0 and reads slot 1, frame 3 (IDR) writes slot 1.
    assert_eq!(wr_rfp[0], wr_rfp[2]);
    assert_eq!(wr_rfp[1], wr_rfp[3]);
    assert_ne!(wr_rfp[0], wr_rfp[1]);
    assert_eq!(rd_rfp[0], None);
    assert_eq!(rd_rfp[1], Some(wr_rfp[0]));
    assert_eq!(rd_rfp[2], Some(wr_rfp[1]));
    assert_eq!(rd_rfp[3], None);
    // Oversized frames must push QP upward on the subsequent frame.
    assert!(qps[2] > qps[1] || qps[3] > qps[0], "expected RC QP increase, got {qps:?}");
}

#[test]
fn vepu580_classes_0_to_5_ping_pong_and_class_7_40bit_readback() {
    use lemnos_contract_codec_block::work::Work;
    use lemnos_driver_rkvenc::vepu580_h264::{self, VEPU580_CLASSES, pic};

    // 40-bit bs_lgth readback test (> 32 bits).
    let mut rb = vec![0u8; VEPU580_READ_BACK_BYTES];
    rb[0..4].copy_from_slice(&0x1234_5678u32.to_le_bytes()); // reg4096
    rb[4..8].copy_from_slice(&((0xab_u32) | (0xbeef_u32 << 16)).to_le_bytes()); // reg4097
    rb[8 * 4..8 * 4 + 4].copy_from_slice(&0b101u32.to_le_bytes()); // reg4104: st_enc=1, st_sclr=1
    rb[11 * 4..11 * 4 + 4].copy_from_slice(&((0x55u32 << 3) | 1).to_le_bytes()); // reg4107: ovfl=1, addr=0x55
    let status = parse_vepu580_status(&rb).expect("parse 40-bit status");
    assert_eq!(status.bs_lgth, 0xab_1234_5678u64);
    assert_eq!(status.st_enc, 1);
    assert!(status.st_sclr);
    assert!(status.bsbw_ovfl);
    assert_eq!(status.bsbw_addr, 0x55);

    #[derive(Default)]
    struct CapturedJob {
        write_runs: Vec<(u32, Vec<u32>)>,
        read: Option<(u32, u32)>,
        refs: Vec<(u32, u32, u32)>,
    }
    struct MockVepu580 {
        log: Arc<Mutex<Vec<CapturedJob>>>,
        bs_bytes: u32,
    }
    impl Session for MockVepu580 {
        fn run(&mut self, _work: &[u8]) -> Result<u32, CodecError> {
            Err(CodecError::Rejected("expected run_reading".into()))
        }
        fn run_reading(&mut self, work: &[u8], read_back: &mut [u8]) -> Result<u32, CodecError> {
            let parsed = Work::parse(work).expect("parse work");
            let mut cap = CapturedJob::default();
            for r in parsed.refs() {
                cap.refs.push((r.slot, r.buffer, r.offset));
            }
            for (tag, bytes) in parsed.items() {
                if tag == TAG_WRITE {
                    let first = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                    let words: Vec<u32> = bytes[4..]
                        .chunks_exact(4)
                        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
                        .collect();
                    cap.write_runs.push((first, words));
                } else if tag == TAG_READ {
                    cap.read = Some((
                        u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
                        u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
                    ));
                }
            }
            self.log.lock().unwrap().push(cap);
            read_back.fill(0);
            read_back[0..4].copy_from_slice(&self.bs_bytes.to_le_bytes());
            Ok(VEPU580_READ_BACK_BYTES as u32)
        }
    }

    let facts = vepu580_facts().expect("vepu580 facts");
    let pp_bytes = ping_pong_scratch_bytes(WIDTH, HEIGHT).expect("pp bytes");
    let pool: FramePool<usize> =
        FramePool::host(4, BufferSize::new((pp_bytes as usize).max(16 * 1024), 0)).unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let log_clone = Arc::clone(&log);
    let target = RateTarget {
        bits_per_second: 600_000,
        fps: 30.0,
    };
    let hw_rc = HwRcConfig::for_target(target, WIDTH, HEIGHT, 18, 42);

    let mut enc = RkvencH264::new(
        move || {
            Ok(Box::new(MockVepu580 {
                log: Arc::clone(&log_clone),
                bs_bytes: 1200,
            }))
        },
        facts,
        (SCRATCH as u32, pp_bytes),
        28,
    )
    .expect("RkvencH264::Vepu580")
    .with_gop(2)
    .with_rate_control(target)
    .with_hw_rc(hw_rc);
    assert!(matches!(enc, RkvencH264::Vepu580(_)));

    let in_lease = pool
        .acquire_at(
            0,
            FrameEntry::new(
                0,
                0,
                nv12(),
                packed_layouts(FourCc::NV12, WIDTH, HEIGHT, None, None).unwrap(),
            ),
        )
        .unwrap();
    let bs_fmt = MediaFormat::with_defaults(FourCc::H264, Resolution::new(WIDTH, HEIGHT).unwrap());

    for i in 0..3u64 {
        let mut out_lease = pool
            .acquire_at(
                1,
                FrameEntry::new(i, i * 1000, bs_fmt, Layouts::new(&[PlaneLayout::new(0, 8192, 8192)]).unwrap()),
            )
            .unwrap();
        enc.encode(&in_lease, &mut out_lease).expect("vepu580 encode");
        assert_eq!(enc.last_frame_is_idr(), i % 2 == 0);
    }

    let jobs = log.lock().unwrap();
    assert_eq!(jobs.len(), 3);
    for (idx, job) in jobs.iter().enumerate() {
        // Exact 6 writable classes (0..=5) totaling 1349 words (5396 bytes).
        assert_eq!(job.write_runs.len(), 6);
        let mut total_words = 0usize;
        for (c, (first, words)) in job.write_runs.iter().enumerate() {
            assert_eq!(*first, u32::from(VEPU580_CLASSES[c].first));
            assert_eq!(words.len(), usize::from(VEPU580_CLASSES[c].words));
            total_words += words.len();
        }
        assert_eq!(total_words, 1349);
        assert_eq!(job.read, Some((u32::from(vepu580_h264::READ_BACK.first), u32::from(vepu580_h264::READ_BACK.count))));

        // Confinement checks against Lemnos `regjob_vepu580.rs`:
        // - reg0021 (`FUNC_EN`): RESETN_HW_EN (bit 1) must be 0.
        assert_eq!(job.write_runs[0].1[21] & (1 << 1), 0);
        // - reg0008 (`INT_EN`): watchdog bit 8 must be 0.
        assert_eq!(job.write_runs[0].1[8] & (1 << 8), 0);
        // - reg0193 (`DUAL_CORE` = word 193 - 160 = 33 in class 1): must be 0.
        assert_eq!(job.write_runs[1].1[193 - 160], 0);
        // - RC class (word 1056 - 1024 = 32) chroma KLUT offset populated, PAR quant bias populated.
        assert_eq!(job.write_runs[2].1[1057 - 1024] & 0x3ffff, 0x10);
        assert_eq!(job.write_runs[3].1[1484 - 1472] & 0x3ff, 683);

        // Verify slot alignments enforced per `VEPU580_SLOTS`.
        for &(slot, _buf, off) in &job.refs {
            match slot {
                163..=166 => assert_eq!(off % 4096, 0, "RFP slot {slot} misaligned"),
                167..=171 => assert_eq!(off % 1024, 0, "CMV/DSP/MEIW slot {slot} misaligned"),
                172..=174 => assert_eq!(off % 128, 0, "BS ring slot {slot} misaligned"),
                _ => {}
            }
        }
        let nal = (job.write_runs[1].1[pic::reg0236::NAL_UNIT_TYPE.word as usize - 160] >> pic::reg0236::NAL_UNIT_TYPE.lsb) & 0x1f;
        let sli = (job.write_runs[1].1[pic::reg0239::SLI_TYPE.word as usize - 160] >> pic::reg0239::SLI_TYPE.lsb) & 0x3;
        if idx % 2 == 0 {
            assert_eq!((nal, sli), (5, 2));
        } else {
            assert_eq!((nal, sli), (1, 0));
        }
    }
    // Check ping-pong between job 0 (IDR) and job 1 (P).
    let find_ref = |job: &CapturedJob, slot: u32| job.refs.iter().find(|r| r.0 == slot).map(|r| r.2);
    assert_eq!(find_ref(&jobs[1], 165), find_ref(&jobs[0], 163)); // RFPR[1] == RFPW[0]
    assert_ne!(find_ref(&jobs[1], 163), find_ref(&jobs[0], 163)); // RFPW[1] != RFPW[0]
}
