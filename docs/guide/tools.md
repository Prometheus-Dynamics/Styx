# Tools: `styx` multicall, measuring, recording, previews, calibration, counters

## `styx`: multicall service & tool binary

The `styx` binary (`crates/tools/styx`) bundles `styx-service`, `styx-orion-bridge`, and `styx-record` into a single executable to share common Rust dependencies on disk:

```bash
# Direct subcommand (or short alias)
styx styx-service [ARGS...]       # alias: styx service ...
styx styx-orion-bridge [ARGS...]  # alias: styx orion-bridge ...
styx styx-record [ARGS...]        # alias: styx record ...

# Symlink / hardlink argv[0] dispatch (no subcommand needed)
ln -s styx styx-service && ./styx-service [ARGS...]
ln -s styx styx-orion-bridge && ./styx-orion-bridge [ARGS...]
ln -s styx styx-record && ./styx-record [ARGS...]
```

Build standalone service and tool binaries (including `styx`) with `--profile service` (`inherits = "release"`, `panic = "abort"` in `Cargo.toml`) to shed unwind tables while keeping `panic = "unwind"` in `[profile.release]` for `styx-capi`:
- Measured `--profile service` vs `--release` savings: `styx-service` `3,068,096` B -> `2,730,704` B (`-11.0%`), `styx-tune` `1,305,392` B -> `1,169,944` B (`-10.4%`), `styx-orion-bridge` (`control`) `1,197,632` B -> `1,122,336` B (`-6.3%` after Round 2 feature cuts), and `styx-record` `520,824` B -> `500,976` B (`-3.8%`).

## `styx-measure`: what a reader gets

The board-side reader of a camera's frame socket. Every figure comes from the board's own clocks
and counters, and a figure the board does not report is `null`.

```
styx-measure read --socket <camera frame socket> (--frames N | --seconds S)
                  [--control <service control socket>] [--service-pid PID]
                  [--asked-fps FPS] [--soft-isp <FOURCC>[:WxH]] [--isp-variant <name>]
                  [--decode zune|turbojpeg]
                  [--report <file.json>] [--trace <file.csv>]
                  [--trace-frames N] [--roi x,y,w,h] [--start newest|next-new] [--hold N | --keep N | --stall-after N]
styx-measure status --control <service control socket>
styx-measure sync --socket <camera> --socket <another> [--socket ...] --seconds S [--csv <file.csv>]
styx-measure grid --socket <camera> --period-ns P --seconds S [--settle S]
                  [--lock on|off --control <control socket> --camera <id>] [--csv <file.csv>]
styx-measure decode <JPEG files or folders...> [--decoder zune|turbojpeg] [--rounds N]
styx-measure --help | -h | help
```

`read` attaches as a reader in its own process and measures:

- **Frames and loss:** frames delivered, gaps, duplicates, order, and the frames the ring skipped
  for it.
- **Rate:** requested, achieved by the backend and in the metadata, and measured by the service
  and by the reader, with the reason when they differ.
- **Latency:** capture to reader (min, median, p99, max), and the same per maker of the frame
  (camera, PiSP, soft ISP).
- **Keeping up:** the longest time from one frame's capture to the reader having the next.
- **Copies:** copies per site, with the bytes read and written.
- **Cost:** the reader's CPU per frame, and both processes' memory.

`--asked-fps` overrides the rate the camera was asked for (for example `120.00`; without it, the requested rate is read from the service status). `--soft-isp` runs the software ISP in the reader, and `--isp-variant` selects equivalent software-ISP row paths (`current`, `legacy`, or a comma-separated list such as `current,-direct-u8`). `--decode` decodes each `MJPG` frame into RGB24 using `zune` or `turbojpeg`. `decode` benchmarks standalone JPEG file(s) or a folder (`.jpg`/`.jpeg` in name order) across `--rounds` (default `10`) using `--decoder zune|turbojpeg` (default `zune`) without a camera. `--hold`, `--keep` and `--stall-after` make `read` hold frames, to check the producer's reserve rule from outside. A processed socket (`isp0`, `isp1`) finds its camera's status line by itself. The read loop allocates nothing per frame. Pass `-h` / `--help` / `help` to print the built-in usage summary.

