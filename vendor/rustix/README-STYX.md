# Styx: this is rustix 1.1.6 with one patch

**What.** rustix 1.1.6 from crates.io, sha256 `e5e76742…bfd858aa` (the checksum Cargo.lock had), with
`fs::sync_file_range` and `fs::SyncFileRangeFlags` added. Styx's workspace takes it through
`[patch.crates-io]` in the top `Cargo.toml`. Everything else is the release as published, its licenses
included (Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT). Its own `Cargo.lock` and `Cargo.toml.orig`
are left out: the workspace's lock is the one used. The crate's `README.md` is upstream's, unchanged; this
file is Styx's note.

**Why.** styx-record's queued recorder paces its write-back with `sync_file_range(2)`
(`SyncMode::SyncRange`, RECORD-SYNC-RANGE in TODO.md). The crate forbids unsafe code, so it needs a safe
binding. rustix 1.1.6, the newest release, has none, and neither has nix.

**The change.** `src/` is 1.1.6 with the source half of upstream PR bytecodealliance/rustix#1718 applied,
unchanged. That PR is open, by its own author, and GitHub reports it mergeable. Its head is `8b5b932a` and
its base is `main` at `a1c13cc1`. The files it touches:
- `src/fs/sync_file_range.rs` (new): `sync_file_range(fd, offset, nbytes, flags)`.
- `src/fs/mod.rs`: the module and its export, under `linux_kernel`.
- `src/backend/linux_raw/fs/{syscalls,types}.rs`, `conv.rs`: the raw syscall and the flags.
  - `sync_file_range2` on arm and powerpc, with flags first.
  - Padded on mips.
  - Split 64-bit halves on the other 32-bit targets.
  - Plain on 64-bit targets.
  - The halves use the same `hi`/`lo` order as the crate's `fallocate` and `fadvise64_64`.
- `src/backend/libc/fs/{syscalls,types}.rs`: libc's `sync_file_range` on glibc and musl. On Android it
  is a weak symbol, since bionic has the call from API 26.

`upstream/sync_file_range.patch` is the PR's whole diff as GitHub serves it, tests included, and
`upstream/PR.md` says what could be sent. The PR's tests are in `tests/fs/`, which the published package
leaves out, so Styx runs the same checks in `crates/tools/record/tests/sync_range.rs`.

**Checked here.** `cargo check -p styx-record` was run on these targets, with no warning from the patched
files:
- `x86_64-unknown-linux-gnu`
- `x86_64-unknown-linux-musl`
- `aarch64-unknown-linux-gnu`
- `armv7-unknown-linux-gnueabihf`
- `riscv64gc-unknown-linux-gnu`
- the libc backend (`--cfg rustix_use_libc`) on x86_64.

The calls themselves run in styx-record's tests on x86_64 Linux.

**Drop it** when a rustix release has `fs::sync_file_range`. To do that, remove `vendor/rustix` and the
`[patch.crates-io]` entry, then raise styx-record's rustix requirement to that release.
