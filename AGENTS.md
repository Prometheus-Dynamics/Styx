# Working on Styx `dev`

`dev` is the live line of Styx: a native-first media system, with libcamera, V4L2 and FFmpeg kept
for coverage. Read [`docs/design.md`](docs/design.md) first, then the user guide in
[`docs/guide/`](docs/guide/README.md).

The native-first rebuild was made on a `next` branch and moved to `dev` on 2026-12-07; the older
library is `dev`'s history before that. `dev` is judged by what it does and what the product
needs, never by parity with the older library.

## If you are picking this up

1. Read [`docs/design.md`](docs/design.md).
2. Read [`TODO.md`](TODO.md): what is open, and what each open row waits on.
3. The briefs in `docs/prs/` are the record of how each part of sections A to H was built: what
   it needed, what it created and what proved it. `python3 scripts/pr-status.py` lists them.

## Working a change

- Work lands on `dev` directly: `git push origin HEAD:dev`, a fast-forward, no force. Something
  needed from another repository goes through the coordinator.
- Read Lemnos, Daedalus and Orion at the commits locked in the root `Cargo.toml`. Lemnos
  `docs/design.md` (Cameras, The frame stream) and its `contracts/camera-*` set the native path's
  order and types. Daedalus `docs/foreign-values.md` says how a value another library owns becomes
  a graph value: in one build an `Owner::Typed` `Arc`, and otherwise a `ForeignHandle`
  (`foreign_interface!`, `provide_foreign!`, `ForeignHandle::view`). Daedalus `docs/plugins.md`
  says what crosses a plugin boundary: plain data of 16 bytes or less in place, bytes by handle,
  anything else as its wire form. Orion `docs/design.md` (topics, buffers) says how a ring becomes
  a topic.
- Moving a lock (a Lemnos, Daedalus or Orion revision in the root `Cargo.toml`) is its own commit,
  on the coordinator's word: Styx and Orion must pin one Lemnos revision, or the shared-ring
  crates are two different crates. `Cargo.lock` is committed and builds use `--locked`: a change
  to a manifest commits the lock change `cargo update --workspace` makes.
