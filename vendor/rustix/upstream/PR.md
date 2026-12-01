# Upstream: the PR already exists (nothing to open)

Posting anything on GitHub is the user's call, because it posts outside Prometheus-Dynamics. Nothing has
been sent.

- **Repository:** https://github.com/bytecodealliance/rustix
- **The PR:** bytecodealliance/rustix#1718, "Add `fs::sync_file_range`".
  - It is open, and was opened 2026-10-26.
  - GitHub reports it mergeable.
  - Head `8b5b932aba81d9d2869517fe63a1b9167daf5289`, base `main` at `a1c13cc1`.
- **What Styx carries:** `sync_file_range.patch` beside this file is the PR's whole diff. `vendor/rustix/src`
  is 1.1.6 with its `src/` half applied unchanged; one hunk lands 23 lines lower than on `main`.
- **Not opened:** a second PR. It would duplicate #1718.

If the user wants to help the PR along, below is a comment that could be posted on #1718. It only reports
a user and what was checked, and asks for nothing new.

---

We carry this PR's `src/` change on top of 1.1.6 for a recorder that paces write-back of a file it
appends to: start write-out of the window just written (`WRITE`), wait for the window before it
(`WAIT_BEFORE | WRITE | WAIT_AFTER`), then `fadvise(DONTNEED)` that one. It replaces an `fdatasync`
every few MiB, which made the writer wait on pages that had only just been queued.

On 1.1.6 the change applies cleanly, and `cargo check` passes on:
- x86_64 gnu and musl;
- aarch64 gnu;
- armv7 gnueabihf;
- riscv64gc gnu;
- the libc backend on x86_64.

The PR's two tests pass on x86_64 Linux (btrfs). It would be good to see this in a release.
