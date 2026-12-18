//! CLI entry point for `styx-orion-bridge` (shared by the standalone binary and the multicall
//! `styx` binary).

use std::ffi::OsString;
use std::process::ExitCode;

#[cfg(target_os = "linux")]
mod linux_main {
    use std::ffi::OsString;
    use std::os::fd::AsFd;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    use lemnos_linux_sys::poll::{POLLIN, poll_one};
    use lemnos_linux_sys::signal::{SIGINT, SIGTERM, SignalFd};
    use orion::{Address, Orion};

    use crate::control::{BridgeConfig, ControlBridge};

    const DEFAULT_CONTROL_SOCKET: &str = "/run/styx/control.sock";
    const DEFAULT_PROGRAM: &str = "styx-orion-bridge";
    const DEFAULT_POLL_MS: u64 = 250;
    const MIN_POLL_MS: u64 = 50;
    const MAX_POLL_MS: u64 = 5_000;
    const RETRY_FIRST: Duration = Duration::from_millis(250);
    const RETRY_CAP: Duration = Duration::from_secs(5);

    struct Args {
        control_socket: PathBuf,
        orion: Address,
        poll_interval: Duration,
        program: String,
        recordings: Option<PathBuf>,
    }

    fn usage() {
        eprintln!(
            "usage: styx-orion-bridge [--control-socket PATH] [--orion ADDR] [--poll-ms MS] [--program NAME] [--recordings-dir DIR]"
        );
    }

    /// The recordings directory: `STATE_DIRECTORY` (systemd's `StateDirectory=`, its first entry
    /// when it lists several) when set, otherwise the configured one.
    fn recordings_dir(configured: Option<PathBuf>) -> Option<PathBuf> {
        std::env::var_os("STATE_DIRECTORY")
            .and_then(|dirs| std::env::split_paths(&dirs).find(|dir| !dir.as_os_str().is_empty()))
            .or(configured)
    }

