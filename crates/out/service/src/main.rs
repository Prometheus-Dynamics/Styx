//! `styx-service CONFIG`: runs the camera service with the config file at CONFIG until it gets
//! SIGTERM or SIGINT (the systemd unit stops it with SIGTERM). Then every camera is stopped through
//! the Lemnos contract (its sensor and receiver), its sockets are removed, and the process exits.
//! A SIGKILL cannot be caught; the next start stops a sensor a previous owner left started.
//!
//! With the `multicall` feature enabled (default), invoking the binary with `argv[0]` basename
//! `styx-record` dispatches to `styx-record`'s CLI entry point instead.

#[cfg(feature = "multicall")]
fn is_record_argv0(arg0: &std::ffi::OsStr) -> bool {
    let Some(base) = std::path::Path::new(arg0)
        .file_name()
        .and_then(|s| s.to_str())
    else {
        return false;
    };
    base.strip_suffix(".exe").unwrap_or(base) == "styx-record"
}

fn main() -> std::process::ExitCode {
    #[cfg(feature = "multicall")]
    {
        let mut args = std::env::args_os();
        if let Some(arg0) = args.next()
            && is_record_argv0(&arg0)
        {
            return styx_record::cli::run(args);
        }
        return styx_service::cli::run(args);
    }
    #[cfg(not(feature = "multicall"))]
    {
        styx_service::cli::run(std::env::args_os().skip(1))
    }
}

#[cfg(all(test, feature = "multicall"))]
mod tests {
    use std::ffi::OsStr;

    use super::is_record_argv0;

    #[test]
    fn argv0_basename_matches_styx_record() {
        assert!(is_record_argv0(OsStr::new("styx-record")));
        assert!(is_record_argv0(OsStr::new("/usr/bin/styx-record")));
        assert!(is_record_argv0(OsStr::new("./styx-record")));
        assert!(is_record_argv0(OsStr::new("styx-record.exe")));
        assert!(!is_record_argv0(OsStr::new("styx-service")));
        assert!(!is_record_argv0(OsStr::new("/usr/bin/styx-service")));
        assert!(!is_record_argv0(OsStr::new("styx-record-extra")));
        assert!(!is_record_argv0(OsStr::new("")));
    }
}