`--trace` writes the first frames one by one: `id,capture_ns,reader_ns,sensor_ns,exposure_us,
roi_mean_milli`. `capture_ns` is the frame's time, which is its exposure's middle on a native camera
with `[timing]` in its tuning. `sensor_ns` is the receiver's stamp. `--roi` adds the mean byte of a
region of plane 0 (bytes across, rows down), for the light-step proof in
`testing/exposure-middle/`.

`status` prints the service's `list` answer as it is.

`sync` pairs each frame of the first camera with the nearest frame of each other camera within
half a period. `grid` measures distance to the nearest whole multiple of the period in shared
time. With `--lock on` it sends `phase <id> shared <period_ns>` so the service follows clock
adjustments during the run. The lock stays on until disabled. A successful request confirms
acceptance. Check the measured error and the service's phase status for convergence.

Both tools use the published frame times. Check the counts before interpreting offsets as
exposure alignment. `mid_exposure` counts matching exposure stamps. `sensor_stamp` counts
receiver times without an exposure stamp. For a native camera, check the selected tuning
file on the installation for `[timing]`, especially after a service-only update. Without
timing facts the receiver stamp remains the frame time. `unstamped` means neither hop was
present, `stamp_mismatch` means the expected hop disagreed with the frame time, and
`metadata_refused` means missing or unreadable metadata.

## Recording and replay: `styx-record`

- **`Recorder`:** writes `styxrec`. That is a checksummed header (device, backend, format, buffer
  size), then one record per frame: identity, timestamp, format, planes and metadata, checksummed,
  followed by the frame's bytes as the producer wrote them.
