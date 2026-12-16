# Styx `next`: the user guide

How to get frames out of a camera with Styx `next`: which backend owns a camera, what processes
its frames, and every way the frames leave. [`../design.md`](../design.md) says why the
pieces are shaped this way; this guide says how to use them.

Every backend hands out the same frame type (`styx_frame::FrameLease`), the same controls and
the same metadata (`styx_controls::FrameMetadata`). An application written against one backend
reads any other the same way.

## Pages

- [cameras.md](cameras.md): the camera backends (native on Lemnos, native USB, V4L2,
  libcamera, the simulated camera), how one owner is chosen per camera, and hotplug.
- [isp.md](isp.md): turning raw frames into pictures (soft ISP, GPU ISP, PiSP, Rockchip, K230,
  ISP600), the neutral settings every ISP reads, outputs, stills, and 3A.
- [ways-out.md](ways-out.md): the camera service and its frame sockets, then every reader of
  them (in-process Rust, other processes, C, GStreamer, PipeWire, Orion and its `styx.*` control
  bridge, Daedalus and the source plugin for `daedalusd`), frames from small boards
  (`styx-wire`), and multi-camera grouping.
- [codecs.md](codecs.md): encoders, decoders and converters (Styx's own JPEG and H.264, MJPEG
  decode, scaling, hardware decode and encode blocks, FFmpeg for coverage).
- [tools.md](tools.md): `styx-measure`, recording and replay, previews, calibration
  (`styx-tune`), counters, DNG, and the examples.
- [board-runs.md](board-runs.md): what has run on real hardware, and the figures.
- [dev-to-next.md](dev-to-next.md): what each `dev` crate and tool becomes on `next`, and what
  is not carried over. Replacing `dev` with `next` is the user's call; this page is the map.

## Where things run today

"Run on a board" means a run on real hardware with its results recorded. Everything else is
written and tested on the host (simulated hardware, or the host's own devices) and is marked
**untested on board**.

| Part | State |
|---|---|
| Native camera (CSI sensor through Lemnos) | run on a board: Raspberry Pi CM5 carrier, OV9782 — `H1` closed (`testing/board-runs/H1.md`), 1280×800 RAW10 at `119.967 fps` (`0` gaps/drops), Mode 4 640×400 glass-clean (`Q8`) and rate-ceiling/omitted-rate (`Q7`), 24/24 frame-exact `F+0` manual exposure (`Q1`), 110/110 live reattaches (`Q9`), 56/56 stops inside `bound_us` (`Q5`, [board-runs.md](board-runs.md)). OV9282 (mono) and OV4688 (4MP BGGR10) support & baseline tunings: **untested on silicon** |
| Camera service, frame socket, `styx-measure` | run on a board (`H1`, `Q4`, `Q6`, R-PASS, 2026-12-03 Raze #1 & Raze #2) |
| PiSP front end + back end + 3A (`isp = "pisp"`, `aaa = true`) | run on a board: 1280×800 RAW10 at `119.967 fps` with calibrated `ov9782.toml` (`Q11`), `NV12:raw` + `NV12:half`, `11.403 ms` median capture to reader (`H1`); live 3A + raw stats `1.86%` ISP @ 120 fps RAW8 / `1.02%` @ 60 fps RAW10 (`Q2`); live FE -> BE zero-copy dma-buf lend `300/300` frames, `0` copies, `2.462 ms` avg BE job (`Q10`, [board-runs.md](board-runs.md)) |
| Soft ISP | run on a board, in the service (`isp = "soft"`) and in `styx-measure`'s reader (R-PASS) |
| Recording (`styx-record`, `QueuedRecorder`) | run on a board: Raze #1 `/data` eMMC write-behind (`Fdatasync` default, `Dirty` 7-9 MiB, `record()` MAX 0.73 ms, 0 upstream drops; [tools.md](tools.md#recording-and-replay-styx-record)) |
| GPU ISP | host (lavapipe, and a desktop GPU by hand) |
| Rockchip, K230, ISP600 ISPs | untested on board |
| Native USB (`styx-native-usb`), V4L2 (`styx-v4l2`) | run on a board (`H5` closed, `testing/board-runs/H5.md`, 2026-12-03 Raze #1 CM5): Creative Live! Cam Sync V3 (`041e:40a3`) 640×480 `YUYV` 150/150 frames @ `19.994 fps` (V4L2) and `20.006 fps` (native Lemnos `uvc`), `0` drops, `0` copies; V4L2 controls + `1280×720 MJPG` mode switch |
| libcamera | host; untested on board (`H6` queued) |
| Hardware decode blocks, hardware scaler | untested on board |
| Hardware H.264 encode (rkvenc) | VEPU540 encodings wired from Lemnos (`H2b`), zero-copy/zero-alloc proven on played kernel; untested on board (ZERO 3E run owed) |
| GStreamer, PipeWire, C API, Orion, Daedalus | host (`styx-daedalus` supports paired `isp0`+`isp1`; `styx-orion` advert/discovery and `styx-preview` also build on Windows and macOS) |
| Preview topic in the service, `styx-orion-bridge`, `styx-daedalus-source` | host; no board run recorded here |
| `styx-wire`, the MCU kernels in `styx-simd` | host; the firmware that runs them is in HeliOS `boards/` |

## Quick start: one camera to another process

1. Write a service config (every key: [`styx-service`'s `config` module](../../crates/out/service/src/config.rs)):

   ```toml
   socket_dir = "/run/styx"
   lemnos_socket = "/run/lemnos/lemnosd.sock"

   [camera."lemnos:sensor0"]
   width = 640
   height = 400
   fps_milli = 60000
   ```

2. Run `styx-service <config.toml>`. A systemd unit is in
   `crates/out/service/systemd/styx-service.service`.
3. Ask the control socket for the camera list: `list` answers one `camera <id> ...` line per
   camera, with its frame socket (`socket=`).
4. Read that socket: `styx-measure read` (a measurement), `styxsrc socket=<path>` in GStreamer,
   the PipeWire node, `styx_socket::Reader` in Rust, or `include/styx.h` in C.

Without hardware, `--sim` on the examples starts a simulated camera chain in the process
([tools.md](tools.md#examples)).
