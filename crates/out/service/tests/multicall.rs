//! Integration tests for `argv[0]` multicall dispatch in `styx-service`.

#![cfg(all(unix, feature = "multicall"))]

use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;

fn service_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_styx-service"))
}

#[test]
fn argv0_styx_record_symlink_dispatches_to_record_cli() {
    let dir = tempfile::tempdir().expect("tempdir");
    let link = dir.path().join("styx-record");
    symlink(service_bin(), &link).expect("symlink");

    let out = Command::new(&link).output().expect("run styx-record symlink");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("usage:\n  styx-record info"),
        "expected styx-record usage, got: {stderr}"
    );
}

#[test]
fn argv0_styx_service_runs_service_cli() {
    let out = Command::new(service_bin())
        .output()
        .expect("run styx-service");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("usage: styx-service CONFIG"),
        "expected styx-service usage, got: {stderr}"
    );
}
