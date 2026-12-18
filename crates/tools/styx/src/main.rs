//! Multicall `styx` binary: dispatches `styx-service`, `styx-orion-bridge`, and `styx-record`
//! by `argv[0]` basename (for symlinked/hardlinked invocations) or explicit subcommand fallback.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::ExitCode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Applet {
    Service,
    OrionBridge,
    Record,
}

impl Applet {
    fn from_argv0(arg0: &OsStr) -> Option<Self> {
        let base = Path::new(arg0).file_name()?.to_str()?;
        let stem = base.strip_suffix(".exe").unwrap_or(base);
        match stem {
            "styx-service" => Some(Self::Service),
            "styx-orion-bridge" => Some(Self::OrionBridge),
            "styx-record" => Some(Self::Record),
            _ => None,
        }
    }

    fn from_subcommand(sub: &str) -> Option<Self> {
        match sub {
            "styx-service" | "service" => Some(Self::Service),
            "styx-orion-bridge" | "orion-bridge" => Some(Self::OrionBridge),
            "styx-record" | "record" => Some(Self::Record),
            _ => None,
        }
    }

    #[inline(never)]
    fn run(self, args: &mut dyn Iterator<Item = OsString>) -> ExitCode {
        match self {
            Self::Service => styx_service::cli::run(args),
            Self::OrionBridge => styx_orion::bridge_cli::run(args),
            Self::Record => styx_record::cli::run(args),
        }
    }
}

fn usage() {
    eprintln!(
        "usage: styx <styx-service | styx-orion-bridge | styx-record> [ARGS...]\n\
         aliases: service, orion-bridge, record (or invoke via symlinked argv[0])"
    );
}

fn dispatch<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut iter = args.into_iter().map(Into::into);
    if let Some(arg0) = iter.next()
        && let Some(applet) = Applet::from_argv0(&arg0)
    {
        return applet.run(&mut iter);
    }

    let Some(sub) = iter.next() else {
        usage();
        return ExitCode::from(2);
    };
    let Some(sub_str) = sub.to_str() else {
        eprintln!("styx: non-UTF-8 subcommand");
        usage();
        return ExitCode::from(2);
    };
    match sub_str {
        "-h" | "--help" | "help" => {
            usage();
            ExitCode::SUCCESS
        }
        other => match Applet::from_subcommand(other) {
            Some(applet) => applet.run(&mut iter),
            None => {
                eprintln!("styx: unknown applet {other:?}");
                usage();
                ExitCode::from(2)
            }
        },
    }
}

fn main() -> ExitCode {
    dispatch(std::env::args_os())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv0_basename_matches_applet_names() {
        assert_eq!(
            Applet::from_argv0(OsStr::new("styx-service")),
            Some(Applet::Service)
        );
        assert_eq!(
            Applet::from_argv0(OsStr::new("/usr/local/bin/styx-orion-bridge")),
            Some(Applet::OrionBridge)
        );
        assert_eq!(
            Applet::from_argv0(OsStr::new("./styx-record")),
            Some(Applet::Record)
        );
        assert_eq!(Applet::from_argv0(OsStr::new("styx")), None);
        assert_eq!(Applet::from_argv0(OsStr::new("/usr/bin/service")), None);
    }

    #[test]
    fn subcommand_matches_full_names_and_aliases() {
        assert_eq!(
            Applet::from_subcommand("styx-service"),
            Some(Applet::Service)
        );
        assert_eq!(Applet::from_subcommand("service"), Some(Applet::Service));
        assert_eq!(
            Applet::from_subcommand("styx-orion-bridge"),
            Some(Applet::OrionBridge)
        );
        assert_eq!(
            Applet::from_subcommand("orion-bridge"),
            Some(Applet::OrionBridge)
        );
        assert_eq!(Applet::from_subcommand("styx-record"), Some(Applet::Record));
        assert_eq!(Applet::from_subcommand("record"), Some(Applet::Record));
        assert_eq!(Applet::from_subcommand("unknown"), None);
    }
}