- **Data channels**: streams of timestamped samples recorded beside the
  frames, such as an IMU, a pose or a message from another process. Styx reads no sensors; the
  consumer that has the data writes it.
  - `Recorder::declare(ChannelSpec)` declares a channel once and returns its `ChannelId`. The
    spec has a name, the samples' encoding, and a schema (name, encoding, bytes), as MCAP
    names them, plus the producer's clock. Both clocks are read when it is declared and kept.
  - `Recorder::sample(id, timestamp_ns, bytes)` writes one sample (at most 1 MiB, CRC over its
    head and bytes). `Recorder::sample_batch(id, iter)` writes several of one channel in one
    call. Neither allocates.
  - Every timestamp in a recording is `CLOCK_MONOTONIC` ns. A producer on `CLOCK_BOOTTIME`
    converts with `ClockPair::now()` and `monotonic_from_boottime` (or the free function of
    that name, which reads the pair each call).
  - Write records as they arrive. Replay sorts them.
  - `Recorder` writes on the caller's thread: when the kernel holds a write, the caller waits
    (Raze #2 `/data`, proof 2: one `record` blocked 2195 ms, 11.7% of frames dropped upstream).
    A recorder on a camera's thread is the `QueuedRecorder`.
- **`QueuedRecorder`** (format version 3): the same records, written behind the caller. It takes
  a `WriteBehind` and a file (`create`) or any `Sink` (`with_sink`; a test's sink can stall).
  - A bounded queue in bytes (`queue_bytes`, in `chunk_bytes` chunks, allocated once) and a
    writer thread. `record`, `record_frame`, `sample` and `sample_batch` copy the record into
    the queue and return `Queued::Taken`, or `Queued::Dropped` when it has no room; they never
    wait for the disk and allocate nothing. A frame is copied out of its lease, so the camera's
    buffer goes back at once (holding leases instead would need a pool buffer per frame of the
    stall: 264 at 120 fps through 2.2 s).
  - Size the queue to the data rate times the longest stall to ride through. The library's
    default is 64 MiB; a recording program takes `WriteBehind::for_this_machine()`, the
    smaller of 256 MiB and an eighth of `MemTotal` (a 2 GB CM5 gets 237 MiB), and logs the
    rule it printed. Both are knobs.
  - Frames drop first: they may fill the queue only to `sample_reserve_bytes` short of full
    (an eighth by default), which samples may use. The header, the end marker, channel
    declarations (with their clocks) and gap records never drop: a declaration waits for room.
  - Each drop is counted in `stats()` and in the recording: one gap record (tag 4) before the
    next record that fits, with the frames dropped (count, bytes, first and last id and time)
    and each channel's samples dropped. The file stays whole: records go in complete or not at
    all. `Replay` hands a gap out as `Item::Gap` before the frame after it, and sums them in
    `recorder_dropped()` and `recorder_dropped_samples_of(channel)`; `styx-record info` prints
    them.
  - Write-behind: `SyncMode::Fdatasync { every_bytes }` (8 MiB by default) syncs on the writer
    thread and drops the synced pages from the cache, so the kernel's dirty pages stay near
    that size instead of piling up into one long flush. `SyncMode::SyncRange { every_bytes }`
    paces it with `sync_file_range(2)` instead (`FileSink` on Linux).
    - At the end of each window, the writer starts that window's write-out without waiting.
    - It then waits only for the window before it, which has had a whole window's time to
      reach the disk, and drops that window from the cache.
    - There is one `fdatasync` at the end.
    - Dirty pages stay near two windows.
    - The recording is durable at the end, not at each window.
    - On Linux `FileSink::write_back` calls `libc::sync_file_range` directly.
    - It stays opt-in: on Raze #1 `/data` eMMC (ext4, 2026-12-03), `Fdatasync { every_bytes: 8 MiB }`
      matched `SyncRange` on throughput (`~55-60 MB/s`), `Dirty` cap (`7-9 MiB`), and caller
      `record()` latency (`MAX 0.66-0.73 ms`, 0 stalls), while beating `SyncRange` decisively on
      writer tails (`write_all` MAX `3.8-4.8 ms` vs `145.2-167.0 ms`; sync P90 `188.4-196.8 ms`
      vs `331.7-338.7 ms`, MAX `299.6-441.9 ms` vs `407.4-551.5 ms`) and giving per-window
      durability.
    `SyncMode::None` leaves writeback to the kernel.
  - Host, 1280x800 GREY at 120 fps with a 1 kHz channel, 10 s to NVMe (load 101 to 150, nice
    10; `channel_cost stream FILE 10 imu-batch plain|queued|queued-nosync`; `queued-range` is the
    sync_file_range pacing):

    | recorder | frames dropped | longest call | `Dirty` at most (system) |
    | --- | --- | --- | --- |
    | `Recorder` | 33 of 1200 | 98.3 ms | 1139 MiB |
    | queued, `fdatasync` every 8 MiB | 0 | 1.9 ms | 102 MiB (longest sync 82 ms) |
    | queued, no sync | 0 | 0.9 ms | 1169 MiB |

  - Raze #1 CM5 `/data` eMMC (ext4, 2026-12-03, `WriteBehind::for_this_machine()` = 248 MiB,
    `channel_cost stream /data/... 10|20 imu-batch plain|queued|queued-range`, 1280x800 GREY
    120 fps `~123 MB/s` against `~55-60 MB/s` sustained eMMC write bandwidth):

    | mode | frames written (queue drops) | `record()` AVG / P50 / P90 / P99 / MAX (ms) | `write_all()` AVG / P50 / P90 / P99 / MAX (ms) | `sync` / `write_back()` AVG / P50 / P90 / P99 / MAX (ms) | `Dirty` max |
    | --- | --- | --- | --- | --- | --- |
    | `queued` 10s #1 | 716/1200 (484) | 0.137 / 0.097 / 0.484 / 0.579 / 0.727 | 2.871 / 3.201 / 3.427 / 3.784 / 3.815 | 163.288 / 151.989 / 188.404 / 299.611 / 299.611 | 8 MiB |
    | `queued` 10s #2 | 683/1200 (517) | 0.135 / 0.090 / 0.487 / 0.577 / 0.698 | 2.994 / 3.378 / 3.670 / 3.883 / 3.913 | 167.604 / 151.481 / 191.089 / 383.698 / 383.698 | 7 MiB |
    | `queued` 20s | 1192/2400 (1208) | 0.089 / 0.002 / 0.190 / 0.547 / 0.659 | 2.749 / 3.192 / 3.510 / 3.787 / 4.782 | 168.968 / 157.039 / 196.751 / 353.357 / 441.881 | 9 MiB |
    | `queued-range` 10s #1 | 644/1200 (556) | 0.133 / 0.089 / 0.486 / 0.564 / 0.719 | 3.290 / 3.100 / 3.510 / 3.701 / 145.552 | 164.214 / 137.834 / 338.726 / 551.456 / 551.456 | 9 MiB |
    | `queued-range` 10s #2 | 688/1200 (512) | 0.135 / 0.094 / 0.483 / 0.580 / 0.699 | 3.361 / 3.115 / 3.482 / 3.782 / 145.202 | 158.953 / 137.988 / 337.798 / 501.669 / 501.669 | 8 MiB |
    | `queued-range` 20s | 1222/2400 (1178) | 0.091 / 0.077 / 0.264 / 0.539 / 0.728 | 3.019 / 3.069 / 3.539 / 3.718 / 167.011 | 156.400 / 141.063 / 331.661 / 399.656 / 407.435 | 7 MiB |
    | `plain` 10s | 834/1200 (366 upstream) | 6.862 / 0.809 / 23.843 / 31.724 / 363.462 (248 over interval) | — | — | 351 MiB |

  - A disk held 2.2 s at 120 fps of 20 KB frames through a 4 MiB queue (tests/queued.rs): the
    longest call 0.09 ms, 74 of 360 frames dropped, and the gaps name exactly those frames.
- **`Replay`:** hands a recording out as `FrameLease`s from its own pool, with the recorded
  identities, timestamps and metadata. It has a camera's shape: a pool, and `next_frame`.
  - `next_item` hands out frames and samples (`Item::Frame`, `Item::Sample`) in timestamp
    order, with one frame of lookahead, and where the recorder dropped records (`Item::Gap`).
    `Item` is `#[non_exhaustive]`. A sample at or before a frame's time comes before it.
  - A sample older than a frame already handed out is late: it comes out in file order,
    marked `late`, counted in `late_samples()`, never dropped.
  - The samples of a channel between frame n-1 and frame n are the ones that come out between
    them; the last of them is the nearest at or before frame n. The loop is in `next_item`'s
    documentation.
  - `channels()` / `channel_named` give the declarations. Those at the start of the file are
    read when it opens.
  - Only this build's version reads; any other is refused as `UnsupportedVersion(n)`. Nothing
    is released, so the layout changes in place until the first release.
  - Neither path allocates once warm (tests/steady_state.rs counts).
- **`export_mcap(&mut replay, out, ExportOptions)`:** writes a `styxrec` recording as MCAP for
  MCAP tools, in the Styx MCAP layout (`ros2` profile, CDR). Chunks are lz4 by default
  (`McapCompression::None` for none); each chunk has a message index, and the file has a summary
  (schemas, channels, statistics, chunk indexes) so readers can seek.
  - Frames: `/styx/frame_meta` (`styx/msg/FrameMeta`) and `/styx/image` (`sensor_msgs/msg/Image`,
    rows packed) or `/styx/image/compressed`, at the frame's timestamp.
  - Data channels: one MCAP channel each, with their encoding, schema and metadata, plus
    `styx.clock = CLOCK_MONOTONIC` (every log time) and `styx.source_clock` (the producer's
    clock). Each sample is a message at its time.
  - `/styx/clock`: one record per declaration, with the clocks it recorded.
  - Not carried: the frame's control values (the exposure and gains it was taken with are), row
    and plane padding, a frame id above `u32::MAX`, a sensor timestamp other than the frame's, a
    lux or colour temperature of exactly 0. `ExportStats::losses` counts the frames each of
    these applied to.
- **`import_mcap`:** converts MCAP recordings in the Styx layout to `styxrec`.
  - Every topic outside `/styx/` becomes a data channel: name, message encoding, schema and
    metadata; each message a sample at its log time.
  - A channel with metadata `clock = CLOCK_BOOTTIME` has its times moved to `CLOCK_MONOTONIC` by
    the `/styx/clock` records (the latest before each message; the first in the file before
    it). With none, the clocks are taken as equal and counted
    (`losses.boottime_assumed_equal`). A channel with `styx.clock` (an export) is already
    monotonic.
  - `/styx/clock` (`styx/msg/ClockSample`, CDR): encapsulation `00 01 00 00`, then `u64
    monotonic_ns`, `u64 boottime_ns`, `u64 realtime_ns`, `u32 read_spread_ns`.
  - `ImportStats::losses` counts what is not carried: attachments, metadata records other than
    `styx.recording`, data messages' sequences (those other than the channel's count 0, 1, 2,
    ..., which is what export writes) and differing publish times, pyramid messages, other
    `/styx/` topics, data messages over 1 MiB.
  - Import then export then import gives the same frames (rows packed) and the same channels
    and samples (tests/mcap_export.rs, read back by the `mcap` crate too).
  - It reads uncompressed chunks, and lz4 chunks with the `mcap-lz4` feature (on by default, a
    pure-Rust codec, which export also uses).
  - A zstd chunk is refused by name, and so is an lz4 chunk in a build without the feature.
  - A decompressed chunk must have the size it states (at most 256 MiB), and its CRC when it
    gives one.

