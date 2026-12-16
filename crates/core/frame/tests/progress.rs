//! A lease made at its frame's start: rows from time, completion and failure seen by every share,
//! waits woken by the producer, and a later acquire of the slot with no progress.

use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{
    BufferSize, FrameEntry, FramePool, ProgressState, ProgressWait, SliceTiming, packed_layouts,
};

fn grey(id: u64) -> FrameEntry {
    let layouts = packed_layouts(FourCc::GREY, 8, 8, None, None).unwrap();
    let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(8, 8).unwrap());
    FrameEntry::new(id, 1_000, format, layouts)
}

static NOW_A: AtomicU64 = AtomicU64::new(0);
fn now_a() -> u64 {
    NOW_A.load(Ordering::Relaxed)
}

fn timing(clock: fn() -> u64, line_ns: u64) -> SliceTiming {
    SliceTiming {
        start_ns: 1_000,
        line_ns,
        rows: 8,
        clock,
    }
}

#[test]
fn every_share_sees_rows_from_time_then_completion() {
    let pool: FramePool = FramePool::host(1, BufferSize::new(64, 0)).unwrap();
    NOW_A.store(1_000, Ordering::Relaxed);
    let lease = pool.acquire_started(0, grey(7), timing(now_a, 10)).unwrap();
    let early = lease.share();
    let p = early.progress().expect("made at its start: progress");
    assert_eq!(p.state(), ProgressState::Running);
    assert_eq!(p.rows(), 0);
    NOW_A.store(1_045, Ordering::Relaxed);
    assert_eq!(p.rows(), 3, "4 rows landed, one held back");
    assert_eq!(p.ready(3), Some(ProgressWait::Rows(3)));
    assert_eq!(p.ready(4), None);
    NOW_A.store(1_000_000, Ordering::Relaxed);
    assert_eq!(p.rows(), 7, "never the last row while running");
    assert!(lease.complete_progress());
    assert!(!lease.complete_progress(), "complete is final");
    assert!(!lease.fail_progress(), "complete is final");
    assert_eq!(early.progress().unwrap().rows(), 8);
    assert_eq!(
        early.progress().unwrap().ready(u32::MAX),
        Some(ProgressWait::Complete)
    );
    drop((lease, early));
    // The slot's next acquire is a complete frame: no progress left over.
    let next = pool.acquire_at(0, grey(8)).unwrap();
    assert!(next.progress().is_none());
    assert!(!next.complete_progress());
}

#[test]
fn a_failed_frame_ends_every_wait_and_stays_failed() {
    let pool: FramePool = FramePool::host(1, BufferSize::new(64, 0)).unwrap();
    // No line time known: rows stay 0, so the wait is on the producer alone.
    let lease = pool.acquire_started(0, grey(1), timing(now_a, 0)).unwrap();
    let held = lease.share();
    let waiter = thread::spawn(move || {
        let started = Instant::now();
        let w = held
            .progress()
            .unwrap()
            .wait_complete(Duration::from_secs(20));
        (w, started.elapsed())
    });
    thread::sleep(Duration::from_millis(50));
    assert!(lease.fail_progress());
    let (w, took) = waiter.join().unwrap();
    assert_eq!(w, ProgressWait::Failed);
    assert!(
        took < Duration::from_secs(10),
        "woken by the fail, not the timeout"
    );
    assert!(lease.progress().unwrap().is_failed());
    assert!(!lease.complete_progress(), "failed is final");
}

fn mono() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

#[test]
fn a_wait_for_rows_sleeps_until_they_land_by_time() {
    let pool: FramePool = FramePool::host(1, BufferSize::new(64, 0)).unwrap();
    let start = mono();
    // 8 rows of 20 ms: row 2 is final from 3 lines in.
    let t = SliceTiming {
        start_ns: start,
        line_ns: 20_000_000,
        rows: 8,
        clock: mono,
    };
    let lease = pool.acquire_started(0, grey(2), t).unwrap();
    let w = lease.progress().unwrap().wait(2, Duration::from_secs(20));
    let at = mono() - start;
    assert!(matches!(w, ProgressWait::Rows(r) if r >= 2), "{w:?}");
    assert!(at >= 60_000_000, "not before the rows landed: {at} ns");
    // A wait that times out says so.
    let w = lease.progress().unwrap().wait(7, Duration::from_millis(1));
    assert_eq!(w, ProgressWait::TimedOut);
}

#[test]
fn explicit_row_progress_wakes_wait_rows_and_resets_on_reacquire() {
    let pool: FramePool = FramePool::host(1, BufferSize::new(64, 0)).unwrap();

    // Complete frames report full height immediately without waiting.
    let complete = pool.acquire(grey(10)).unwrap();
    assert!(complete.progress().is_none());
    assert_eq!(complete.rows_ready(), 8);
    assert_eq!(
        complete.wait_rows(8, Duration::ZERO),
        ProgressWait::Complete
    );
    #[cfg(not(styx_portable_atomic))]
    {
        let erased = complete.erase();
        assert_eq!(erased.rows_ready(), 8);
        assert_eq!(erased.wait_rows(8, Duration::ZERO), ProgressWait::Complete);
    }
    drop(complete);

    // Progressive frame driven explicitly by the producer.
    let producer = pool.acquire_progressive(grey(11)).unwrap();
    let consumer = producer.share();
    assert_eq!(consumer.rows_ready(), 0);

    let waiter = thread::spawn(move || {
        let started = Instant::now();
        let first = consumer.wait_rows(4, Duration::from_secs(20));
        let done = consumer.wait_rows(8, Duration::from_secs(20));
        (first, done, consumer.rows_ready(), started.elapsed())
    });

    thread::sleep(Duration::from_millis(25));
    assert!(producer.advance_progress(2));
    assert!(!producer.advance_progress(1), "monotonic: cannot regress");
    assert!(producer.advance_progress(4));
    assert_eq!(producer.rows_ready(), 4);
    assert!(producer.advance_progress(100), "clamps to height - 1");
    assert_eq!(producer.rows_ready(), 7);
    assert!(!producer.advance_progress(100), "already at cap");

    thread::sleep(Duration::from_millis(25));
    assert!(producer.complete_progress());
    assert!(!producer.advance_progress(7), "no advance after completion");

    let (first, done, final_rows, took) = waiter.join().unwrap();
    assert!(
        matches!(first, ProgressWait::Rows(r) if r >= 4),
        "{first:?}"
    );
    assert_eq!(done, ProgressWait::Complete);
    assert_eq!(final_rows, 8);
    assert!(took < Duration::from_secs(10), "woken without timeout");
    drop(producer);

    // Re-acquiring the slot clears explicit_rows back to 0.
    let next = pool.acquire_progressive(grey(12)).unwrap();
    assert_eq!(next.rows_ready(), 0);
}
