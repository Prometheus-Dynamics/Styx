//! Proves zero steady-state heap allocations on the multi-subscriber shared-ring hot path
//! (`Producer::begin` + `publish_with` + `reclaim` + `Reader::next_frame` + `Reader::latest`).
//!
//! Its own test binary (`[[test]] name = "steady_alloc"`) because it installs a `#[global_allocator]`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::os::unix::net::UnixStream;

use shm_ring::SampleTime;
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, packed_layouts};
use styx_socket::{Limits, Producer, ProducerConfig, Reader};

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

fn count_alloc() {
    let _ = COUNTING.try_with(|on| {
        if on.get() {
            let _ = ALLOCS.try_with(|n| n.set(n.get() + 1));
        }
    });
}

struct CountingAlloc;

// SAFETY: forwards every call unchanged to `System`; increments only const-initialized
// thread-local cells, which never allocate.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_alloc();
        // SAFETY: caller upholds GlobalAlloc's contract; forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: ptr came from System with layout; forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_alloc();
        // SAFETY: caller upholds GlobalAlloc's contract; forwarded unchanged.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_alloc();
        // SAFETY: caller upholds GlobalAlloc's contract; forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[test]
fn three_reader_fanout_and_latest_skip_allocate_nothing_in_steady_state() {
    const W: u32 = 64;
    const H: u32 = 32;
    const PAYLOAD: usize = (W * H) as usize;

    let mut producer = Producer::new(ProducerConfig {
        payload: PAYLOAD,
        buffers: 8,
        history: 16,
    })
    .expect("producer");
    producer.set_keep(2);
    producer.set_reserve(2);

    let limits = Limits {
        max_held: 2,
        max_hold: None,
    };
    let mut readers = Vec::with_capacity(3);
    for _ in 0..3 {
        let (a, b) = UnixStream::pair().expect("pair");
        let handle = std::thread::spawn(move || Reader::connect(b).expect("connect"));
        producer.accept(a, limits).expect("accept");
        readers.push(handle.join().expect("reader join"));
    }

    let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(W, H).expect("res"));
    let layouts = packed_layouts(FourCc::GREY, W, H, None, None).expect("layouts");
    let user = [0xA5u8; 128];

    // Warm up 16 frames before counting.
    for id in 1..=16u64 {
        let entry = FrameEntry::new(id, SampleTime::now().as_nanos(), format, layouts);
        let mut lease = producer.begin(entry).expect("warmup begin");
        lease.write().expect("write").bytes().fill(id as u8);
        producer.publish_with(lease, &user).expect("warmup publish");
        for r in &mut readers {
            let f = r.next_frame().expect("next").expect("frame");
            assert_eq!(f.lease().id(), id);
            drop(f);
        }
        producer.reclaim();
    }

    // Steady state: 500 frames across 3 readers (readers 0 & 1 drain every frame via next_frame;
    // reader 2 drains every 3rd frame via latest() to exercise the multi-frame skip path).
    ALLOCS.with(|n| n.set(0));
    COUNTING.with(|on| on.set(true));

    for id in 17..=516u64 {
        let entry = FrameEntry::new(id, id * 8_333_333, format, layouts);
        let mut lease = producer.begin(entry).expect("steady begin");
        lease.write().expect("write").bytes()[0] = id as u8;
        producer.publish_with(lease, &user).expect("steady publish");

        // Readers 0 and 1 take every frame.
        for r in &mut readers[..2] {
            let f = r.next_frame().expect("next").expect("frame");
            assert_eq!(f.lease().id(), id);
            assert_eq!(f.user().len(), user.len());
            drop(f);
        }

        // Reader 2 drains every 3rd frame via latest(), skipping 2 superseded entries each time.
        if id % 3 == 0 {
            let f = readers[2].latest().expect("latest").expect("frame");
            assert_eq!(f.lease().id(), id);
            drop(f);
        }

        // O(1) stats accessors used by styx-service on every frame.
        let _ = producer.reader_count();
        let _ = producer.reclaimed_count();
        producer.reclaim();
    }

    COUNTING.with(|on| on.set(false));
    let allocs = ALLOCS.with(Cell::get);
    assert_eq!(
        allocs, 0,
        "steady-state multi-reader socket fan-out allocated {allocs} times"
    );
    assert!(
        readers[2].stats().superseded > 0,
        "reader 2 must exercise the multi-frame latest() skip path"
    );
}
