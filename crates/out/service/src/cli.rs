//! CLI entry point for `styx-service` (shared by the standalone binary and the multicall `styx`
//! binary).

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use lemnos_linux_sys::poll::{POLLIN, poll_one};
use lemnos_linux_sys::signal::{SIGINT, SIGTERM, SignalFd};
use styx_native_run::SystemClock;
use styx_select::real::{Libcamera, Probe};

use crate::{Config, Daemon, Deps, Listers, Nothing, Service};

/// Runs `styx-service` with the arguments after the program/subcommand name.
pub fn run<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut iter = args.into_iter().map(Into::into);
    run_args(&mut iter)
}

#[inline(never)]
fn run_args(args: &mut dyn Iterator<Item = OsString>) -> ExitCode {
    let (Some(path), None) = (args.next(), args.next()) else {
        eprintln!("usage: styx-service CONFIG");
        return ExitCode::from(2);
    };
    let config = match Config::load(&PathBuf::from(path)) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("styx-service: {e}");
            return ExitCode::from(2);
        }
    };
    // Before any thread starts, so every thread inherits the blocked signals. They then reach
    // this descriptor and do not end the process, which would leave the cameras streaming.
    let signals = match SignalFd::new(&[SIGTERM, SIGINT]) {
        Ok(signals) => signals,
        Err(e) => {
            eprintln!("styx-service: signals: {e}");
            return ExitCode::FAILURE;
        }
    };
    let native: Arc<dyn styx_select::listing::NativeLister + Send + Sync> =
        match &config.lemnos_socket {
            Some(socket) => Arc::new(Daemon::new(socket.clone())),
            None => Arc::new(Nothing),
        };
    #[cfg(feature = "codec-block")]
    {
        let report = crate::codec_block::probe(config.lemnos_socket.as_deref());
        match &report.fallback_reason {
            Some(reason) => eprintln!(
                "styx-service: codec-block: {} (blocks={}, fallback: {reason})",
                report.selected,
                report.blocks.len()
            ),
            None => eprintln!(
                "styx-service: codec-block: {} (blocks={})",
                report.selected,
                report.blocks.len()
            ),
        }
    }
    let deps = Deps {
        clock: Arc::new(SystemClock::default()),
        listers: Listers {
            native,
            libcamera: Arc::new(Libcamera),
            v4l2: Arc::new(Probe),
        },
        outlets: Arc::new(crate::Discard),
    };
    let service = match Service::start(config, deps) {
        Ok(service) => service,
        Err(e) => {
            eprintln!("styx-service: {e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!(
        "styx-service: control socket {}",
        service.control_socket().display()
    );
    let waited = wait_for_signal(&signals);
    match &waited {
        Ok(signal) => eprintln!("styx-service: {}: stopping the cameras", name(*signal)),
        Err(e) => eprintln!("styx-service: waiting for a signal: {e}: stopping the cameras"),
    }
    // Each camera's thread ends, and its session stops the receiver, then the sensor, before it does.
    service.shutdown();
    if waited.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Blocks until one of the signals is pending, and returns its number.
fn wait_for_signal(signals: &SignalFd) -> std::io::Result<i32> {
    loop {
        if let Some(signal) = signals.read()? {
            return Ok(signal);
        }
        poll_one(signals.as_fd(), POLLIN, None)?;
    }
}

fn name(signal: i32) -> &'static str {
    match signal {
        SIGTERM => "SIGTERM",
        SIGINT => "SIGINT",
        _ => "signal",
    }
}
