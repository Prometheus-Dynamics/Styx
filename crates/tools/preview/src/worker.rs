//! The preview thread: takes the newest waiting frame, encodes and publishes it through its
//! output, and runs what the output needs between frames (readers attaching to a ring, an Orion
//! connection kept). It is the only thread that touches the output.

#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use styx_frame::FrameLease;
#[cfg(target_os = "linux")]
use styx_jpeg::JpegEncoder;
#[cfg(target_os = "linux")]
use styx_socket::{Limits, Producer};

use crate::encode::Failure;
#[cfg(target_os = "linux")]
use crate::encode::encode_publish;
use crate::header::FrameMeta;
#[cfg(target_os = "linux")]
use crate::scale::Downscale;
use crate::{Shared, lock};

/// Where a preview's JPEGs go.
pub(crate) trait Output {
    /// The longest the worker sleeps with nothing to do; `None`: until it is woken.
    fn tick(&self) -> Option<Duration> {
        None
    }
    /// Between frames: accepts `attach` and keeps the output alive. Returns failures to count.
    /// `closing` says whether the preview is being dropped (a reconnect stops on it).
    #[cfg(target_os = "linux")]
    fn service(&mut self, attach: Vec<UnixStream>, closing: &dyn Fn() -> bool) -> u64;
    /// Between frames: keeps the output alive. Returns failures to count.
    /// `closing` says whether the preview is being dropped (a reconnect stops on it).
    #[cfg(not(target_os = "linux"))]
    fn service(&mut self, closing: &dyn Fn() -> bool) -> u64;
    /// Whether anyone takes previews now. A frame taken while nobody does is dropped unencoded.
    fn wanted(&self) -> bool {
        true
    }
    /// Encodes and publishes `frame`, the `sequence`th preview, after `dropped` frames not
    /// published. The JPEG's length.
    fn emit<M>(
        &mut self,
        frame: &FrameLease<M>,
        meta: FrameMeta,
        sequence: u64,
        dropped: u64,
    ) -> Result<usize, Failure>;
    /// Applies a runtime tuning change (`scale_width` and/or JPEG `quality`) on the worker thread.
    fn apply_tune(
        &mut self,
        scale_width: Option<u32>,
        quality: Option<u8>,
        max_width: u32,
        max_height: u32,
    );
    /// The readers or subscribers now.
    fn readers(&self) -> usize;
}

/// The preview's own shared ring (`styx-socket`).
#[cfg(target_os = "linux")]
pub(crate) struct Ring {
    pub(crate) producer: Producer,
    pub(crate) encoder: JpegEncoder,
    pub(crate) scale: Downscale,
    pub(crate) capacity: usize,
}

#[cfg(target_os = "linux")]
impl Output for Ring {
    fn tick(&self) -> Option<Duration> {
        (self.producer.stats().readers > 0).then_some(Duration::from_millis(50))
    }

    fn service(&mut self, attach: Vec<UnixStream>, _closing: &dyn Fn() -> bool) -> u64 {
        let mut failures = 0;
        for socket in attach {
            if self.producer.accept(socket, Limits::default()).is_err() {
                failures += 1;
            }
        }
        self.producer.reap_closed();
        failures
    }

    fn wanted(&self) -> bool {
        self.producer.stats().readers > 0
    }

    fn emit<M>(
        &mut self,
        frame: &FrameLease<M>,
        _: FrameMeta,
        _: u64,
        _: u64,
    ) -> Result<usize, Failure> {
        encode_publish(
            &mut self.producer,
            &mut self.encoder,
            &mut self.scale,
            frame,
            self.capacity,
        )
    }

    fn apply_tune(
        &mut self,
        scale_width: Option<u32>,
        quality: Option<u8>,
        max_width: u32,
        max_height: u32,
    ) {
        if let Some(w) = scale_width {
            self.scale
                .set_max(w as usize, max_width as usize, max_height as usize);
        }
        if let Some(q) = quality {
            self.encoder = JpegEncoder::new(q);
        }
    }

    fn readers(&self) -> usize {
        self.producer.stats().readers
    }
}