### A recording served as a camera

With styx-service's `replay` feature, a recording is a camera of the service:

```toml
[camera.bench]
replay = "/data/bench.styxrec"
replay_repeat = true   # play on at the end; without it the end stops the camera
label = "replay: bench walk"   # optional, any camera: shown as `label` in `list` and styx.list
```

- No scan lists it and no backend owns it: its status line says `owner=replay`.
- Its frames come from memfd buffers the camera's socket shares, restamped from id 0 on
  `CLOCK_MONOTONIC` when it opens, and handed out at their recorded spacing. A repeat carries the
  ids and times on, one recorded interval after the last frame.
- Passes are numbered so a consumer can tell them apart: with `N` ids in one pass (a folder's
  images, or a recording's ids from its first frame to its last, its gaps included), pass `k` is
  ids `k·N + i`, `i` the frame's place in the pass. `id % N == 0` is the first frame of a pass, and
  `list` gives `N` as `replay_frames` (from the start for a folder, from the end of the first pass
  for a recording; `-` before). A frame skipped (every buffer held) leaves its id unused; a replay
  that catches up after a pause moves its times, never its ids
  (`a_repeating_replay_numbers_each_pass_from_a_multiple_of_its_ids_per_pass`).
- Controls and mode switches are refused, unless the camera declares a device (below). A file that
  cannot be read backs off like a failing camera, naming it.
- Without the feature, a config with `replay` is refused by name.
- With `replay-png` as well, `replay` may name a folder of PNG images: one frame each, in file-name
  order, at the camera's `fps_milli` (30 a second without it). `styx_record::PngFolder` (feature
  `png` of styx-record) decodes them straight into the frame buffers: grey images as `GREY`,
  colour ones (RGB, RGBA, palette) as `RGB3`, 8 bits a sample. The first image fixes the size; a
  later one of another size, or a colour image in a grey folder, fails naming the file.
