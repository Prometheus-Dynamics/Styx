# Raze #2 dev round 1: Styx work since 12-06

Run by HeliOS in its board round on Raze #2 (OV9782 CSI on `lemnos:cam0-sensor` + the USB UVC
stereo camera `1bcf:0b15`). Styx `dev` at or after `e5f697e2`. Untested on board until this runs.

Reading Styx state: send `list` (and `frame <id>`, `start <id>`, `stop <id>`) on
`/run/styx/control.sock`, one command per line. Each `camera` line gives `socket=`,
`isp0_socket=`, `isp1_socket=`: take socket paths from there, never guess them. Record the
`camera` lines whole, before and after each step. CPU: `styx-service` and `daedalusd`, AVG/P50/P90/
P99/MAX over at least 60 s, beside the board's total, with the same idle baseline as the last
round (helios-raze `...-c091d905`: AVG ~16.8%).

## 1. `styx.stereo_source` (CSI left, USB right)

Graph: `styx.stereo_source` { `left_socket` = cam0 `isp1_socket`, `right_socket` = the USB
camera's `socket`, `max_skew_ns` = 4000000, `latest` = true, `wait_ms` = 0 } with `left` and
`right` wired to any sink (or to `eidos:depth.stereo`).

The CSI runs at 120 fps, the USB at about 30, with no shared trigger: the nearest CSI frame is
always within 4.17 ms of a USB frame, so pairs should come at about the USB rate.

Look at, over 60 s steady:
- `delivered` per second: about the USB camera's `measured` rate. Zero means the two cameras'
  timestamps are not on one clock: send the `frame <id>` `timestamp_ns` of both, read at once.
- `skew_ns`: never above 4000000. Report its spread.
- `left_dropped` grows at about 120 - 30 per second (expected); `right_dropped` stays near 0.
- `reconnects` stays 0.
- cam0's `frames`/`measured` unchanged from the run without the graph (120 fps).

Brownout: `stop <usb id>`, wait 10 s, `start <usb id>`.
- The node does not fault; `reconnects` goes up by 1; `delivered` resumes within about 5 s
  of the camera's frames returning (backoff cap 5 s).
- cam0's `readers`, `kept`, `buffers` and `reserve` are back to their values from before the
  stop (no ring buffer left pinned). cam0 never drops below 120 fps during it.
Then the same with `stop`/`start` of cam0.

## 2. USB UVC next to the CSI

Config as deployed (`backends = ["native", "v4l2"]`, `force = "native"` only under
`[camera."lemnos:cam0-sensor"]`, `[default_preview]`).

Look at:
- Both cameras `state=` streaming. The USB camera's `mode=`, `format=`, `mode_reason=`: which
  mode the automatic choice took and why.
- `ls -l /proc/<styx-service pid>/fd` and match every `/dev/video*` it holds against
  `/sys/class/video4linux/video*/device/driver`: only `uvcvideo`, never `rp1-cfe` or `pispbe`.
- The USB preview topic: `preview_sent` growing, `preview_achieved_fps`, `preview_encode_us`
  (for MJPG it should be about 0: the JPEG is passed through, no re-encode),
  `preview_bytes_per_sec`.
- Hotplug: unplug the USB camera for 10 s, plug it back. The USB camera's entry goes and comes
  back, its preview resumes on the same topic, and cam0's `frames`, `measured`, `isp_refused` and
  `isp_made` keep going through it with no gap.
- CPU of `styx-service` with the USB preview watched vs not watched.

## 3. `styx.mjpeg_source`

Graph: `styx.mjpeg_source` { `url` = `http://127.0.0.1:5800/stream.mjpg` (the Raze's own
stream; a peer board's URL is as good), `output_format` = "grey", `latest` = true,
`wait_ms` = 16 } -> `eidos:detectors.apriltag_pose` -> any sink. A tag in view helps.

Look at, over 60 s:
- `delivered` per second: about the stream's rate. `decode_errors` 0. `dropped` small.
- Detections come out (the frame reached Eidos as `styx:frame`).
- The node's step time in `daedalusd` (AVG/P50/P99): the JPEG decode cost at that size.
- Stream gone: set `url` to a port with nothing on it (or stop the stream's server) for 20 s.
  `reconnects` grows, the node never faults, and its step time stays near `wait_ms` (it never
  blocks the graph). Put the URL back: frames return within about 5 s.

## 4. The TDN brightness blip with two cameras

Only two cameras on the one PiSP back end turn temporal denoise off and on. A USB camera with
no ISP does not use the back end, so with one CSI sensor this case cannot happen: say so if
Raze #2 has one CSI sensor and skip it (the sim test `611c4c78` stays its proof).

With two CSI cameras, cam0 settled, then `start cam1`, wait 10 s, `stop cam1`:
- Read `frame cam0` about every 10 ms from 2 s before to 5 s after each of `start` and `stop`:
  `exposure_us` x `gain_milli` per frame. The blip is the largest step in that product and how
  many frames it lasts.
- cam0's `isp_left_out` names `denoise.tdn` while cam1 runs and drops it after; `ae_state` back to
  `settled` within how many frames; `gain_applied` against `gain_requested` (no digital gain left
  stuck); `isp_refused` unchanged.
- If the preview is watched, keep one JPEG from before, during and after for each camera.

## Pass

| Item | Pass |
|---|---|
| all | cam0 holds 119.9 fps `measured` with 0 `isp_refused` growth; board CPU AVG no more than 2 points over the idle baseline per item, beside the item's own cost below; no new `copy` site and no `copies` growth in `list` beyond the ones present before the item (stereo and UVC passthrough add none) |
| 1 stereo | `delivered` within 10% of the USB `measured` rate; `skew_ns` max <= 4 ms; gap between pairs max <= 2 USB frame periods (about 67 ms) outside the brownout; resumes <= 6 s after the camera's frames return; cam0 `readers`/`kept`/`buffers`/`reserve` back to their before-values |
| 2 UVC | only `uvcvideo` nodes open in `styx-service`; USB preview within 10% of its asked fps; MJPG `preview_encode_us` about 0; replug: back on the same topic <= 6 s, cam0 no frame gap over 2 periods (16.7 ms) |
| 3 mjpeg | `delivered` within 10% of the stream rate, `decode_errors` 0; step time P99 under one stream frame period; offline: step time P99 <= `wait_ms` + 5 ms, no fault, back <= 6 s |
| 4 TDN | `exposure_us` x `gain_milli` step <= 10% and back within 10 frames; `ae_state` settled again within 30 frames; no gain left stuck |

## Failures I suspect

- 1: the USB frame time. If the v4l2 backend's stamp is the buffer's dequeue time rather than
  its capture time, pairs still form but the right frame is about one USB transfer later than the
  left: `skew_ns` then sits near its limit and pairs thin out. Send the spread.
- 1 and 2: the automatic USB mode may take MJPG (2560x720@30) over YUYV. Then `right` carries
  compressed frames: fine for a sink, not for `eidos:depth.stereo`. Say which mode it took.
- 3: pointing at the Raze's own `/stream.mjpg` makes `styx-service` encode a preview stream for
  it. Count that encode in the CPU, or use a peer board's stream.
- 4: one CSI sensor means no toggle (see above).

## Results

Run by HeliOS on Raze #2, 2026-12-09. HeliOS `9b075e68` (dev.1221), slot
`helios-raze-2026.1.0-dev.1221-9b075e68`, Styx pin `e5f697e2`. Graphs went into daedalusd's default
session with `daedalus-ctl` (`--node-metrics --telemetry detailed --auto-step --unmerged`), with only
apriltag-live running beside them. The raw `camera` lines came from a static client on
`control.sock`. CPU is per-second `/proc` over 60 s, as a share of the whole board (4 cores).

Baseline, apriltag-live only:

- Board CPU: avg 18.43, P50 18.36, P90 20.05, P99 20.6, max 20.65.
- styx-service: avg 3.50, max 3.74.
- daedalusd: avg 2.24, max 2.5.
- cam0 runs at 119.96 fps. The USB camera (1bcf:0b15) runs at 19.77 to 20.67 fps.
- Copies: only `pisp-be-input` counts. The other three sites stayed at 0 through every item.

Raw lines before item 1, shortened:

```
camera lemnos:cam0-sensor state=streaming owner=native starts=1 frames=366819 readers=0 measured=119964 keep=2 kept=2 buffers=9 reserve=7 mode=0 format=pBAA bits=10 mode_reason=exact … isp_refused=0 isp_readers=0/2
camera usb:xhci-hcd.1-1 state=streaming owner=v4l2 starts=1 frames=61957 skipped=29764 readers=2 measured=19769 keep=2 kept=2 buffers=4 reserve=2 mode=- format=- bits=- mode_reason=- isp=none
```

### 1. stereo_source: FAIL

Setup: `left_socket` was cam0's isp1 and `right_socket` the USB camera. `max_skew_ns` 4000000,
`latest` true, `wait_ms` 0, and each output went into a `styx.second`.

Pairing, over 60 s:

- delivered was 0.02/s (6 pairs in about 3 min), against 20.7/s from the USB camera.
- left_dropped was 122/s and right_dropped 20.5/s: every right frame was dropped.
- reconnects stayed at 0.
- On the few pairs that formed, skew_ns averaged 1.01 ms, max 3.25 ms.

Clock check: both `frame` reads sent in one write, five times (cam0 / USB, ns):

```
2981824024627 / 2981759242000
2982224131998 / 2982159250000
2982640927540 / 2982559263000
2983057704063 / 2983023261000
2983474489290 / 2983423263000
```

Both cameras are on one clock. The USB stamp has microsecond resolution. The USB camera's newest
frame is 34 to 81 ms older than cam0's newest. cam0 keeps 2 buffers, about 16 ms at 120 fps, so
the cam0 frame from a USB frame's moment is gone by the time the USB frame lands. The pairs don't
thin out; they never form.

`wait_ms` 0 busy-spins:

- The source steps 1.84 M times/s, and daedalusd uses 26.8% of the board, one whole core.
- Board CPU averaged 40.17 (P99 52.99), against 18.43 at idle. styx-service was at 3.03.

Brownouts:

- USB camera stopped for 10 s, then started: no fault. reconnects went 0→1, and right frames were
  back 2 to 4 s after the start. cam0 stayed at 119.97 throughout, with readers 0, kept 2,
  buffers 9, reserve 7 and isp_refused 0.
- cam0 stopped for 10 s, then started: no fault. reconnects went 1→2, left frames were back 2 to
  4 s after the start, and apriltag-live returned to 120.

Readers left behind after a source goes away:

- cam0's isp_readers was 0/2 before item 1 and 0/9 just before cam0 was stopped. The restart reset
  it to 0/2.
- The USB camera still showed readers=2 25 s after the stereo run stopped, with no graph reading
  it.
- After HeliOS's own stereo-depth-live (a `styx.source` on the USB socket) stopped, the USB camera
  still showed readers=1.
- A camera restart clears these counts.

### 2. USB UVC beside CSI: PARTLY

Config: backends native and v4l2, force=native for cam0. `[default_preview]` was `fps_milli=15000`,
`max_width=640`, `quality=60`, `max_bytes=98304`. Both cameras were streaming.

Mode report: FAIL.

- The USB camera's line says `mode=- format=- bits=- mode_reason=-`. The `frame` line has no format
  either.
- `modes` offers: 0 1280x480 MJPG 30, 1 2560x720 MJPG 30, 2 640x240 MJPG 30, 3 1280x480 YUYV 15,
  4 2560x720 YUYV 5, 5 640x240 YUYV 30.
- At 20.2 fps the stream can only be MJPG, or 640x240 YUYV.

Devices: PASS. styx-service has exactly one device open, `/dev/video0`, driver uvcvideo (3-1:1.0).
No rp1-cfe or pispbe node is open.

Preview over Orion for 60 s: FAIL on rate.

- preview_achieved_fps was 10.00 against the 15 asked for: a 20.2 fps source gives every other
  frame.
- preview_encode_us was 1676, so frames were re-encoded, not passed through. A 640 `max_width`
  under a 2560-wide MJPG needs a re-encode.
- preview_bytes_per_sec was 215964, about 21586 B per frame.
- The watcher measured 10.08 fps, with gaps P50 100 ms, P99 101 ms, max 106 ms.
- CPU while watched: board 19.75 avg (P99 33.08), styx-service 3.91. Unwatched: board 18.61,
  styx-service 3.50.

Hotplug in software (USB 3-1 `authorized=0` for 10.5 s, then 1): PASS.

- The entry stayed and went to `state=retrying`.
- It was streaming within 2 s of the replug, and the preview resumed on the same topic
  (preview_sent 1318→1333 at +2 s). starts stayed at 2.
- cam0 delivered 1253 frames in the 10.5 s, measured 119.96, with discontinuities 0 and
  isp_refused 0. No per-frame gap trace was taken.

### 3. mjpeg_source: PASS on delivery, with notes

Setup: url `http://127.0.0.1:5800/stream.mjpg` (HeliOS's stream, 119.9 fps, about 13 KB a frame),
grey, `latest`, `wait_ms` 16, feeding `eidos:detectors.apriltag_pose`.

Over 60 s:

- delivered 122.0/s, with decode_errors 0, dropped 0 and faults 0.
- apriltag_pose ran at 120/s: detect avg 0.31 ms, step P99 0.72 ms. No tag was in view.
- MJPEG In step time: avg 7.98, P50 7.86, P99 9.44, max 13.8 ms. Most of that is waiting for the
  next frame at 8.3 ms, not decoding. The sheet's "P99 under one frame period" counted the wait,
  and the wait alone is a frame period.
- CPU: board 30.13 avg (P99 42.6). styx-service used 8.82, the 120 fps encode of the stream it
  serves. daedalusd used 7.79.

Offline (graph on an unserved port for 20 s, then a forwarder to the stream started):

- Step time avg 16.08, P99 15.7, max 16.65 ms: PASS. No fault.
- Frames were back 4 to 5 s after the server came up: PASS.
- reconnects stayed at 0 throughout, because failed connects aren't counted.

Other findings:

- A plain `daedalus-ctl stop` hung for more than 120 s after the forwarder went away. `--immediate`
  stopped it.
- `daedalus-ctl reload <run> <graph>` with only `url` changed answered "reload panicked in the
  host: invalid node id". HeliOS has reported this to Daedalus.

### 4. TDN blip: not applicable

Raze #2 has one CSI sensor (OV9782 on cam0), and the USB camera has no ISP.

All the test graphs were deleted afterwards. Raze #2 runs apriltag-live alone until it is
reflashed to dev.1223.
