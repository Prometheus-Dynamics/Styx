//! Persistent worker thread pool for row-slice H.264 encoding and half-pel plane building.
//!
//! Mirrors `styx-soft/src/pool.rs`: worker threads are spawned once per [`crate::StyxH264`]
//! and parked on a condition variable between frames, avoiding per-frame thread creation overhead.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

type Job = dyn Fn(usize) + Sync + 'static;

#[derive(Clone, Copy)]
struct JobPtr(*const Job);

// SAFETY: the pointee is `Sync`, and `Pool::run` blocks until every worker finishes reading it.
unsafe impl Send for JobPtr {}

#[derive(Default)]
struct State {
    round: u64,
    job: Option<JobPtr>,
    active: usize,
    pending: usize,
    panicked: bool,
    shutdown: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    start: Condvar,
    done: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Helper threads `1..=helpers`; the calling thread executes index `0`.
pub(crate) struct Pool {
    shared: Arc<Shared>,
    handles: Vec<JoinHandle<()>>,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool")
            .field("helpers", &self.handles.len())
            .finish()
    }
}

impl Pool {
    /// Spawns `helpers` persistent worker threads (fewer if OS thread creation fails).
    pub(crate) fn new(helpers: usize) -> Self {
        let shared = Arc::new(Shared::default());
        let handles = (1..=helpers)
            .map_while(|i| {
                let s = shared.clone();
                std::thread::Builder::new()
                    .name(format!("styx-h264-{i}"))
                    .spawn(move || worker_loop(&s, i))
                    .ok()
            })
            .collect();
        Self { shared, handles }
    }

    pub(crate) fn helpers(&self) -> usize {
        self.handles.len()
    }

    /// Runs `f(i)` for every `i` in `0..n` (`n <= helpers + 1`), with `f(0)` on the calling
    /// thread. Propagates any worker panic to the caller after all workers complete.
    pub(crate) fn run(&self, n: usize, f: &(dyn Fn(usize) + Sync + '_)) {
        let n = n.min(self.helpers() + 1);
        if n <= 1 {
            if n == 1 {
                f(0);
            }
            return;
        }
        // SAFETY: only the lifetime is erased; `Wait` below blocks (even while unwinding) until
        // every worker dispatched for this round finishes calling `f` and clears `state.job`.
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

        struct Wait<'a>(&'a Shared);
        impl Drop for Wait<'_> {
            fn drop(&mut self) {
                let mut s = self.0.lock();
                while s.pending > 0 {
                    s = self.0.done.wait(s).unwrap_or_else(|e| e.into_inner());
                }
                s.job = None;
            }
        }
        let wait = Wait(&self.shared);
        f(0);
        drop(wait);
        let mut s = self.shared.lock();
        if std::mem::take(&mut s.panicked) {
            drop(s);
            panic!("an H.264 encoder worker thread panicked");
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

fn worker_loop(shared: &Shared, index: usize) {
    let mut seen = 0u64;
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
            s.job.expect("round has a job")
        };
        // SAFETY: `Pool::run` keeps `job` alive until `pending` drops to zero.
        let r = catch_unwind(AssertUnwindSafe(|| unsafe { (*job.0)(index) }));
        let mut s = shared.lock();
        s.panicked |= r.is_err();
        s.pending -= 1;
        if s.pending == 0 {
            shared.done.notify_all();
        }
    }
}
