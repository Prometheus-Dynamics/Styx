# Board runs

What has run on real hardware, with the figures recorded. Everything not listed here is tested on
the host only (see the table in [README.md](README.md)).

## Raze #1 shared camera grid (2026-12-12)

The [saved comparison](../../testing/board-runs/phase-grid.md) showed no convergence with
Styx `24ea64ff`. Neither run confirmed mid-exposure timestamps. The later local changes to
frame-length scheduling and timestamp reporting are untested on board.

## Raze #1 CM5: H5 USB webcam dual-path V4L2 + Lemnos native `uvc` (2026-12-03)

Full report: [`testing/board-runs/H5.md`](../../testing/board-runs/H5.md). Creative Live! Cam Sync
V3 (`041e:40a3`, USB port `3-1`, `/dev/video0`) on Raze #1 (`7.3.5-v8`, `aarch64`), tested on both
paths with system `lemnosd`/`styx-service`/`photonvision` untouched:

- **V4L2 (`styx-v4l2` + `styx-service` + `styx-measure`):** 12 modes (6 `MJPG` @ 30 fps, 6 `YUYV`),
  11 standard + 14 device controls; `640×480 YUYV` delivered `150/150` frames at `19.994 fps`
  (ceiling `20.000 fps`), `0` gaps/drops/copies, reader CPU `30.7 us/frame`, service CPU
  `333.3 us/frame` (`4.53 MiB` RSS). Verified manual exposure (`10000 us` readback), brightness
  `controls_seq` increment, out-of-range refusal (`ErrorKind::Range`), live `switch_mode` to
  `1280×720 MJPG` (`generation = 2`, `150/150` frames, `0` copies, `29.989 fps` reader rate), and
  rate-ceiling refusal on `640×480 YUYV @ 30 fps`.
- **Native Lemnos `uvc` (`camera.frames/1` + `styx-native-usb::UsbCamera`):** private `lemnosd`
  bound `webcam` (`uvc`) in `1 ms`, listing `47` descriptor modes (`36 MJPG` + `11 YUY2`). Caught
  and fixed UVC `YUY2` (`0x32595559`) -> `FourCc::YUYV` normalization in `styx-native-usb`; streamed
  `150/150` live `640×480 YUYV` frames (`614,400` bytes, `0` drops, `0` errors, `0` copies,
  `20.006 fps`, intervals `47.953 / 48.056 / 52.053 / 52.066 ms`, `first_frame_ms = 487.64 ms`),
  and cleanly rebound `uvcvideo` afterwards.

## Raze #2 CM5: H1 native 120 fps PiSP, Q5 stop bound, Q10 FE->BE zero-copy lend (2026-12-03)

Full report: [`testing/board-runs/H1.md`](../../testing/board-runs/H1.md). Image
`raze-bench-76ed357a` (kernel `7.3.5-v8`, Lemnos `46143a55` with `3ecdd067` 20.5 ms idle-stop fix,
`ondemand` CPU governor), Styx `next` (`e9139f31`, calibrated `data/tuning/ov9782.toml`). Legacy
`dev` / V4L2 column dropped by user ruling (2026-12-03).

- **Native 120 fps PiSP + dual outputs + calibrated 3A (`H1`, `Q4`, `Q6`, `Q11`):**
  1280×800 RAW10 (`pBAA`) at `119.967 fps` (`isp = "pisp"`, `NV12:raw` + `NV12:half`, `aaa = true`,
  `ov9782.toml`, `aaa_stats_every = 4`): `0` gaps / drops / stalls across `3236` raw / `3234` ISP
  frames (`isp_skipped = 2`, `isp_start_skipped = 2`, `isp_made = 3234/3236`). End-to-end latency
  (`P50 / P99 / MAX`, sensor -> reader): `isp0` `11.403 / 12.976 / 15.809 ms`, `isp1`
  `11.403 / 12.714 / 14.317 ms`, `raw` `7.799 / 8.782 / 10.444 ms`. Service CPU `1.337 ms/frame`
  (`16.0%` of 1 core), RSS `4.31 MiB` (`8` threads); reader CPU `19.2 us/frame` (`0` copies, RSS
  `0.91 MiB`). Symlinked `--socket` + `--control` lookup (`Q6`) populated `service_camera`
  (`note: null`). Calibrated `ov9782.toml` (`Q11`) settled Raze #2's warm bench lamp on-curve
  (`ae_state = settled`, `ct = 1844 K`, `wb_gains = 674/3445`, `awb_outside = -`).
- **Mode 4 high-rate check (`Q7`):** `640x400` 10-bit `pBAA` accepted `fps_milli = 259787` (clamped
  to sensor ceiling `223.809 fps`, measured `223.804 fps`) and omitted `fps_milli` (`223.809 fps`
  exact, `requested = none`), each logging its mode and rate at start.
