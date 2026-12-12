# Board proof: a frame's time is its exposure's middle (Raze cam0)

Since 725d227c, a native frame's time (the lease's, `sensor_timestamp_ns` and the `Exposure` hop)
is set to the middle of its exposure. Styx works it out from the receiver's frame-start stamp
(kept as the `Sensor` hop), the exposure in force, the line time and the sensor's `[timing]`
facts in `data/tuning/ov9782.toml`. The two fixed parts there, `exposure_end_lines` and
`stamp_delay_ns`, are 0: nothing Styx holds gives them. This run measures what they should be,
and so whether the stamp is right. Until it runs, the stamp is untested on board.

## Method: a light step of known time, seen through the global shutter

Every row of the OV9782 is exposed over the same window [s, e]. Suppose an LED in a dark scene
switches on at a time T inside that window. The frame then integrates light only over [T, e], so
its mean in a region on the LED lies between the dark level and the lit level by the fraction
f = (e − T) / E, where E is the exposure.

- Rising edge (on): the middle is T + f·E − E/2.
- Falling edge (off): the middle is T − f·E + E/2.

Each frame an edge falls inside places its own exposure's middle on `CLOCK_MONOTONIC`, to within
the bound on T plus the level noise times E. The error is Styx's frame time less that middle.

- An error that is the same at 1, 4 and 8 ms of exposure is the fixed part `[timing]` lacks. It
  goes into `stamp_delay_ns` (positive: Styx's time is late).
- An error that grows with E says the E/2 term is wrong. A shutter that is not global would do
  that.

The LED blinks at a rate unrelated to the frame rate (7.3 Hz). Its edges therefore fall at every
phase of the exposure, so each run gives tens of placed frames per exposure.

## Needs

### The light: the Raze's own front ring, on a white card (no wiring)

The Raze is a closed case with no GPIO header, so nothing is wired. The pulse source is the light
already fitted around the lens:

- **LED:** the front status ring, 16 SK6812-EC20 RGB LEDs around the OV9782, on GPIO13 through
  the `ws2812-pio` driver (`/dev/leds0`). Lemnos's board file names it `status-ring` (Atlas
  `devices/raze/gaia/assets/rootfs/etc/lemnos/board.toml`).
- **Pin:** none to connect. It is the ring's own data line, GPIO13, driven only by lemnosd.
- **Colour and level:** all 16 LEDs full white (255, 255, 255) for "on", all 0 for "off". At 255
  the SK6812's own PWM is on for the whole cycle, so a lit LED does not flicker.