    fn parse_args(args: &mut dyn Iterator<Item = OsString>) -> Result<Option<Args>, String> {
        let mut control_socket = PathBuf::from(DEFAULT_CONTROL_SOCKET);
        let mut orion = Address::default();
        let mut poll_ms = DEFAULT_POLL_MS;
        let mut program = DEFAULT_PROGRAM.to_owned();
        let mut recordings = None;

        let mut args = args.map(|a| {
            a.into_string()
                .map_err(|_| "arguments must be valid UTF-8".to_owned())
        });
        while let Some(arg) = args.next() {
            let arg = arg?;
            match arg.as_str() {
                "-h" | "--help" => {
                    usage();
                    return Ok(None);
                }
                "--control-socket" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--control-socket requires a path".to_owned())??;
                    control_socket = PathBuf::from(val);
                }
                "--orion" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--orion requires an address".to_owned())??;
                    orion = val
                        .parse::<Address>()
                        .map_err(|_| format!("invalid Orion address {val:?}"))?;
                }
                "--poll-ms" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--poll-ms requires milliseconds".to_owned())??;
                    let parsed = val
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --poll-ms {val:?}"))?;
                    if !(MIN_POLL_MS..=MAX_POLL_MS).contains(&parsed) {
                        return Err(format!(
                            "--poll-ms must be between {MIN_POLL_MS} and {MAX_POLL_MS}"
                        ));
                    }
                    poll_ms = parsed;
                }
                "--program" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--program requires a name".to_owned())??;
                    if val.is_empty() {
                        return Err("--program must not be empty".to_owned());
                    }
                    program = val;
                }
                "--recordings-dir" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--recordings-dir requires a directory".to_owned())??;
                    if val.is_empty() {
                        return Err("--recordings-dir must not be empty".to_owned());
                    }
                    recordings = Some(PathBuf::from(val));
                }
                other => return Err(format!("unknown argument {other:?}")),
            }
        }

        Ok(Some(Args {
            control_socket,
            orion,
            poll_interval: Duration::from_millis(poll_ms),
            program,
            recordings: recordings_dir(recordings),
        }))
    }

    #[inline(never)]
    pub fn run(args: &mut dyn Iterator<Item = OsString>) -> ExitCode {
        let args = match parse_args(args) {
            Ok(Some(args)) => args,
            Ok(None) => return ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("styx-orion-bridge: {err}");
                usage();
                return ExitCode::from(2);
            }
        };

        let signals = match SignalFd::new(&[SIGTERM, SIGINT]) {
            Ok(signals) => signals,
            Err(err) => {
                eprintln!("styx-orion-bridge: signals: {err}");
                return ExitCode::FAILURE;
            }
        };

        let stop = Arc::new(AtomicBool::new(false));
        let sig_stop = Arc::clone(&stop);
        let sig_thread = thread::spawn(move || {
            loop {
                match signals.read() {
                    Ok(Some(sig)) => {
                        let name = match sig {
                            SIGTERM => "SIGTERM",
                            SIGINT => "SIGINT",
                            _ => "signal",
                        };
                        eprintln!("styx-orion-bridge: {name}: stopping");
                        sig_stop.store(true, Ordering::Release);
                        break;
                    }
                    Ok(None) => {
                        let _ = poll_one(signals.as_fd(), POLLIN, None);
                    }
                    Err(err) => {
                        eprintln!("styx-orion-bridge: signal read failed: {err}");
                        sig_stop.store(true, Ordering::Release);
                        break;
                    }
                }
            }
        });

        eprintln!(
            "styx-orion-bridge: control={} orion={:?} poll={}ms recordings={}",
            args.control_socket.display(),
            args.orion,
            args.poll_interval.as_millis(),
            args.recordings.as_deref().map_or_else(
                || "none (nothing recorded)".to_owned(),
                |d| d.display().to_string()
            )
        );

        let mut backoff = RETRY_FIRST;
        while !stop.load(Ordering::Acquire) {
            match Orion::connect(&args.orion, &args.program) {
                Ok(client) => {
                    let mut cfg = BridgeConfig::new(args.control_socket.clone());
                    cfg.poll_interval = args.poll_interval;
                    cfg.recordings.clone_from(&args.recordings);
                    match ControlBridge::start(client, cfg) {
                        Ok(mut bridge) => {
                            backoff = RETRY_FIRST;
                            if let Err(err) = bridge.run(&stop)
                                && !stop.load(Ordering::Acquire)
                            {
                                eprintln!(
                                    "styx-orion-bridge: bridge disconnected ({err}); retrying in {}ms",
                                    backoff.as_millis()
                                );
                            }
                        }
                        Err(err) => {
                            eprintln!(
                                "styx-orion-bridge: start failed ({err}); retrying in {}ms",
                                backoff.as_millis()
                            );
                        }
                    }
                }
                Err(err) => {
                    eprintln!(
                        "styx-orion-bridge: connect failed ({err}); retrying in {}ms",
                        backoff.as_millis()
                    );
                }
            }

            if stop.load(Ordering::Acquire) {
                break;
            }
            sleep_interruptible(backoff, &stop);
            backoff = (backoff * 2).min(RETRY_CAP);
        }

        drop(sig_thread);
        ExitCode::SUCCESS
    }

    fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
        let mut left = duration;
        while !left.is_zero() && !stop.load(Ordering::Acquire) {
            let step = left.min(Duration::from_millis(50));
            thread::sleep(step);
            left = left.saturating_sub(step);
        }
    }
}

/// Runs `styx-orion-bridge` with the arguments after the program/subcommand name.
pub fn run<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    #[cfg(target_os = "linux")]
    {
        let mut iter = args.into_iter().map(Into::into);
        linux_main::run(&mut iter)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = args;
        eprintln!("styx-orion-bridge: only supported on Linux");
        ExitCode::FAILURE
    }
}