- Add a crate by creating its directory under `crates/<folder>/`. Name it `styx-<directory>`.
- A crate with two or more integration-test files builds them as one binary: `tests/all.rs` has a
  module per file (`#[path = "x.rs"] mod x;`). A new `tests/x.rs` goes into `tests/all.rs`, or
  `scripts/test-layout.py files` fails it. A file that needs its process to itself stays its own
  `[[test]]`, with the reason beside it in `Cargo.toml`: its own `#[global_allocator]`, counts of
  the process (`/proc/self`, a shared device's counters), or a process-wide record or switch that
  other tests read or write. nextest gives each test a process, but `cargo test` runs a binary's
  tests as threads of one.
- A test that loads a workspace plugin library from its file finds it with
  `crates/out/daedalus/tests/support/cdylib.rs`. Cargo 1.100 keeps a folder per build unit
  (`<profile>/build/<package>/<hash>/out`), so a library is not beside the test that loads it.

## Checking a change

- A local pass is enough to land. GitHub CI is not waited on; it matters for a release.
- Run what the change touches, and no more: `scripts/check.sh` (the crates that differ from
  `origin/dev`, or the crates named), or `cargo nextest run -p <crate>` for a test-only change.
  No all-lanes run and no emulated-architecture run unless the change is to that architecture.
  A docs-only or licence-only commit costs no run. `scripts/gate.sh` is the full gate
  ([`docs/gate.md`](docs/gate.md)); say so before starting a long run.
- A red is read and given a named cause. Never rerun it unchanged in hope.
- Tests wait on state, not on the clock.
- One tree, one warm build folder. All edits, builds, commits and the push to `dev` happen in
  `/mnt/nvme-wd/agy/wt/styx`; make no other worktree or clone. Cargo keys every workspace crate's
  build on the tree's absolute path, so another path compiles the whole workspace.
- Every build and test goes through `/mnt/nvme-wd/coordinator/bin/run.sh styx <command>`, run
  from inside the tree: the build folder `/mnt/nvme-wd/agy/target/styx`, 6 jobs, the lowest CPU
  and disk priority, temp files off `/tmp`. Narrow runs (`-p <crate>`), one build at a time.
- Nothing big on the hard disk (`/run/media/...`), in `/tmp` (it is RAM) or under `~/.cache`.
- A fail-before proof that edits a file and restores it leaves a new file time, and cargo then
  rebuilds everything downstream of that file. Don't put the old time back (`touch -r`): cargo
  judges a build current by file times, and would keep the build of the edited file. Take the
  rebuild.

## Where the lines stand

Checked against the code on 2026-12-04. Read the code before relying on any line here; fix this
section when it goes stale.

- Toolchain 1.100.1 (`rust-toolchain.toml`). Pins: Lemnos `79ad3f3c`, Daedalus `e2c0a8fb`, Orion
  `8b48714b`. Orion and Daedalus take the shm crates from Lemnos `79ad3f3c`, and every Lemnos crate
  is pinned at that one rev (`scripts/one-shm.py`).
- Frame metadata is wire v3 (`crates/core/controls/src/meta.rs`, `WIRE_VERSION = 3`; the C header
  `STYX_METADATA_BYTES` is 418). Each frame carries hop stamps (`FrameHops`, `Hop::Exposure`,
  `Sensor`, `Dequeued`, `IspDone`, `Queued`), `CLOCK_MONOTONIC` ns, 0 when absent. Only this
  layout reads. Nothing is released: a format changes in place, with no version bump and no reader
  kept for an old layout, until the first release.
- Frame time: a native camera whose tuning has `[timing]` (shutter, `exposure_end_lines`,
  `stamp_delay_ns`) stamps each frame at its exposure's middle: the lease's time,
  `sensor_timestamp_ns` and `Hop::Exposure`; `Hop::Sensor` keeps the receiver's frame-start stamp
  and `FrameMetadata::exposure_offset_ns` is the step (`styx-native-controls` `ExposureTiming`).
  Without `[timing]`, and on V4L2 and libcamera, the frame time is the backend's stamp. The
  OV9782/OV9282 fixed parts are 0 until a board run measures them.
- An ISP's outputs: `isp0` and `isp1` frames of one ISP job carry the same entry id (the raw
  frame's), so a consumer pairs them by id. The service publishes output 1 before output 0. Output
  1 on the PiSP back end is a hardware 2x2 box; a CPU-made frame says so in its MadeBy byte (Soft).
  Two cameras on one PiSP back end take turns through `styx-service`'s `be_hub`.
- Simulated hardware is Lemnos's: tests run on `lemnos-camera-sim` (real drivers over simulated
  hardware). Styx defines no simulated sensor, receiver, ISP, codec or scaler driver, and
  `scripts/gate.sh` refuses one.
