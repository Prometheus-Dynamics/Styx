# Run sheet: one Raze, cam0 and two or three MJPEG USB cameras at once

What this answers: how many cameras one Raze takes at once (its own CSI camera, `cam0`, plus USB
cameras), at what sizes and rates, and what limits it: USB bandwidth, decode, or memory. Every
figure in it is measured on the Raze it names. Untested on board until this runs.

The PC side of the same question is in [`PC-RESULTS.md`](PC-RESULTS.md). Those are PC numbers,
from cameras replayed from JPEG files, and never stand in for a Raze's.

## What it needs

- One Raze on its bench supply with the image that carries Styx `dev` at or after `bb6a5930`.
  Older images still work for pass 1, but `--decode` and `styx-measure decode` need that rev.
- `cam0` (the CSI camera) streaming, as the image runs it.
- Two or three USB cameras that give **MJPG at 1280x720 and 30 fps**. Three of one model keep
  the counts clean; one other model as a fourth is a plus. The ones known here:
  - the Creative Live! Cam Sync V3 (`041e:40a3`): MJPG 30 fps up to 2560x1440 (H5);
  - the USB stereo camera (`1bcf:0b15`): MJPG 2560x720 at 30 fps.

  A camera that only gives YUYV at 1280x720 (10 fps on the Creative) answers a different
  question; leave it out.
- If a camera also offers MJPG 1920x1080 at 30 and 640x480 at 30, step 6 uses those sizes too.
- The user's hands to plug the cameras in: one at a time, into named ports.
- A bench slot. Take `/run/lock/raze-gpu.lock` and `/run/lock/board-gpu.lock` (`flock`) for the
  whole run.
- Rules for the run:
  - Never stop or restart `lemnosd`, never reboot.
  - Write nothing outside `/run`; this run uses `/run/multi/`.
  - Stop only processes you started, by their PID.
  - No PiSP back-end test runs beside it. Reading `cam0`'s frames as HeliOS does is not one.

Tools, copied to `/run/multi/` by the way board runs carry tools:

- `styx-measure`, static `aarch64-unknown-linux-musl`, built from `bb6a5930` or later:

  ```
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    cargo build --release --target aarch64-unknown-linux-musl -p styx-measure
  ```

  It decodes with zune-jpeg only: a static musl binary links no libturbojpeg.
- Three folders of 30 JPEG images each for step 6: 640x480, 1280x720 and 1920x1080, about 2, 5 and
  10 MB. Make them with ffmpeg as the PC run does:

  ```
  ffmpeg -f lavfi -i "testsrc2=size=1280x720:rate=30,noise=alls=12:allf=t" \
    -frames:v 30 -q:v 5 1280x720/f%03d.jpg
  ```

Below, `M=/run/multi/styx-measure` and `C=/run/styx/control.sock`.

## Steps

### 0. The bus layout (first, before any camera is plugged in)

```
lsusb -t
lsusb
for d in /sys/bus/usb/devices/usb*; do echo "$d $(cat $d/speed) $(cat $d/product)"; done
uname -a; cat /proc/device-tree/model; free -m
```

Record all of it whole. Then plug the cameras in one at a time and run `lsusb -t` after each,
noting which port (the case's label: USB-C 1, USB-C 2, USB-A) put it on which bus and at which
speed: 480M is USB 2 high speed, 5000M is USB 3. This becomes a board fact: which of the Raze's
three ports share a bus. Spread the cameras so that no two share a bus where the ports allow it.
Where two must share one, say which.

### 1. Baseline: cam0 alone

With no USB camera streaming (none plugged in, or `stop <id>` for each), over 60 s:

- the board's CPU from `/proc/stat` each second (AVG / P50 / P90 / max, as a share of all 4
  cores);
- `styx-service`'s CPU;
- `cam0`'s line from `list` on `$C` (`measured=` should be about 119.9).

Record the `camera` lines whole.

### 2. Each USB camera to MJPG 1280x720 at 30

For each USB camera id (`usb:<port>` from `list`):

```
echo "modes <id>" | socat - UNIX-CONNECT:$C
echo "mode <id> 1280x720@30 MJPG" | socat - UNIX-CONNECT:$C
```

