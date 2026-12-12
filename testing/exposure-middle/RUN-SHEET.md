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

- **Pulse source.** An LED, with its resistor, driven by a free GPIO line of the Raze itself,
  whose edge times are taken on the board's `CLOCK_MONOTONIC` immediately before and after the
  write that sets the line. The bound on T is half that interval; the analysis prints it.
  - Wiring the LED and choosing a free pin needs the user's hands.
  - Driving a GPIO is Lemnos's, so the writer is a Lemnos line write that returns
    (before_ns, after_ns). This is to ask Lemnos; Styx does not write GPIO.
  - The output is `pulses.csv`, one `before_ns,after_ns,level` line per edge.
  - Needed: edges at 7.3 Hz for the run's length, and a bound of 10 µs or less.
- **Scene.** The LED in the picture, the rest dark (a box or a dark room). Fixed gain, manual
  exposure, AE off, so the region's level depends on the light alone.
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
1. **Find the LED in the picture.**
   - Take one frame with the LED held on, and pick a region inside its image: x in bytes across,
     y in rows down, in the raw plane.
   - At RAW8 one byte is one pixel. Keep the region to about 16x8, inside the LED's spot.
2. **Set the camera.**
   - `set cam0 gain 1000 0` and `set cam0 exposure 1000 0` on the control socket. A manual value
     holds the AE loop.
   - Check that `controls cam0` shows both manual, and that the `list` line's `isp_3a=` shows
     `manual` or `none`, not `ae`.
3. **Run, at each exposure.**
   - Exposures: 1000, 4000 and 8000 µs at 60 fps. At each, start the pulser for 30 s, and
     alongside it:

     `styx-measure read --socket <cam0 socket> --seconds 25 --trace /run/expmid/trace-<E>.csv --trace-frames 2000 --roi <x>,<y>,<w>,<h>`

   - Then change the exposure with `set cam0 exposure <E> 0` and repeat.
   - Keep each `pulses-<E>.csv` beside its trace.
4. **Analyse, on the PC.** Join the three traces and the three pulse files, then run:

   `testing/exposure-middle/analyse.py trace.csv pulses.csv`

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
6. **Clean up.** Remove `/run/expmid`, set exposure and gain back (`set cam0 exposure auto 0`, `set cam0 gain auto 0`),
   and release the locks.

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