- `vendor/`: third-party crates carried with a patch through `[patch.crates-io]`, outside the
  workspace (`exclude`). Each has a `README-STYX.md` (what, why, when to drop) and `upstream/`.
  Now: rustix 1.1.6 + `sync_file_range` (bytecodealliance/rustix#1718). Vendored code keeps its
  own licence.
- Sliced delivery: `Frames::with_starts` hands a frame out at its start (`Event::Started`), on
  Lemnos's frame-starts part and its `FrameStream::next_or_start` wait. The lease's
  `FrameLease::progress` gives the rows final so far and ends complete when the frame comes,
  failed when it is abandoned; `wait` / `wait_complete` / `wait_rows` sleep without polling.
- `ErasedLease` (`FrameLease::erase`, `downcast`): a share of a frame with its metadata type
  erased, for one build only: linked hosts and in-binary fixed-type ports. Plugins use a
  foreign-value handle or the C API. Not on no-CAS targets.
- `StyxFrame` (styx-daedalus) is a Daedalus foreign handle, interface `styx:frame` v2
  (`FrameInterface`: `entry`, `buffer`, `bytes`, `meta` over `repr(C)` records pinned in
  `tests/foreign.rs`; a record change bumps `FRAME_VERSION`). A frame with a companion output also
  carries `styx:frame_second` v1 (`StyxFrame::second()`). It owns an `ErasedLease` and, for a ring
  frame, the ring's hold. No allocation per frame in steady state. In graphs it is
  `Owner::Foreign`: its handle is a set of `styx:frame`, `daedalus:dmabuf`, `daedalus:bytes`,
  `styx:frame_second` and `styx:frame_tone` v1 (the transfer, and for a ring frame the tone curve
  it was made with: `StyxFrame::transfer`, `tone`, `tone_seq`).
  It is never copied to cross a graph or plugin boundary. styx-daedalus's features: `daedalus`
  (CPU values only), `wgpu`, `ring`, `plugin`, `orion`.
- Loaded plugins: `crates/out/daedalus-source` builds `libstyx_daedalus_source.so`, the plugin
  `daedalusd` loads to read a camera's frame socket (`styx.source`, `styx.second`).
  `crates/out/daedalus-fixture` is the test plugin that proves a host's frame crosses a plugin's
  nodes in place.
- Orion: `styx-orion` advertises a ring as a topic (feature `orion`) and mirrors the service's
  cameras, controls, modes, ISP outputs, preview settings and recording as `styx.*` resources,
  topics and actions (feature `control`, binary `styx-orion-bridge`).
- Preview: `[camera.<id>.preview]` (styx-service feature `preview`) publishes small JPEGs of one
  processed output as an Orion topic, up to 120 fps, changed live with `set_preview`. Nothing is
  encoded while the topic has no subscriber.
- Microcontrollers: `styx-simd`'s `mcu` and `isp` modules hold `no_std` kernels for small boards
  (packed YUV and RGB565 conversion, downscaling, statistics, drawing), and `styx-wire` carries a
  frame in chunks over a byte link to a `FramePool` on the other side. `styx-wire` copies pixels
  by design, for boards with no shared memory, and counts the copy. The firmware that uses them
  lives in HeliOS `boards/`.

## Rules

- Native first, coverage second. A camera with a native chain runs native; otherwise libcamera;
  otherwise V4L2. One backend owns a camera at a time, and the choice is logged with its reason.
- Every backend gives the same `FrameLease`, controls and metadata.
- Movers don't know what they move. Lemnos, Orion and Daedalus carry opaque bytes with an id, a
  time and a memory location. Never ask them for a frame type, a frame route or a frame special case.
- Hardware facts are Lemnos's: V4L2 bindings, ISP layouts and tiling, hotplug, the shared ring.
  Use its library crates; don't write a second copy in Styx.
- Frame times are `CLOCK_MONOTONIC` nanoseconds.
- No library needs another to work. Orion, Daedalus, libcamera and FFmpeg are optional features.
  Default features build and run without any of them.
- Steady-state paths allocate nothing and copy nothing they don't have to. Count copies where they
  happen.
- Board, product and camera-module names in code are allowed. What is not wanted is solving
  something for one named product when the general thing could be built. Prefer names out of
  code: tuning and chip facts are data. Tuning files ship with Styx's install; a board build may
  add one. The layers under every backend (`crates/core`, `algo`, `isp`, `codec`) name none, and
  `scripts/gate.sh` checks that.
- 3A, tuning and ISP job contents are Styx's. Talking to hardware is Lemnos's on the native path.
  Don't put register access, I2C or ioctls for native hardware in Styx.
- User interfaces are Atlas's and firmware is HeliOS's. Styx gives them frames, previews, controls
  and kernels; serving a browser is the application's job.
- Failure rule: never give up, backoff capped at 5 to 10 s, no default auto-off, an easy manual off,
  auto-off only as a configured policy, backoff state visible. A camera that drops comes back.
- `unsafe` only in SIMD kernels, buffer mapping, the libcamera and FFmpeg bindings, the C API and
  plugin boundaries, with a `SAFETY` comment on each block.
- Boards you can't reach are marked `untested on board`. Don't hold work back for one.
- Timings count only when measured on the board named.
- Never claim something works without having run it. Report failures with their output.
- Never push tags. Never force-push `dev`. Releases, tags and
  version bumps are the user's.
- Don't estimate how long anything will take. Describe size by scope and risk.
- Nothing you rely on lives only in a build folder: tooling, board steps and evidence are
  committed.
- Licence: GPL-2.0-or-later (`LICENSE`). Third-party and vendored code keeps its own licence and
  notice.

## Board runs

Board runs happen only when the coordinator gives a board slot. Boards are flashed only through
Atlas. On the Raze, take `/run/lock/raze-gpu.lock` and `/run/lock/board-gpu.lock` (with `flock`)
for the run. Never stop or restart `lemnosd`, never reboot the board, and write nothing on it
outside `/run`. No PiSP back-end tests beside a live HeliOS: its jobs share the hardware. Results
go in `testing/board-runs/` and [`docs/guide/board-runs.md`](docs/guide/board-runs.md).
