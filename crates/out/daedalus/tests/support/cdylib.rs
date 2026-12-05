//! Where cargo put a workspace plugin library (`lib<stem>.so`) that a test loads from a file.
//!
//! A test that links a package's `rlib` has cargo build the package's `cdylib` with it, but a test
//! run does not copy that library beside the test. Where it is depends on cargo's build layout:
//!
//! - one folder per build unit (cargo 1.100): the test is
//!   `<profile>/build/<its package>/<hash>/out/<test>`, the library
//!   `<profile>/build/<the library's package>/<another hash>/out/lib<stem>.so`;
//! - the layout before it: both in `<profile>/deps`.
//!
//! A `cargo build` of the library also copies it to `<profile>`.
//!
//! One target folder can hold more than one build of a library (other features give another
//! hash), and nothing a test can read says which one it was linked with. The newest file is
//! taken. That is wrong only when another build of the same library was made after this test's
//! own and the test then runs with nothing to rebuild; a caller's failure names the path taken.
#![allow(dead_code)]

use std::path::PathBuf;
use std::time::SystemTime;

/// The newest `lib<stem>.so` cargo built in this test's target folder, or `None` when there is
/// none. `stem` is the library's crate name (`styx_daedalus_fixture`); its package is the same
/// name with `-` for `_`.
pub fn find(stem: &str) -> Option<PathBuf> {
    let file = format!(
        "{}{stem}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let package = stem.replace('_', "-");
    let exe = std::env::current_exe().ok()?;
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    let mut offer = |path: PathBuf| {
        let Ok(time) = path.metadata().and_then(|m| m.modified()) else {
            return;
        };
        if newest.as_ref().is_none_or(|(at, _)| time > *at) {
            newest = Some((time, path));
        }
    };
    // From the test up to `<profile>`: `out`, `<hash>`, `<package>`, `build`, `<profile>` in the
    // layout with a folder per unit; `deps`, `<profile>` before it.
    for dir in exe.ancestors().skip(1).take(5) {
        offer(dir.join(&file));
        offer(dir.join("deps").join(&file));
        let Ok(units) = std::fs::read_dir(dir.join("build").join(&package)) else {
            continue;
        };
        for unit in units.flatten() {
            offer(unit.path().join("out").join(&file));
        }
    }
    newest.map(|(_, path)| path)
}
