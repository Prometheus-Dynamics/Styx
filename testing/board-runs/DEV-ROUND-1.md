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

Write them under this file's name in `testing/board-runs/` (heliOS head, slot name, raw `camera`
lines, numbers), and send Styx the path.
