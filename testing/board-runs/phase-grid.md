# Shared grid on Raze #1, 2026-12-12

The saved cam0 comparison showed no improvement with phase lock. These are the two
180-second summaries from the same temporary service (`24ea64ff`) and the exact primary
frame socket. The earlier service and the failed run that matched two sockets are excluded.
The measurement tool sent `phase lemnos:cam0-sensor shared 8333333`. The camera was
configured for 1280×800, 120 fps and automatic exposure.

| Saved result | Lock off (`cam0-off2`) | Lock on (`cam0-on`) |
| --- | ---: | ---: |
| Settle time (s) | 1 | 10 |
| Frames / skipped | 21,594 / 0 | 21,594 / 0 |
| Matching exposure stamps | 0 | 0 |
| Median frame period (µs) | 8,335.777 | 8,335.704 |
| Absolute grid error p50 (µs) | 1,985.0 | 2,077.7 |
| Absolute grid error p99 (µs) | 4,122.2 | 4,126.8 |
| Worst absolute grid error (µs) | 4,166.6 | 4,166.7 |
| Range of wall minus monotonic time (µs) | 3,059.1 | 85.0 |

The service acknowledged the request and ended the on interval still slewing, with
an error of −1,468 µs and 11,695 reported steps. The final command acknowledged lock
off. The record does not establish restoration of the temporary service override.

## What the summaries leave open

- The configuration named `ov9782.toml`. The original service revision `fa084507`
  shipped that file without `[timing]`. The recorded binary swap does not show a tuning
  update. A file without timing leaves native frames at the receiver stamp. The old
  `mid_exposure` count alone cannot distinguish this from missing or mismatched metadata.
- A correction requested for frame N can land on N + 1 when the receiver is ahead.
  Scheduling the return to the original length for N + 1 then cancels that correction.
  A busy sensor could also contribute a step to the count without taking it. The saved
  summaries do not show individual control landings or available exposure margin.
- Both errors approach half a grid period (4,166.7 µs). The wall offset range on a single
  board does not measure synchronization between boards. No cross-board exposure error
  can be inferred from these runs.

## Local reproduction

[phase_pair.rs](../../crates/camera/native-run/src/phase_pair.rs) uses the two median
periods as independent camera clocks. It starts them on opposite sides of the same
grid point at the two p99 error magnitudes. Each clock advances according to the frame
length the sensor double accepted. The two exposures, clock origins, busy requests
and one-frame write lag are synthetic. This uses summary data from one board.

With timing enabled on both cameras, the largest difference between the two exposure
middles over frames 160–399 was 11.214 µs. The largest individual grid errors were
14.304 and 11.628 µs. The controller can still report `slewing` on frames outside
one line (9.1 µs). Without timing on the second camera, the published times can agree
within four lines even while the two exposure middles differ by over 1.9 ms.
Check `Hop::Exposure` on both streams before interpreting the pair error.

The individual control and socket checks are in
[frame_rate.rs](../../crates/camera/native-controls/tests/frame_rate.rs) and
[sync.rs](../../crates/tools/measure/tests/sync.rs).

## HeliOS prerequisite · untested on board

The native `lemnos:cam0-sensor` profile selects `ov9782.toml`. The Raze recipe installs
[the tuning file](../../data/tuning/ov9782.toml) at `/etc/styx/tuning/ov9782.toml`.
That selected file must include `[timing]` with `shutter = "global"`,
`exposure_end_lines = 0` and `stamp_delay_ns = 0`. The zeros remain uncalibrated.
An older file there takes precedence over bundled timing. The service reads it
when the camera opens.

The shared-grid command also needs a service with shared-grid support and the
feedback fixes, plus `phase_lock = true` under `[camera."lemnos:cam0-sensor"]`.
The December 12 HeliOS pin `e50e9955` includes the timing table but predates the
shared command. The default Raze profile leaves phase lock off. A board comparison
still needs matching exposure counts, actual frame-length changes and clock skew
measured between the boards.
