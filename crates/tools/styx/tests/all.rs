//! End-to-end dispatch tests for the multicall `styx` binary (argv[0] symlinks & subcommands).

use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;

fn styx_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_styx"))
}

#[test]
fn subcommand_dispatch_help_and_usage_work() {
    let bin = styx_bin();

    let help = Command::new(&bin).arg("--help").output().expect("run styx");
    assert!(help.status.success(), "{help:?}");
    let stderr = String::from_utf8_lossy(&help.stderr);
    assert!(stderr.contains("styx-service"), "{stderr}");
    assert!(stderr.contains("styx-orion-bridge"), "{stderr}");
    assert!(stderr.contains("styx-record"), "{stderr}");

    let bridge_help = Command::new(&bin)
        .args(["orion-bridge", "--help"])
        .output()
        .expect("run styx orion-bridge --help");
    assert!(bridge_help.status.success(), "{bridge_help:?}");
    assert!(
        String::from_utf8_lossy(&bridge_help.stderr).contains("usage: styx-orion-bridge"),
        "{bridge_help:?}"
    );

    let svc_usage = Command::new(&bin)
        .arg("styx-service")
        .output()
        .expect("run styx styx-service");
    assert_eq!(svc_usage.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&svc_usage.stderr).contains("usage: styx-service CONFIG"),
        "{svc_usage:?}"
    );

    let rec_usage = Command::new(&bin)
        .arg("record")
        .output()
        .expect("run styx record");
    assert_eq!(rec_usage.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&rec_usage.stderr).contains("usage:\n  styx-record info"),
        "{rec_usage:?}"
    );

    let unknown = Command::new(&bin)
        .arg("bogus")
        .output()
        .expect("run styx bogus");
    assert_eq!(unknown.status.code(), Some(2));
}

#[test]
fn argv0_symlink_dispatch_matches_standalone_binaries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = styx_bin();

    for (name, expected_usage) in [
        ("styx-service", "usage: styx-service CONFIG"),
        ("styx-record", "usage:\n  styx-record info"),
    ] {
        let link = dir.path().join(name);
        symlink(&bin, &link).expect("symlink");
        let out = Command::new(&link).output().expect("run symlink");
        assert_eq!(out.status.code(), Some(2), "{name}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected_usage), "{name}: {stderr}");
    }

    let bridge_link = dir.path().join("styx-orion-bridge");
    symlink(&bin, &bridge_link).expect("symlink");
    let out = Command::new(&bridge_link)
        .arg("--help")
        .output()
        .expect("run bridge symlink");
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("usage: styx-orion-bridge"),
        "{out:?}"
    );
}
