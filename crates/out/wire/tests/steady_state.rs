//! Steady-state proof: thousands of single-chunk and multi-chunk frames encoded with
//! `FrameChunks::next_into` and reassembled by `FrameReceiver::push` allocate zero bytes after
//! warm-up and count every copied byte in `COPY_WIRE_IN`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use styx_format::FourCc;
use styx_frame::{BufferSize, FramePool};
use styx_wire::{
    COPY_WIRE_IN, ChunkHeader, FrameChunks, FrameDescriptor, FrameReceiver, HEADER_LEN,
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
