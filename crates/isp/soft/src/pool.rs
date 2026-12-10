//! A persistent pool of helper threads for row bands: threads are started once per
//! [`crate::SoftIsp`] and sleep between frames, so a frame costs a wake-up, not a spawn.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

/// How long a round may wait for its helpers before [`Pool::run`] reports it, and how often it
/// reports again while it waits.
pub const STALL_AFTER: Duration = Duration::from_secs(1);

/// A band a helper has not claimed one of, or a job that is not a band.
pub const NO_BAND: usize = usize::MAX;

/// A round whose helpers have not all finished after [`STALL_AFTER`]: what [`Pool::run`] tells
/// its report while it waits (every [`STALL_AFTER`]), and once more when the round ends.
///
/// The wait itself cannot end early: the round's job borrows the caller's frame, so the caller
/// returns only when every helper is done with it. The report is the bound: it names who holds
/// the round up.
#[derive(Debug)]
pub struct Stall<'a> {
    /// How long the round has waited for its helpers.
    pub waited: Duration,
    /// The round has ended (the last report of it).
    pub ended: bool,
    /// The helpers still running the round's job, each with the band it last claimed
    /// ([`NO_BAND`] when none, or the job is not a band).
    pub stuck: &'a [(usize, usize)],
}

/// What [`Pool::run`] calls with a [`Stall`]; called on the waiting thread, without the pool's
/// lock.
pub type StallReport = Arc<dyn Fn(&Stall<'_>) + Send + Sync>;

type Job = dyn Fn(usize) + Sync + 'static;

/// The job of the current round, its lifetime erased.
#[derive(Clone, Copy)]
struct JobPtr(*const Job);

// SAFETY: the pointee is `Sync`, and `Pool::run` keeps it alive until every helper that took
// it has finished with it.
unsafe impl Send for JobPtr {}

#[derive(Default)]
struct State {
    /// Round counter; helpers wait for it to change.
    round: u64,
    job: Option<JobPtr>,
    /// Helpers taking part in the round (helpers `1..=active`).
    active: usize,
    /// Helpers of the round still running.
    pending: usize,
    /// The helpers running the round's job now, a bit each.
    running: u64,
    panicked: bool,
    shutdown: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    start: Condvar,
    done: Condvar,
    /// The band each thread (0 the caller, then the helpers) last claimed ([`Pool::claim`]).
    bands: Vec<AtomicUsize>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Jobs run outside the lock, so a poisoned lock only means a panic elsewhere.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Helper threads `1..=helpers`; the calling thread is index 0.
pub(crate) struct Pool {
    shared: Arc<Shared>,
    handles: Vec<JoinHandle<()>>,
    report: Option<StallReport>,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool")
            .field("helpers", &self.handles.len())
            .finish()
    }
}

impl Pool {
    /// Starts `helpers` threads (fewer if the system refuses to start more).
    pub fn new(helpers: usize) -> Self {
        // A bit of `running` each: at most 63 helpers.
        let helpers = helpers.min(63);
        let shared = Arc::new(Shared {
            bands: (0..=helpers).map(|_| AtomicUsize::new(NO_BAND)).collect(),
            ..Shared::default()
        });
        let handles = (1..=helpers)
            .map_while(|i| {
                let s = shared.clone();
                std::thread::Builder::new()
                    .name(format!("styx-soft-{i}"))
                    .spawn(move || helper(&s, i))
                    .ok()
            })
            .collect();
        Self {
            shared,
            handles,
            report: None,
        }
    }

    /// Reports a round held up past [`STALL_AFTER`] to `report` ([`Stall`]).
    pub fn set_report(&mut self, report: Option<StallReport>) {
        self.report = report;
    }

    /// Notes that thread `t` of the round (0 the caller) works on band `band` now, for a
    /// [`Stall`] report. One relaxed store.
    pub fn claim(&self, t: usize, band: usize) {
        if let Some(slot) = self.shared.bands.get(t) {
            slot.store(band, Ordering::Relaxed);
        }
    }

    pub fn helpers(&self) -> usize {
        self.handles.len()
    }

    /// Runs `f(i)` for every `i` in `0..n` (`n <= helpers + 1`), `f(0)` on the calling thread,
    /// and returns when all have finished. A panic in a helper is resumed here.
    pub fn run(&self, n: usize, f: &(dyn Fn(usize) + Sync + '_)) {
        let n = n.min(self.helpers() + 1);
        if n <= 1 {
            if n == 1 {
                f(0);
            }
            return;
        }
        // SAFETY: only the lifetime is erased; `Wait` below does not return (or unwind past
        // this frame) before every helper of this round has finished calling the job and the
        // pointer has been cleared.
        let job =
            JobPtr(unsafe { std::mem::transmute::<&(dyn Fn(usize) + Sync + '_), &'static Job>(f) });
        {
            let mut s = self.shared.lock();
            s.round += 1;
            s.job = Some(job);
            s.active = n - 1;
            s.pending = n - 1;
        }
        self.shared.start.notify_all();

        struct Wait<'a>(&'a Shared, Option<&'a StallReport>);
        impl Drop for Wait<'_> {
            fn drop(&mut self) {
                let mut s = self.0.lock();
                let mut waited = Duration::ZERO;
                // At most 64 entries, on the stack: a stall report allocates nothing.
                let mut stuck = [(0usize, NO_BAND); 64];
                while s.pending > 0 {
                    let (next, timed_out) = self
                        .0
                        .done
                        .wait_timeout(s, STALL_AFTER)
                        .unwrap_or_else(|e| e.into_inner());
                    s = next;
                    if !timed_out.timed_out() || s.pending == 0 {
                        continue;
                    }
                    waited += STALL_AFTER;
                    let Some(report) = self.1 else { continue };
                    let mut n = 0;
                    for helper in 1..64 {
                        if s.running & (1 << helper) != 0 {
                            let band = self
                                .0
                                .bands
                                .get(helper)
                                .map_or(NO_BAND, |b| b.load(Ordering::Relaxed));
                            stuck[n] = (helper, band);
                            n += 1;
                        }
                    }
                    drop(s);
                    report(&Stall {
                        waited,
                        ended: false,
                        stuck: &stuck[..n],
                    });
                    s = self.0.lock();
                }
                s.job = None;
                drop(s);
                if !waited.is_zero()
                    && let Some(report) = self.1
                {
                    report(&Stall {
                        waited,
                        ended: true,
                        stuck: &[],
                    });
                }
            }
        }
        let wait = Wait(&self.shared, self.report.as_ref());
        f(0);
        drop(wait);
        let mut s = self.shared.lock();
        if std::mem::take(&mut s.panicked) {
            drop(s);
            panic!("a software ISP worker thread panicked");
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.start.notify_all();
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

fn helper(shared: &Shared, index: usize) {
    let mut seen = 0;
    loop {
        let job = {
            let mut s = shared.lock();
            while s.round == seen && !s.shutdown {
                s = shared.start.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            if s.shutdown {
                return;
            }
            seen = s.round;
            if index > s.active {
                continue;
            }
            s.running |= 1 << index;
            s.job.expect("a round has a job")
        };
        // SAFETY: `Pool::run` keeps the job alive until `pending` reaches zero below.
        let r = catch_unwind(AssertUnwindSafe(|| unsafe { (*job.0)(index) }));
        let mut s = shared.lock();
        s.panicked |= r.is_err();
        s.running &= !(1 << index);
        shared.bands[index].store(NO_BAND, Ordering::Relaxed);
        s.pending -= 1;
        if s.pending == 0 {
            shared.done.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn runs_every_index_once_per_round() {
        let pool = Pool::new(3);
        for n in [1, 2, 4, 3, 4] {
            let hits: Vec<AtomicUsize> = (0..4).map(|_| AtomicUsize::new(0)).collect();
            pool.run(n, &|i| {
                hits[i].fetch_add(1, Ordering::Relaxed);
            });
            let counts: Vec<usize> = hits.iter().map(|h| h.load(Ordering::Relaxed)).collect();
            let want: Vec<usize> = (0..4).map(|i| usize::from(i < n)).collect();
            assert_eq!(counts, want, "n = {n}");
        }
    }

    /// A helper held in its band past STALL_AFTER: the caller's wait reports it, naming the
    /// helper and its band, every STALL_AFTER while it lasts and once when it ends; a round in
    /// time reports nothing.
    #[test]
    fn a_round_held_up_by_a_helper_is_reported_with_the_helper_and_its_band() {
        /// A report as seen: seconds waited, ended, the helpers and their bands.
        type Seen = (u64, bool, Vec<(usize, usize)>);
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let mut pool = Pool::new(2);
        let log = seen.clone();
        pool.set_report(Some(Arc::new(move |stall: &Stall<'_>| {
            log.lock()
                .unwrap()
                .push((stall.waited.as_secs(), stall.ended, stall.stuck.to_vec()));
        })));
        pool.run(3, &|_| {});
        assert!(
            seen.lock().unwrap().is_empty(),
            "a round in time is not reported"
        );

        // Helper 2 is held until the wait has reported it twice (a 30 s cap ends a broken run).
        let started = std::time::Instant::now();
        pool.run(3, &|t| {
            pool.claim(t, 10 + t);
            if t == 2 {
                while seen.lock().unwrap().len() < 2 && started.elapsed() < Duration::from_secs(30)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        });
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                (1, false, vec![(2, 12)]),
                (2, false, vec![(2, 12)]),
                (2, true, vec![]),
            ],
            "reported each second while held, then once at its end"
        );
    }

    #[test]
    fn helper_panic_reaches_the_caller_and_the_pool_recovers() {
        let pool = Pool::new(2);
        let r = catch_unwind(AssertUnwindSafe(|| {
            pool.run(3, &|i| assert_ne!(i, 2, "boom"));
        }));
        assert!(r.is_err());
        let hits = AtomicUsize::new(0);
        pool.run(3, &|_| {
            hits.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(hits.load(Ordering::Relaxed), 3);
    }
}