- `replay` may name a folder of JPEG images (`.jpg`, `.jpeg`) with the `replay` feature alone: an
  MJPEG camera, as a USB camera in its MJPEG mode. Each image's bytes are one `MJPG` frame, in
  file-name order at `fps_milli`, nothing decoded (`styx_record::JpegFolder`). The images are read
  into memory when the camera opens (256 MiB at most); each frame is one copy of its image into a
  frame buffer, the stand-in for a camera's transfer. The first image fixes the size; a later one
  of another size fails naming the file. A folder holding any JPEG is read as JPEG.

#### A test camera: a recording with a device's modes and controls

`replay_device` says which modes and controls the recording's camera has, so a program that shows
or sets a camera's controls can be tested with no hardware. `controls`, `modes`, `set`, `setd` and
`mode` answer as they do for a device, with the same refusals.

```toml
[camera.test]
replay = "/data/images-1280x800"    # mode 0
replay_repeat = true
fps_milli = 60000

[[camera.test.replay_device.mode]]  # one more mode: another recording, of another size or format
replay = "/data/images-640x400"
fps_milli = 120000

[[camera.test.replay_device.control]]
control = "exposure"                # a standard control, by the name `controls` gives it
min = 100
max = 30000
step = 100
auto = true                         # and `default`: a number, true or false (a flip), or "auto"

[[camera.test.replay_device.control]]
control = "power_line_frequency"
min = 0
max = 2

[[camera.test.replay_device.device_control]]
id = 0x00980918                     # a control of the device's own, by id
name = "Power Line Frequency"
kind = "menu"                       # integer, integer64, boolean, menu, bitmask or button
default = 1
standard = "power_line_frequency"   # the standard control it is: setting either moves both
entries = [
    { value = 0, label = "Disabled" },
    { value = 1, label = "50 Hz" },
    { value = 2, label = "60 Hz" },
]
```

- A value set is in the metadata of the frames after it, and is kept through a stop and a mode
  switch until the service ends. It changes no picture: a longer exposure is no brighter.
- The frame rate is real: a mode's `fps_milli`, a switch's `@fps` and the `frame_rate` control pace
  the frames. A mode without one runs as recorded (a folder: 30 a second).