- **Receiver stop bound (`Q5`, `bound_us = 250000 us`):** `56/56` `Session` start/stop cycles PASS
  (`0` over bound, `0` pinned, `Total 0 objects, 0 bytes` in dma-buf `bufinfo`).
  - `stop=acked` (`n=31`): `stop_us` AVG `4.871` / P50 `6.000` / P90 `7.000` / P99 `7.000` / MAX `7.000 us` (`Session::stop()` wall `2.507 / 2.498 / 2.849 / 2.903 / 2.903 ms`).
  - `stop=idle` (`n=25`): `stop_us` AVG `22,859.360` / P50 `22,563.000` / P90 `26,875.000` / P99 `27,629.000` / MAX `27,629.000 us` (`Session::stop()` wall `25.316 / 25.295 / 29.695 / 29.786 / 29.786 ms`).
  - `styx-service` stops: `stop=acked` `8–9 us`, `stop=idle` `20.856–23.573 ms`.
- **Live PiSP FE -> BE zero-copy dma-buf lend (`Q10` / `L-34`):** `300/300` frames at 60 fps
  (`1280x800 BYR2` -> `NV12 1280x800` + `NV12 640x400`) with `live_be.lent() = 300`,
  `input_copies = 0`, `lend_fallbacks = 0`, `be_counters.lent_by_source = [300, 0, 0, 0]`,
  `last_lent_inode = 899 == expected_fe_inode = 899`, `300/300` real FE hardware `RawStatistics`
  parsed into `styx_aaa::Statistics`, BE lent job latency AVG `2.462` / P50 `2.782` / P90 `2.810` /
  P99 `2.870` / MAX `2.888 ms`, FE frame period AVG `16.671` / P50 `16.671` / P90 `16.672` /
  P99 `16.672` / MAX `16.674 ms`, plus refused-lend fallback (`lend_fallbacks = 1`,
  `input_copies = 1`, `dropped = 0`) and `0` dma-bufs after stop.

## Raze #1 CM5: mode 4, 3A and recording write-behind (2026-12-03)

The board image is `pv1513` (Lemnos `e37e50c2`, carrying `FRAME-POST` and the `WINDOW_400` mode-4
fix), with an OV9782 on the CSI receiver and the PiSP back end.

### Mode 4 (640x400, 10-bit packed Bayer — `Q8`)

Live-verified glass-clean on `pv1513` (Lemnos `e37e50c2` `WINDOW_400` 4-line optical black +
`0x4509=0x00`, Styx `7333c330` 400p 3A `stats_steps`): zero empty odd rows and zero 2x2 grid
(`qspread = 0.18-0.58`).

### Frame-exact manual exposure (`Q1`)

24 of 24 steps landed frame-exact on `F+0` (0 late, 0 early) via Lemnos `FRAME-POST`
(`post_values_for`) and `NativeControls::post_ahead`:

- Direct `NativeControls`: 6/6 on Mode 0 (1280x800 RAW10 @ 60 fps, 2000 <-> 14000 us) and 6/6 on
  Mode 1 (1280x800 RAW8 @ 120 fps, 1000 <-> 7000 us).
- Live `styx-service` (`isp = "pisp"`, `aaa = true`, `aaa_stats_every = 4`): 6/6 on Mode 0 and
  6/6 on Mode 1. Both `meta.exposure_us` and measured raw/NV12 pixel mean stepped on `F+0`.

### 3A and raw statistics CPU cost on PiSP (`Q2`, `<= 2%` bar)

Passed. Measurements on Raze #1 CM5 (`AVG / P50 / P90 / P99 / MAX`; microbenchmarks over 300 frames
after 30 warmup; live service over 10 s windows):

| Path | Mode | Result | Share |
|---|---|---|---|
| `raw8_stats_cost` (`add_row_u8`, step 4x2) | 1280x800 RAW8 | 311.9 / 311.6 / 311.9 / 315.7 / 320.0 us | `0.94%` @ 120 fps every 4th (`0.47%` @ 60 fps) |
| `raw_stats_cost` (step 4x2, counting) | 1280x800 RAW10 | 301.6 / 300.9 / 301.1 / 333.6 / 335.5 us | `0.90%` @ 120 fps every 4th |
| Live `styx-service` PiSP, `aaa = false` (2.4 GHz fixed) | 1280x800 RAW8 @ 120 fps | `0.706 ms/frame` | `7.08%` ISP / `8.47%` process |
| Live `styx-service` PiSP, `aaa = true, every = 4` (2.4 GHz fixed) | 1280x800 RAW8 @ 120 fps | `0.922 ms/frame` (was `1.504 ms`) | **`1.86%` ISP / `1.96%` process** marginal (was `3.39%`) |
| Live `styx-service` PiSP, `aaa = true, every = 1` (2.4 GHz fixed) | 1280x800 RAW8 @ 120 fps | `1.415 ms/frame` (was `2.351 ms`) | `15.18%` ISP / `16.98%` process total |
| Live `styx-service` PiSP, `aaa = true, every = 4` (`ondemand`) | 1280x800 RAW10 @ 60 fps | — | **`1.02%` ISP** marginal (`2.21%` ISP @ 120 fps RAW8) |

