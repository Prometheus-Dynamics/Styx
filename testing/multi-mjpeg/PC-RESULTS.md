# Multi-MJPEG scaling on the PC (PC numbers, not a Raze's)

These were measured on the development PC with `testing/multi-mjpeg/scale.sh`. They do not stand in
for board figures. Their use is to show the shape of the cost: how the service and the readers scale
with the camera count, and what decoding costs next to forwarding.

- Rig: `styx-service` with 1 to 4 replay cameras. Each camera is a folder of 90 JPEG images
  (ffmpeg `testsrc2` with noise) served as MJPG at 30 fps. Readers are one `styx-measure read`
  per camera, each with no decode, zune or turbojpeg. Everything is pinned to cores 6-9
  (`CORES=6-9`, 4 cores) and runs 10 s per row.
- Build: release, features `styx-service/replay` and `styx-measure/turbojpeg`, at bb6a5930.
- Conditions: run 2026-12-11 under `run.sh` (`nice -n 19`, `ionice -c 3`, timed lock), with other
  work on the other cores. Load at the start of each resolution: 22.66 (1280x720),
  28.79 (1920x1080), 31.32 (640x480); 25.20 at the end. Decode times taken at that load read
  high, not low.
- Columns: "service CPU" is the service process's user+system ticks over the row, as a percentage of
  one core. "All CPU" is the service plus every reader, as a percentage of the 4 cores.

## 640x480

| cameras | decode | reader fps min | reader fps max | skipped | frames | reader CPU ms/frame | decode median ms (slowest camera) | decode errors | service CPU % of one core | all CPU % of the cores |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | off | 30.00 | 30.00 | 0 | 302 | 0.023 | - | 0 | 7.9 | 2.0 |
| 1 | zune | 30.00 | 30.00 | 0 | 301 | 1.153 | 1.098 | 0 | 7.7 | 2.8 |
| 1 | turbojpeg | 30.00 | 30.00 | 0 | 301 | 0.978 | 0.942 | 0 | 7.9 | 2.7 |
| 2 | off | 30.00 | 30.00 | 0 | 604 | 0.021 | - | 0 | 8.1 | 2.0 |
| 2 | zune | 30.00 | 30.00 | 0 | 602 | 1.182 | 1.163 | 0 | 8.1 | 3.8 |
| 2 | turbojpeg | 30.00 | 30.00 | 0 | 602 | 0.969 | 0.942 | 0 | 8.2 | 3.5 |
| 3 | off | 30.00 | 30.00 | 0 | 906 | 0.019 | - | 0 | 8.2 | 2.1 |
| 3 | zune | 30.00 | 30.00 | 0 | 904 | 1.228 | 1.229 | 0 | 8.2 | 4.8 |
| 3 | turbojpeg | 30.00 | 30.00 | 0 | 903 | 1.029 | 1.024 | 0 | 8.5 | 4.4 |
| 4 | off | 30.00 | 30.00 | 0 | 1208 | 0.021 | - | 0 | 8.2 | 2.1 |
| 4 | zune | 30.00 | 30.00 | 0 | 1204 | 1.465 | 1.491 | 0 | 10.0 | 6.9 |
| 4 | turbojpeg | 30.00 | 30.00 | 0 | 1205 | 1.298 | 1.327 | 0 | 10.7 | 6.6 |

## 1280x720

