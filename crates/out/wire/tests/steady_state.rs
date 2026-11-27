//! Steady-state proof: thousands of single-chunk and multi-chunk frames encoded with
//! `FrameChunks::next_into` and reassembled by `FrameReceiver::push` allocate zero bytes after
//! warm-up and count every copied byte in `COPY_WIRE_IN`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use styx_format::FourCc;
#[cfg(feature = "frame")]
use styx_frame::{BufferSize, FramePool};
#[cfg(feature = "frame")]
use styx_wire::{COPY_WIRE_IN, FrameReceiver};
use styx_wire::{
    ChunkHeader, FrameChunks, FrameDescriptor, HEADER_LEN, StaticFrameAssembler, StridedFrameChunks,
};

struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

// SAFETY: forwards every call to `System` unchanged; it only counts this thread's allocations.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        // SAFETY: caller's `GlobalAlloc` contract is forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        // SAFETY: as for `alloc`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        // SAFETY: as for `alloc`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: as for `alloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocations() -> u64 {
    ALLOCATIONS.with(Cell::get)
}

#[test]
fn static_frame_assembler_allocates_zero_from_construction_through_steady_state() {
    // 172x64 RGB565 BE = 22,016 bytes -> 3 chunks at 8192-byte serial MTU.
    let desc_multi = FrameDescriptor::packed(FourCc::RGBR, 172, 64).unwrap();
    // 64x32 R8 = 2,048 bytes -> 1 chunk.
    let desc_single = FrameDescriptor::packed(FourCc::R8, 64, 32).unwrap();

    // Pre-allocate test buffers outside the measured window (on an MCU these live in static SRAM/PSRAM).
    let src_multi = vec![0x6d_u8; desc_multi.total_len as usize];
    let src_single = vec![0xd6_u8; desc_single.total_len as usize];
    let mut dst_fb = vec![0_u8; desc_multi.total_len as usize];
    let mut tx_buf = [0_u8; 8192];

    const FRAMES: u64 = 1_000;

    let allocs_before = allocations();
    let mut asm = StaticFrameAssembler::new();

    for seq in 0..FRAMES {
        let completed = if seq % 2 == 0 {
            let mut chunks = FrameChunks::new(seq, desc_multi, &src_multi, tx_buf.len()).unwrap();
            let mut out = None;
            while let Some(res) = chunks.next_into(&mut tx_buf) {
                let n = res.unwrap();
                if let Some(frame) = asm.push(&tx_buf[..n], &mut dst_fb).unwrap() {
                    out = Some(frame);
                }
            }
            out.unwrap()
        } else {
            let n = ChunkHeader::single(seq, desc_single)
                .encode_packet(&src_single, &mut tx_buf)
                .unwrap();
            assert_eq!(n, HEADER_LEN + src_single.len());
            asm.push(&tx_buf[..n], &mut dst_fb).unwrap().unwrap()
        };

        assert_eq!(completed.seq, seq);
        assert_eq!(dst_fb[0], if seq % 2 == 0 { 0x6d } else { 0xd6 });
    }

    let allocs_after = allocations();
    assert_eq!(
        allocs_after - allocs_before,
        0,
        "StaticFrameAssembler allocated during construction or frame assembly"
    );
    assert_eq!(asm.stats().frames_completed, FRAMES);

    // Also verify StridedFrameChunks::roi + next_parts allocates zero bytes.
    let roi_src = vec![0x42_u8; 640 * 480];
    let mut roi_dst = vec![0_u8; 160 * 120];
    let allocs_before = allocations();
    let mut roi_asm = StaticFrameAssembler::new();
    for seq in 0..200u64 {
        let mut chunks = StridedFrameChunks::roi(
            seq,
            FourCc::R8,
            &roi_src,
            640,
            480,
            640,
            100,
            80,
            160,
            120,
            4096,
        )
        .unwrap();
        let mut done = None;
        while let Some((hdr, rows)) = chunks.next_parts() {
            let pkt_len = HEADER_LEN + rows.payload_len();
            tx_buf[..HEADER_LEN].copy_from_slice(&hdr);
            rows.copy_into(&mut tx_buf[HEADER_LEN..pkt_len]).unwrap();
            if let Some(c) = roi_asm.push(&tx_buf[..pkt_len], &mut roi_dst).unwrap() {
                done = Some(c);
            }
        }
        assert_eq!(done.unwrap().seq, seq);
    }
    assert_eq!(
        allocations() - allocs_before,
        0,
        "StridedFrameChunks::roi allocated"
    );
}