### Recording write-behind on `/data` eMMC (`RECORD-SYNC-RANGE`)

Measured on Raze #1 `/data` (ext4 eMMC, `WriteBehind::for_this_machine()` = 248 MiB, 1280x800 GREY
at 120 fps, ~123 MB/s against ~55-60 MB/s sustained eMMC write bandwidth):

- `QueuedRecorder` with `SyncMode::Fdatasync { every_bytes: 8 MiB }` (default): 0 upstream drops,
  0 records over frame interval, `Dirty` max 7-9 MiB, caller `record()` MAX 0.66-0.73 ms, writer
  `write_all()` MAX 3.8-4.8 ms, `sync()` P90 188.4-196.8 ms.
- `SyncMode::SyncRange { every_bytes: 8 MiB }`: matched throughput and `Dirty` cap (7-9 MiB) and
  caller `record()` MAX (0.70-0.73 ms), but had much wider writer tails (`write_all()` MAX
  145.2-167.0 ms, `write_back()` P90 331.7-338.7 ms).
- `plain` (`Recorder`, 10 s): 366 of 1200 upstream drops, 248 records over frame interval, `record()`
  MAX 363.5 ms, `Dirty` max 351 MiB.

`Fdatasync { every_bytes: 8 MiB }` stays the default; `SyncRange` stays opt-in. The full
percentile table is in [tools.md](tools.md#recording-and-replay-styx-record).

### Stream reattach without standby (`Q9` / M33)

Measured on Raze #1 CM5 (`cam0-receiver` `frames`, `standby = false`, 9 × 1.28 MB `linux,cma`
dma-bufs). Every reattach detached the consumer stream without stopping the receiver or sensor,
reattached a fresh stream (same client 0 ms gap, same client 50 ms detached gap, and new client
50 ms detached gap), and verified the very first frame arrived in fresh dma-buf memory with
strictly advancing sequence and timestamp, non-zero sampled rows, two gap-free follow-on frames,
`rx_errors = 0`, and `Total 0 objects, 0 bytes` in `/sys/kernel/debug/dma_buf/bufinfo` after stop.
All 110/110 live reattaches and 2/2 cold attaches passed (`AVG / P50 / P90 / P99 / MAX`, ms):

| Mode & regime | Cycles | `attach` (open+alloc) | `wait_first_frame` | `total_reattach_to_f1` | `first_frame_age` |
|---|---|---|---|---|---|
| Mode 0 (1280x800 RAW10 @ 59.984 fps), cold attach (100 ms idle) | 1/1 | 3.200 | 13.059 | 16.259 | 7.618 |
| Mode 0, same client 0 ms gap (`seq_delta = 2`) | 20/20 | 3.086 / 3.090 / 3.147 / 3.223 / 3.223 | 29.931 / 29.917 / 30.028 / 30.107 / 30.107 | 33.017 / 33.014 / 33.055 / 33.106 / 33.106 | 7.620 / 7.620 / 7.630 / 7.648 / 7.648 |
| Mode 0, same client 50 ms gap (`seq_delta = 5`) | 20/20 | 3.014 / 3.032 / 3.068 / 3.149 / 3.149 | 29.973 / 29.994 / 30.142 / 30.202 / 30.202 | 32.986 / 33.024 / 33.093 / 33.099 / 33.099 | 7.621 / 7.620 / 7.630 / 7.645 / 7.645 |
| Mode 0, new client 50 ms gap (`seq_delta = 5`) | 15/15 | 3.166 / 3.183 / 3.258 / 3.261 / 3.261 | 29.799 / 29.803 / 29.948 / 29.953 / 29.953 | 32.965 / 32.985 / 33.051 / 33.051 / 33.051 | 7.619 / 7.616 / 7.634 / 7.634 / 7.634 |
| Mode 1 (1280x800 RAW8 @ 119.989 fps), cold attach (100 ms idle) | 1/1 | 3.138 | 15.229 | 18.366 | 6.369 |
| Mode 1, same client 0 ms gap (`seq_delta = 3`) | 20/20 | 3.248 / 3.183 / 3.810 / 4.037 / 4.037 | 21.407 / 21.455 / 21.726 / 21.900 / 21.900 | 24.654 / 24.694 / 24.724 / 24.795 / 24.795 | 6.366 / 6.363 / 6.372 / 6.398 / 6.398 |
| Mode 1, same client 50 ms gap (`seq_delta = 9`) | 20/20 | 3.091 / 3.120 / 3.172 / 3.185 / 3.185 | 21.579 / 21.569 / 21.778 / 21.861 / 21.861 | 24.670 / 24.692 / 24.704 / 24.776 / 24.776 | 6.361 / 6.363 / 6.365 / 6.374 / 6.374 |
| Mode 1, new client 50 ms gap (`seq_delta = 9`) | 15/15 | 3.234 / 3.240 / 3.362 / 3.363 / 3.363 | 21.403 / 21.388 / 21.726 / 21.746 / 21.746 | 24.637 / 24.665 / 24.750 / 24.799 / 24.799 | 6.365 / 6.362 / 6.375 / 6.382 / 6.382 |