| cameras | decode | reader fps min | reader fps max | skipped | frames | reader CPU ms/frame | decode median ms (slowest camera) | decode errors | service CPU % of one core | all CPU % of the cores |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | off | 30.00 | 30.00 | 0 | 302 | 0.030 | - | 0 | 8.2 | 2.1 |
| 1 | zune | 30.00 | 30.00 | 0 | 301 | 3.517 | 3.375 | 0 | 8.3 | 4.7 |
| 1 | turbojpeg | 30.00 | 30.00 | 0 | 301 | 2.753 | 2.589 | 0 | 8.4 | 4.2 |
| 2 | off | 30.00 | 30.00 | 0 | 604 | 0.027 | - | 0 | 8.8 | 2.3 |
| 2 | zune | 30.00 | 30.00 | 0 | 602 | 3.975 | 4.162 | 0 | 9.2 | 8.3 |
| 2 | turbojpeg | 30.00 | 30.00 | 0 | 602 | 3.366 | 3.375 | 0 | 9.8 | 7.5 |
| 3 | off | 30.00 | 30.00 | 0 | 906 | 0.030 | - | 0 | 9.5 | 2.5 |
| 3 | zune | 30.00 | 30.00 | 0 | 903 | 4.286 | 4.391 | 0 | 10.8 | 12.3 |
| 3 | turbojpeg | 30.00 | 30.00 | 0 | 903 | 3.358 | 3.441 | 0 | 10.5 | 10.2 |
| 4 | off | 30.00 | 30.00 | 0 | 1208 | 0.032 | - | 0 | 10.4 | 2.7 |
| 4 | zune | 30.00 | 30.00 | 0 | 1204 | 4.151 | 4.522 | 0 | 10.5 | 15.1 |
| 4 | turbojpeg | 30.00 | 30.00 | 0 | 1204 | 3.257 | 3.375 | 0 | 10.5 | 12.4 |

## 1920x1080

| cameras | decode | reader fps min | reader fps max | skipped | frames | reader CPU ms/frame | decode median ms (slowest camera) | decode errors | service CPU % of one core | all CPU % of the cores |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | off | 30.00 | 30.00 | 0 | 302 | 0.034 | - | 0 | 9.4 | 2.4 |
| 1 | zune | 30.00 | 30.00 | 0 | 301 | 8.954 | 9.044 | 0 | 10.1 | 9.2 |
| 1 | turbojpeg | 30.00 | 30.00 | 0 | 301 | 7.293 | 7.406 | 0 | 10.1 | 8.0 |
| 2 | off | 30.00 | 30.00 | 0 | 604 | 0.036 | - | 0 | 10.7 | 2.7 |
| 2 | zune | 30.00 | 30.00 | 0 | 602 | 9.186 | 9.306 | 0 | 11.0 | 16.5 |
| 2 | turbojpeg | 30.00 | 30.00 | 0 | 602 | 7.388 | 7.537 | 0 | 10.8 | 13.8 |
| 3 | off | 30.00 | 30.00 | 0 | 906 | 0.035 | - | 0 | 11.0 | 2.8 |
| 3 | zune | 30.00 | 30.00 | 0 | 903 | 9.349 | 10.355 | 0 | 11.1 | 23.8 |
| 3 | turbojpeg | 30.00 | 30.00 | 0 | 903 | 7.695 | 8.782 | 0 | 11.4 | 20.2 |
| 4 | off | 30.00 | 30.00 | 0 | 1208 | 0.034 | - | 0 | 11.1 | 2.9 |
| 4 | zune | 30.00 | 30.00 | 0 | 1204 | 7.328 | 7.537 | 0 | 9.1 | 24.3 |
| 4 | turbojpeg | 30.00 | 30.00 | 0 | 1204 | 5.634 | 5.702 | 0 | 8.7 | 19.1 |

## Reading

- Delivery: every row delivered 30.00 fps on every camera, with 0 skipped frames and 0 decode
  errors, up to 4 cameras at 1920x1080.
- Forwarding is cheap. The service costs 8 to 11 % of one core whatever the size and count, and a
  reader that forwards without decoding spends 0.02 to 0.04 ms a frame. The bytes cross by memory,
  and nothing re-encodes.
- Decoding dominates. Per frame, by the slowest camera's median:

  | Size | zune | turbojpeg |
  |---|---|---|
  | 640x480 | 1.1 to 1.5 ms | 0.9 to 1.3 ms |
  | 1280x720 | 3.4 to 4.5 ms | 2.6 to 3.4 ms |
  | 1920x1080 | 7.5 to 10.4 ms | 5.7 to 8.8 ms |

  The rise with more cameras is contention on the 4 cores, at a load already near 30. Four decoded
  1080p cameras took 24 % of the 4 cores (zune).
- On the Raze, expect several times these decode costs: Cortex-A76 at 2.4 GHz against this PC, an
  estimate to be replaced by `styx-measure decode` on the board (RUN-SHEET step 6). The board's
  limits are more likely the USB bus (RUN-SHEET "What to expect") and decode CPU than the service.