- `access` (`read_only`, `inactive`, `grabbed`, `disabled`) goes on either kind of control.
- A declaration no camera could have (an unknown name, a default off its step) is refused when the
  config is read, by name.

### The `styx-record` command

The crate builds a command for a person holding a recording (no Rust to write). It runs on a PC
and on a board: `cargo build --release -p styx-record --bin styx-record`, and for an aarch64 board
`--target aarch64-unknown-linux-musl` with `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld`
(a static binary of about 610 KB; the crate has no C dependencies).

```bash
styx-record info rec.styxrec
styx-record export rec.styxrec rec.mcap [--uncompressed] [--chunk-size BYTES]
styx-record import rec.mcap rec.styxrec
```

- **`info`:** the header (device, keys, backend, format, interval, buffer size), the frame count
  and time span, each channel with its id, encoding, schema, producer's clock, sample count, the
  clocks recorded at its declaration and its metadata, the late samples, and how the file ended:
  - `clean`: finished with the end marker (`Recorder::finish`).
  - `not finished`: no end marker, but no record was cut (the recorder stopped between
    records).
  - `truncated`: cut inside a record; replay ends at the last whole one.
- **`export`:** writes MCAP (lz4 chunks unless `--uncompressed`), then the counts and the
  `ExportStats::losses` table.
- **`import`:** writes `styxrec`, then the counts and the `ImportStats::losses` table.

Exit status 0 on success (also when the output pipe closes, as with `| head`), 1 on a file it
refuses or cannot read or write, 2 on bad arguments. The output is the same on x86_64 and
aarch64 (tests/cli.rs runs the commands; the aarch64 build was checked under qemu).

Headers and records are untrusted input: every length is checked against a limit before it is
used, and a recording cut short ends at its last whole frame and says so.

What a channel costs the recorder (`examples/channel_cost.rs`, x86_64 host):

| | |
|---|---|
| `Recorder::sample`, 24 / 48 / 256 B | 42 / 55 / 178 ns |
| 120 fps 1280x800 GREY to `/dev/null`, recorder thread, 15 s x3 | 2.12% of a core; with a 1 kHz channel of 24 B samples 2.72% sent one by one, 2.21% in batches of 8 (`sample_batch`) |
| the same to an SSD, three 20 s runs each | 7.0–7.2% without the channel, 5.5–7.8% with; no drops from the channel |

The cost of a 1 kHz channel is the recorder thread waking once per sample; the write itself is
the 42 ns. Handing samples over in batches and writing them with `sample_batch` pays that wake
once per batch. Frames
were dropped only in some disk runs, with or without the channel, when the disk stalled.

## Previews: `styx-preview`

`Preview` is a low-priority consumer for user interfaces:

- It takes a share of a frame, keeps only the newest, and encodes a small JPEG with `styx-jpeg`
  on its own thread.
- It publishes the JPEGs on its own `styx-socket` ring.
- Frames over `max_fps` are dropped on arrival.
- It never waits and never restarts anything.

Reading the camera's ring, use `offer_held` with the `Frame` itself, so its hold lasts as long as
the preview's share. Serving MJPEG or WebSocket to a browser is the application's job: a reader
of the preview ring gets the JPEG bytes in place. `PreviewHeader`, JPEG encoding, and Orion
preview topics (`feature = "orion"`) also build on Windows and macOS; Unix ring sockets are
Linux-only.

### A camera's preview in the service

`[camera.<id>.preview]` (styx-service feature `preview`; the camera needs `isp`) has the service
run a `Preview` on one processed output and publish it as an Orion topic, one sample per JPEG (a
header with the frame's size, time, sequence, dropped count, delivered rate, exposure and gain,
then the JPEG). Nothing is encoded while the topic has no subscriber.

The header (`PreviewHeader`, version 2, 64 bytes; its length is at bytes 6..8, so read past it by
that length) carries the capture time twice: bytes 16..24 on the board's `CLOCK_MONOTONIC`, and
bytes 56..64 (`capture_wall_ns`) on its wall clock (`CLOCK_REALTIME`, 0 when unknown). Latency
from capture to display:

- on the board: monotonic now minus bytes 16..24;
- anywhere else: `wall_now + offset_ns - capture_wall_ns`, with `offset_ns` from Orion's clock
  (`Orion::clock()`, the board's wall clock minus the client's).

Only this header reads: another version or length is not a preview. Every key is optional:

| Key | Meaning | Range, default |
|---|---|---|
| `fps_milli` | previews per second at most, in thousandths | 1 to 120000, default 2000 |
| `max_width` | the JPEG's width at most; a wider frame is averaged down by a whole factor | 16 to 1920, default 640 |
| `quality` | JPEG quality; a JPEG over `max_bytes` lowers it by 10 for the next, down to 20 | 1 to 100, default 60 |
| `max_bytes` | the largest JPEG | 1024 to 98304, default 65536 |
| `output` | the processed output shown; its format must be NV12, I420 or GREY | 0 or 1, default 0 |
| `topic` | the topic's name | default `styx.<camera id>.preview` |
| `orion` | the comm core's address | default Orion's own socket |

The rate, width and quality change while the camera runs, with no restart: `set_preview <id>
<key>=<value> ...` on the control socket, `ControlClient`'s call of the same name, or the
`styx.set_preview` action over Orion.

## Controls from another process: `styx-control-client`

`ControlClient` speaks the camera service's control socket (the protocol is in
`styx_service::control`):

- **The calls:** the camera list, one camera's status line, its controls (as the service's lines
  or as the in-process `ControlsInfo`), standard and device sets, the 3A loop's controls by name,
  the last frame, start, and stop.
- **One connection per request.** The service serves one connection at a time and hangs up on
  one idle for 2 s.
- **Time limits:** each request has a timeout (5 s by default). An unreachable socket is retried
  on a backoff from 250 ms, doubling, capped at 5 s; calls before the next try fail at once.
- **Waiting for a change:** `wait_controls_change` polls the camera's `controls_seq` every 100 ms
  by default (never under 20 ms) until it moves.
- **Checked requests:** ids, names and values that could add a request of their own (white space,
  control characters, too long) are refused before anything is sent.
- **Errors are typed** by `ErrorKind`, with the service's text.

`styx-capi`'s service source uses it.

It links no camera code: below it are `styx-control-proto` and `styx-controls` alone. A program
with a connection of its own (an async one, say) can use `styx-control-proto` by itself: `request`
writes each request line, `answer` reads each answer into types, and `info` is a camera's controls
as types. The service reads and writes the protocol with the same crate.

## Calibration: `styx-tune`

Raw captures of standard targets go in, and a tuning file the tuning search finds comes out
(`styx-tune calibrate`, or the library). A session file says what each capture shows: dark, flat
field, ColorChecker, grey card, static scene. From those it calibrates:

- black level per channel and gain, and hot pixels;
- lens shading per colour temperature;
- the AWB curve and colour matrices (chart found automatically, or by corners);
- the noise profile, the lux reference, and green equalisation.

Output is styx-aaa TOML in a tuning directory, plus a report. `synth` makes a synthetic sensor
to check that calibration gives back what the frames were made with.

## Counters: `styx-counters`

Per-camera counters any process can read:

- frames delivered;
- drops by reason;
- copies;
- frame age from capture to publish (min, median, max, and a 32-bucket histogram);
- the achieved rate against the requested one;
- the owner and why, health, state and backoff.

The frame path uses atomics only. A `Hub` publishes one fixed-layout snapshot per camera on a
ring, and a `Subscriber` in another process reads them. There is no HTTP server.

## DNG: `styx-dng`

- **`write_dng`:** raw Bayer or mono frames, at 8 to 16 bits or CSI-2 packed, to DNG 1.4. It
  writes black and white levels, the as-shot neutral, colour calibration at up to two
  illuminants, lens shading as `GainMap` opcodes, EXIF and a preview.
- **`read_dng`:** reads what calibration needs from this writer's DNGs or a camera's.

## Examples

In `examples/`, built by `styx-examples` (`cargo run -p styx-examples --example <name> -- --sim`):

| Example | What it shows |
|---|---|
| `quickstart` | open the first camera and read ten frames |
| `capture` | set exposure and gain for one named frame, and see them land there |
| `socket_reader` | read a camera's frames from the service's socket, in another process, with no copy |
| `daedalus_frames` | ring frames fed into a Daedalus graph as `styx:frame` values (feature `daedalus`) |

With `--sim` an example starts a simulated camera on `lemnosd` in its own process. Otherwise it
reads the Lemnos daemon named by `--lemnos SOCKET`, and libcamera and V4L2. Either way the camera
is opened the way the service opens it.