## R-PASS: the camera service on a Raspberry Pi CM5 carrier (2026-11-22)

The board image runs Lemnos `bbb3c420` (lemnosd, its kernel module and the board file), with no
other camera user. The service ran as root, one camera: an OV9782 on the CSI receiver, then the
PiSP front and back end. Each run was 9000 frames.

**Modes:**
- Mode 0: 1280x800, 10-bit packed Bayer. Asked 120.00, it runs at 119.967 fps (whole lines),
  and every run measured 119.966.
- Mode 4: 640x400, 10-bit. Not used for figures in R-PASS (Lemnos's earlier sensor table gave
  empty odd rows; fixed and verified glass-clean in `Q8` above).

**Styx:** `next` `d3638daa`, then `9fce7b49` (stop order) for the last two passes.

### Latency and cost per path

| Stream | What makes it | Frames | Capture to reader, min / median / p99 / max | Service CPU per frame | Copies per frame |
|---|---|---|---|---|---|
| raw | the camera | 9000 of 9000, 0 gaps | 7.66 / 7.80 / 8.32 / 10.95 ms | 0.78 ms (PiSP running beside) | 0 |
| `isp0`, `isp = "auto"` | the PiSP back end | 9000 of 9000, 0 gaps | 10.12 / 10.35 / 11.93 / 16.05 ms | 0.78 ms | 1 at `pisp-be-input` (reads W×H×10/8, writes W×H×2) |
| `isp0`, `isp = "soft"` | the soft ISP in the service | 9000 of 9000, 0 gaps | 11.04 / 11.93 / 13.24 / 15.86 ms | 4.18 ms (one core) | 0 |
| raw, `styx-measure --soft-isp NV12` | the soft ISP in the reader | 9000 of 9000, 0 gaps | 7.80 ms median to the reader; 4.26 ms ISP median | (reader: 4.32 ms) | 0 |

Service memory: 2.9 MB resident with PiSP, 8.5 MB with the soft ISP.

### Rules checked

| Rule | Result |
|---|---|
| The processed stream comes up at 9 buffers: `buffers=9 reserve=7 isp=pisp`, form `raw10-unpack-to-bayer16`, no refusal | pass |
| PiSP output 0 at the asked format and size, `isp_refused=0` | pass, over 54,277 frames |
| A raw reader holding 1 older frame beside an `isp0` reader (`--keep 1`): no cut, the service's Lemnos reader never at its hold | pass (`reserve_cuts=0`, `lemnos_at_limit=0`) |
| A raw reader holding 2 older frames (`--keep 2`) | cut, as the rule says |
| `lemnos-ctl list` row for the sensor while streaming | `running ok`, no reason |
| Stop releases the receiver's memory: no kernel `DMA did not stop` line, 0 dma-bufs left, and the camera starts again | pass with the receiver stopped first (3 of 3). It failed with the sensor stopped first (2 of 2: buffers pinned until a reboot, restart refused). The order is now receiver first (`9fce7b49`). |
| Start to first frame after a restart | about 0.18 s |

### Not run there

- The back end's output buffer count: Lemnos's tool does not show it.
- `dev` beside it: `dev` reaches cameras only through V4L2 nodes, and this image gives the CSI
  receiver and the back end to Lemnos's module, so there are none.
- Per-stage CPU counters: the profiler was not on hand.
- White balance and exposure control: R-PASS ran fixed exposure and gain with no 3A
  (`isp_3a=none`), so its pictures carried the lamp's colour. Live 3A (`aaa = true`) was wired and
  measured in the 2026-12-03 `Q1`/`Q2` run above.

## H1: the raw path, earlier passes (2026-11-13 and 2026-11-14)

The raw path through Lemnos on the same board, before the processed stream: up to 239.9 fps in
the binned mode with 0 gaps (transport only: that mode's picture has the empty rows above), the
reader hold limits, the soft ISP's cost per stage, and a non-root service and reader. The figures
are in the H1 reports.