- **Where to put things (the user's hands, once):**
  - A matte white card (plain printer paper on card stock is enough), flat, square to the lens,
    3 cm in front of the case's front face, filling the picture.
  - The whole rig in the dark: a dark room, or a box over the Raze and the card. With the ring
    off, the frame must read near black.
  - Nothing touches the lens or the ring.
  - The ring lights the card, and the card fills the frame, so the region (step 1) can be
    anywhere in the middle of the picture.
- **HeliOS off the ring for the run:** `PUT /v1/device/leds` with `{"enabled": false}` on
  helios-api releases the ring to lemnosd's default. Put `{"enabled": true}` back in step 6.

### The writer: Lemnos, stamped

Styx never drives the ring. Lemnos drives it, and gives each edge's time:

- **What is asked of Lemnos:** a ring write of all-on or all-off, at 7.3 Hz (unrelated to the frame
  rate) for the run's length. Each write is stamped on `CLOCK_MONOTONIC` immediately before and
  after the write, and the stamps are given as `pulses.csv`, one `before_ns,after_ns,level` line
  per edge.
- **The light's own delay after the write:** an SK6812 shows a new colour only when the line has
  been low for its reset time, after the whole frame of data. For 16 LEDs at 800 kHz that is
  16 × 24 × 1.25 µs = 480 µs of data, plus the reset time (80 µs or more), after the PIO starts
  sending. Lemnos is asked for that figure as it is for its driver (when the write returns, against
  when the first bit leaves). `analyse.py --light-delay-us <D>` moves every edge by it.
- **The bound:** half the before-to-after time of a write, plus how well the light delay is known.
  10 µs or better is wanted. A write that returns before the data has gone out leaves the delay
  to Lemnos's figure.
- **A check the run makes on itself:** if the SK6812 waited for its PWM cycle (about 0.9 ms)
  before showing a new colour, the errors at one exposure would scatter over up to 0.9 ms
  instead of a few µs. `analyse.py` prints each exposure's min and max: a scatter of that size
  says the ring cannot be used at this bound. The fallback is the green status LED on top of the
  case (the CM5 activity LED, a plain LED on a GPIO), seen through a small mirror in front of the
  lens tilted so the camera sees its own top face. Lemnos would drive it the same way.

### The rest

- **Camera:** fixed gain, manual exposure, AE off, so the region's level depends on the light
  alone.
- **Tools.** `styx-measure` from 725d227c or later, for `--trace` with `--roi`. The static
  aarch64-musl build is described in `testing/multi-mjpeg/RUN-SHEET.md`. Also this folder's
  `analyse.py`, run on the PC.
- **Slot.** The usual board locks (`flock /run/lock/raze-gpu.lock`,
  `/run/lock/board-gpu.lock`). Scratch goes under `/run/expmid`. Nothing needs restarting.

## Steps

0. **Before you start.**
   - Check the installed `ov9782.toml` has `[timing]` (`/etc/styx/tuning` or the bundled copy).
     Without it the frames carry no `Exposure` hop and this run cannot test anything.
   - Note the service's tuning path in the results.
1. **Pick the region.**
   - Have Lemnos set the ring all-on, take one frame, and check that the card is lit evenly in
     the middle of the picture and is not clipped (below 255 at the exposures of step 3; lower
     the ring's white below 255 only if it clips at 8 ms, and then watch for the PWM scatter).
   - The region: x in bytes across, y in rows down, in the raw plane (at RAW8 one byte is one
     pixel). `600,380,80,40` is the middle of a 1280x800 frame.
2. **Set the camera.**
   - `set cam0 gain 1000 0` and `set cam0 exposure 1000 0` on the control socket. A manual value
     holds the AE loop.
   - Check that `controls cam0` shows both manual, and that the `list` line's `isp_3a=` shows
     `manual` or `none`, not `ae`.
3. **Run, at each exposure.**
   - Exposures: 1000, 4000 and 8000 µs at 60 fps. At each, start Lemnos's ring pulser for 30 s,
     and alongside it:

     `styx-measure read --socket <cam0 socket> --seconds 25 --trace /run/expmid/trace-<E>.csv --trace-frames 2000 --roi <x>,<y>,<w>,<h>`

   - Then change the exposure with `set cam0 exposure <E> 0` and repeat.
   - Keep each `pulses-<E>.csv` beside its trace.
4. **Analyse, on the PC.** Join the three traces and the three pulse files, then run:

   `testing/exposure-middle/analyse.py trace.csv pulses.csv --light-delay-us <Lemnos's figure>`

   It prints:
   - the dark and lit levels;
   - per exposure: the frames placed, the error's median/min/max, the edge bound, and Styx's
     step from the receiver's stamp;
   - the fixed part.
5. **Result.**
   - If the fixed part is more than 2 µs from 0, put it in `[timing]` (`stamp_delay_ns`, plus
     whole lines into `exposure_end_lines` if it is over one line), rebuild, and run step 3 once
     more. The fixed part should then read within the edge bound of 0.
   - Commit the traces, pulses and the analysis output under `testing/board-runs/`.
6. **Clean up.** Remove `/run/expmid`, set exposure and gain back (`set cam0 exposure auto 0`,
   `set cam0 gain auto 0`), give the ring back to HeliOS (`{"enabled": true}`), take the card
   away, and release the locks.

## What a pass is

- At every exposure, the median error is within the edge bound plus 5 µs of 0, after step 5's
  correction if one was needed.
- The spread across exposures is within 5 µs, so the E/2 term holds.
- Step 4 placed at least 10 frames per exposure.

## Checked on the PC (not a board result)

`analyse.py` was checked on a synthetic trace. That trace had frames at 60 fps, exposures of 1, 4
and 8 ms, a 7.3 Hz LED with ±2 µs edges, level noise of 0.3 of 255, and Styx's time set 37 µs
after the true middle. The analysis gave medians of 36.9, 38.9 and 38.8 µs and a fixed part of
38.8 µs, with a spread across exposures of 2.1 µs.