/// Runs until the preview is dropped.
pub(crate) fn run<M: Send + Sync + 'static, K: Send + 'static, O: Output>(
    shared: &Arc<Shared<M, K>>,
    mut output: O,
) {
    // Establish the initial output connection / wanted state immediately on start so an idle
    // Orion preview declares its topic without waiting a full tick.
    #[cfg(target_os = "linux")]
    let init_failures = output.service(Vec::new(), &|| lock(&shared.state).closing);
    #[cfg(not(target_os = "linux"))]
    let init_failures = output.service(&|| lock(&shared.state).closing);
    {
        let state = lock(&shared.state);
        #[cfg(target_os = "linux")]
        let has_attach = !state.attach.is_empty();
        #[cfg(not(target_os = "linux"))]
        let has_attach = false;
        shared
            .wanted
            .store(output.wanted() || has_attach, Ordering::Release);
    }
    if init_failures > 0 {
        lock(&shared.state).stats.failed += init_failures;
    }

    loop {
        #[cfg(target_os = "linux")]
        let (taken, sockets, tune) = {
            let mut state = lock(&shared.state);
            loop {
                if state.closing {
                    return;
                }
                if state.latest.is_some()
                    || !state.attach.is_empty()
                    || state.pending_scale_width.is_some()
                    || state.pending_quality.is_some()
                {
                    break;
                }
                match output.tick() {
                    None => {
                        state = shared
                            .wake
                            .wait(state)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    Some(tick) => {
                        let (next, timeout) = shared
                            .wake
                            .wait_timeout(state, tick)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        state = next;
                        if timeout.timed_out() {
                            break;
                        }
                    }
                }
            }
            let sequence = state.stats.published;
            // Every offered frame before this one that was not published.
            let offered = state.stats.offered.saturating_add(
                shared.idle_fast.load(Ordering::Relaxed)
                    + shared.refused_fast.load(Ordering::Relaxed)
                    + shared.rate_capped_fast.load(Ordering::Relaxed),
            );
            let dropped = offered.saturating_sub(sequence + 1);
            let taken = state
                .latest
                .take()
                .map(|(frame, keep, meta)| (frame, keep, meta, sequence, dropped));
            let tune = (
                state.pending_scale_width.take(),
                state.pending_quality.take(),
                state.max_width,
                state.max_height,
            );
            (taken, std::mem::take(&mut state.attach), tune)
        };

        #[cfg(not(target_os = "linux"))]
        let (taken, tune) = {
            let mut state = lock(&shared.state);
            loop {
                if state.closing {
                    return;
                }
                if state.latest.is_some()
                    || state.pending_scale_width.is_some()
                    || state.pending_quality.is_some()
                {
                    break;
                }
                match output.tick() {
                    None => {
                        state = shared
                            .wake
                            .wait(state)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    Some(tick) => {
                        let (next, timeout) = shared
                            .wake
                            .wait_timeout(state, tick)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        state = next;
                        if timeout.timed_out() {
                            break;
                        }
                    }
                }
            }
            let sequence = state.stats.published;
            // Every offered frame before this one that was not published.
            let offered = state.stats.offered.saturating_add(
                shared.idle_fast.load(Ordering::Relaxed)
                    + shared.refused_fast.load(Ordering::Relaxed)
                    + shared.rate_capped_fast.load(Ordering::Relaxed),
            );
            let dropped = offered.saturating_sub(sequence + 1);
            let taken = state
                .latest
                .take()
                .map(|(frame, keep, meta)| (frame, keep, meta, sequence, dropped));
            let tune = (
                state.pending_scale_width.take(),
                state.pending_quality.take(),
                state.max_width,
                state.max_height,
            );
            (taken, tune)
        };

        if tune.0.is_some() || tune.1.is_some() {
            output.apply_tune(tune.0, tune.1, tune.2, tune.3);
        }

        #[cfg(target_os = "linux")]
        let failures = output.service(sockets, &|| lock(&shared.state).closing);
        #[cfg(not(target_os = "linux"))]
        let failures = output.service(&|| lock(&shared.state).closing);

        let wanted = output.wanted();

        // The frame and what keeps it alive are released together, once it is published or dropped.
        let outcome = taken.map(|(frame, _keep, meta, sequence, dropped)| {
            if !wanted {
                return None;
            }
            let started = std::time::Instant::now();
            let result = output.emit(&frame, meta, sequence, dropped);
            Some((result, started.elapsed()))
        });

        let mut state = lock(&shared.state);
        #[cfg(target_os = "linux")]
        let has_attach = !state.attach.is_empty();
        #[cfg(not(target_os = "linux"))]
        let has_attach = false;
        shared
            .wanted
            .store(wanted || has_attach, Ordering::Release);
        state.stats.failed += failures;
        match outcome {
            None => {}
            Some(None) => state.stats.idle += 1,
            Some(Some((result, elapsed))) => match result {
                Ok(bytes) => {
                    state.stats.published += 1;
                    state.stats.jpeg_bytes += bytes as u64;
                    state.stats.encode_ns += elapsed.as_nanos() as u64;
                    state.bw.push(bytes.min(u32::MAX as usize) as u32);
                }
                #[cfg(target_os = "linux")]
                Err(Failure::NoBuffer) => state.stats.no_buffer += 1,
                Err(Failure::TooBig) => state.stats.too_big += 1,
                #[cfg(target_os = "linux")]
                Err(Failure::Refused | Failure::Encode | Failure::Publish) => {
                    state.stats.failed += 1;
                }
                #[cfg(not(target_os = "linux"))]
                Err(Failure::Refused | Failure::Publish) => {
                    state.stats.failed += 1;
                }
            },
        }
        state.stats.readers = output.readers();
    }
}
