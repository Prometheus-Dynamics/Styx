//! `styx-service CONFIG`: runs the camera service with the config file at CONFIG until it gets
//! SIGTERM or SIGINT (the systemd unit stops it with SIGTERM). Then every camera is stopped through
//! the Lemnos contract (its sensor and receiver), its sockets are removed, and the process exits.
//! A SIGKILL cannot be caught; the next start stops a sensor a previous owner left started.

fn main() -> std::process::ExitCode {
    styx_service::cli::run(std::env::args_os().skip(1))
}