Record the answer. `err` with "No space left on device" (ENOSPC) at stream-on is the USB
bandwidth limit: uvcvideo reserved the bus's isochronous room for the cameras already on it.
Record which camera, which bus, and what was already streaming on that bus. Also record `dmesg`
lines from `uvcvideo` and `xhci` since the camera was plugged in.

### 3. Pass 1: one reader per camera, no decode

With N = 1, 2, then 3 USB cameras streaming (and cam0), one `styx-measure read` per USB camera,
all at once, for 30 s:

```
P=$(pidof styx-service)
for k in ...; do
  $M read --socket <socket= of camera k> --seconds 30 --control $C --service-pid $P \
    --report /run/multi/n$N-off-cam$k.json > /run/multi/n$N-off-cam$k.txt &
done; wait
```

Alongside it, record the board's CPU each second for the same 30 s. Per camera, record:

- `rate.measured_reader_fps` and `rate.measured_service_fps`;
- `frames.skipped_by_ring` and `frames.gaps`;
- `cpu.reader_ns_per_frame`;
- `memory.reader_end`.

For the whole run, record:

- the board's CPU (AVG and max);
- `styx-service`'s CPU (`cpu.service_total_ns` over the wall time);
- `styx-service`'s RSS (`memory.service_end`);
- `cam0`'s `measured=`, before and after.

### 4. Pass 2: the same, each reader decoding

As step 3, with `--decode zune` added to every reader, and `-off-` changed to `-zune-` in the file
names. Record also `decode.time_ns` (median, p99, max), `decode.errors`, and whether every
camera still holds 30 fps or the readers fall behind (`skipped_by_ring` growing). Watch the board's
temperature too: `vcgencmd measure_temp` if the image has it, else
`/sys/class/thermal/thermal_zone0/temp`.

### 5. Four, if a fourth camera is there

Repeat steps 3 and 4 with four USB cameras plus cam0, or stop at the first refusal from step 2
and record it.

### 6. Decode cost without cameras

On one core, nothing else of this run going:

```
taskset -c 3 $M decode /run/multi/640x480 --rounds 10
taskset -c 3 $M decode /run/multi/1280x720 --rounds 10
taskset -c 3 $M decode /run/multi/1920x1080 --rounds 10
```

Record the output whole: decode ms (min / median / p99 / max), CPU per decode, and decodes a
second on one core.

### 7. Clean up

Kill only the readers this run started, by PID, and then `rm -rf /run/multi`. Put each camera back
to the mode it had in step 0 (`mode <id> <W>x<H>@<fps> <format>`), or leave it on automatic as
the image does. The cameras may stay plugged in.

## Results

Per pass, a row for each N:

| N USB | decode | each camera fps (reader) | skipped | reader ms/frame | decode median ms | board CPU AVG / max % | styx-service CPU % of one core | service RSS MiB | cam0 fps |
|---|---|---|---|---|---|---|---|---|---|

Then:

- The bus layout, from step 0.
- Any refusal, from step 2.
- The decode bench, from step 6.

## What to expect (not measured; check it)

- MJPEG is passed on as bytes. Styx decodes nothing unless a reader asks, so pass 1 should cost
  little per camera beyond the USB transfer.
- In pass 2 the decode is the cost. The PC's zune decode of a 1280x720 frame is about 3.6 ms on
  one core (PC number). An A76 at 2.4 GHz is slower, so at 30 fps one camera's decode might take a
  fifth to a quarter of one core. Measure it.
- The first limit is more likely USB than CPU:
  - uvcvideo reserves isochronous bandwidth for each camera's stream at stream-on, at the
    alternate setting the camera asks for;
  - USB 2 high speed gives periodic transfers at most 80% of a microframe, about 48 MB/s for the
    whole bus;
  - one camera's endpoint may ask for up to 3 x 1024 bytes a microframe (24.6 MB/s), and an MJPG
    camera often asks for that whatever it sends.

  So the second or third MJPG camera on one USB 2 bus may be refused (ENOSPC) even though their
  bytes would fit. A 1280x720 MJPG frame is 100 to 250 KB, so 3 to 8 MB/s at 30 fps.
- Memory is small. A USB camera has 4 to 8 buffers (`buffers=` in `list`), each of the driver's
  largest frame (for MJPG 1280x720, often 1.8 MB), so 7 to 15 MB a camera, plus a decoding
  reader's four 2.7 MB RGB24 pictures. Record the RSS to check.