#[cfg(feature = "frame")]
#[test]
fn steady_state_chunked_and_unchunked_frames_allocate_nothing() {
    // 172x64 RGB565 BE = 22,016 bytes -> 3 chunks at 8192-byte serial MTU.
    let desc_multi = FrameDescriptor::packed(FourCc::RGBR, 172, 64).unwrap();
    // 64x32 R8 = 2,048 bytes -> 1 chunk at 8192-byte serial MTU.
    let desc_single = FrameDescriptor::packed(FourCc::R8, 64, 32).unwrap();

    let pool: FramePool =
        FramePool::host(3, BufferSize::new(desc_multi.total_len as usize, 64)).unwrap();
    let mut receiver = FrameReceiver::new(pool);

    let src_multi = vec![0x5a_u8; desc_multi.total_len as usize];
    let src_single = vec![0xa5_u8; desc_single.total_len as usize];
    let mut tx_buf = [0_u8; 8192];

    const WARM_UP: u64 = 16;
    const FRAMES: u64 = 1_000;

    let mut allocs_before = 0u64;
    let mut bytes_before = 0usize;
    let mut expected_bytes = 0usize;

    for seq in 0..FRAMES {
        if seq == WARM_UP {
            allocs_before = allocations();
            bytes_before = COPY_WIRE_IN.bytes();
        }

        let lease = if seq % 2 == 0 {
            let mut chunks = FrameChunks::new(seq, desc_multi, &src_multi, tx_buf.len()).unwrap();
            let mut out = None;
            while let Some(res) = chunks.next_into(&mut tx_buf) {
                let n = res.unwrap();
                if let Some(frame) = receiver.push(&tx_buf[..n], seq * 1_000_000).unwrap() {
                    out = Some(frame);
                }
            }
            if seq >= WARM_UP {
                expected_bytes += src_multi.len();
            }
            out.unwrap()
        } else {
            let n = ChunkHeader::single(seq, desc_single)
                .encode_packet(&src_single, &mut tx_buf)
                .unwrap();
            assert_eq!(n, HEADER_LEN + src_single.len());
            if seq >= WARM_UP {
                expected_bytes += src_single.len();
            }
            receiver
                .push(&tx_buf[..n], seq * 1_000_000)
                .unwrap()
                .unwrap()
        };

        let shared = lease.share();
        let read = shared.read().unwrap();
        assert_eq!(
            read.plane(0).unwrap().data[0],
            if seq % 2 == 0 { 0x5a } else { 0xa5 }
        );
    }

    let allocs_after = allocations();
    let bytes_after = COPY_WIRE_IN.bytes();

    assert_eq!(
        allocs_after - allocs_before,
        0,
        "steady-state wire framing and reassembly allocated"
    );
    assert!(bytes_after - bytes_before >= expected_bytes);
    assert_eq!(receiver.stats().frames_completed, FRAMES);
}

#[cfg(all(feature = "socket", target_os = "linux"))]
#[test]
fn steady_state_wire_to_socket_ring_allocates_nothing_and_makes_no_extra_copy() {
    use std::os::unix::net::UnixStream;
    use std::thread;

    use styx_frame::COPY_INTO;
    use styx_socket::{Limits, Producer, ProducerConfig, Reader};
    use styx_wire::SocketBridge;

    let desc_multi = FrameDescriptor::packed(FourCc::RGBR, 172, 64).unwrap();
    let desc_single = FrameDescriptor::packed(FourCc::R8, 64, 32).unwrap();

    let mut producer = Producer::new(ProducerConfig {
        payload: desc_multi.total_len as usize,
        buffers: 4,
        history: 8,
    })
    .expect("producer");
    let (a, b) = UnixStream::pair().expect("unix pair");
    let client = thread::spawn(move || Reader::connect(b).expect("reader connect"));
    producer
        .accept(
            a,
            Limits {
                max_held: 2,
                max_hold: None,
            },
        )
        .expect("producer accept");
    let mut reader = client.join().expect("reader thread");

    let mut bridge = SocketBridge::new();
    let src_multi = vec![0x3c_u8; desc_multi.total_len as usize];
    let src_single = vec![0xc3_u8; desc_single.total_len as usize];
    let mut tx_buf = [0_u8; 8192];

    const WARM_UP: u64 = 16;
    const FRAMES: u64 = 500;

    let mut allocs_before = 0u64;
    let copy_into_before = COPY_INTO.copies();

    for seq in 0..FRAMES {
        if seq == WARM_UP {
            allocs_before = allocations();
        }

        if seq % 2 == 0 {
            let mut chunks = FrameChunks::new(seq, desc_multi, &src_multi, tx_buf.len()).unwrap();
            let mut published = false;
            while let Some(res) = chunks.next_into(&mut tx_buf) {
                let n = res.unwrap();
                if bridge
                    .push(&mut producer, &tx_buf[..n], seq * 1_000_000)
                    .unwrap()
                    .is_some()
                {
                    published = true;
                }
            }
            assert!(published);
        } else {
            let n = ChunkHeader::single(seq, desc_single)
                .encode_packet(&src_single, &mut tx_buf)
                .unwrap();
            bridge
                .push(&mut producer, &tx_buf[..n], seq * 1_000_000)
                .unwrap()
                .unwrap();
        }

        let frame = reader
            .next_frame()
            .expect("next_frame")
            .expect("frame ready");
        let first_byte = frame
            .read(|lease| lease.read().unwrap().plane(0).unwrap().data[0])
            .expect("not torn");
        assert_eq!(first_byte, if seq % 2 == 0 { 0x3c } else { 0xc3 });
        drop(frame);
    }

    let allocs_after = allocations();
    assert_eq!(
        allocs_after - allocs_before,
        0,
        "steady-state wire -> styx-socket ring -> Reader allocated"
    );
    assert_eq!(
        COPY_INTO.copies() - copy_into_before,
        0,
        "direct wire -> styx-socket ring path must not make a second copy"
    );
    assert_eq!(bridge.stats().frames_completed, FRAMES);
    assert_eq!(producer.stats().published, FRAMES);
}
