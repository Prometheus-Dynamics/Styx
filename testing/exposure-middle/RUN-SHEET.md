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
- **Colour and level: the least light that works, capped at 10% of full white.** The bench rule
  keeps the LEDs dark during board work: full white on all 16 draws close to 1 A at 5 V, and the
  supply browns out. So "on" is a few LED channels, and "off" is all 0.
  - **Dim by count, never by level.** A channel below 255 is dimmed by the SK6812's own PWM
    (about 1.1 kHz): the light comes in pulses about 0.9 ms apart, and an edge's place inside the
    exposure is lost by up to a pulse period, which is far beyond this run's 10 µs. A channel at
    255 is lit for the whole cycle and does not flicker. So "on" is a number of channels at 255
    with all the others at 0, never a level between.
  - **The smallest step** is one channel of one LED: 1/48 of full white, 2.1%. That is the floor;
    nothing between 0 and that is steady light.
  - **The steps:** green of LED 0 (2.1%), then green of LEDs 0 and 8 (4.2%), then green of LEDs
    0, 4, 8, 12 (8.3%). That is the cap: a fifth channel would pass 10%. Green is the brightest
    per milliamp of the three.
  - **Current:** about 20 mA per channel at 5 V, from the ~1 A of full white over 48 channels
    (an estimate, not measured). That is about 20 mA at the first step and 80 mA (0.4 W) at the
    cap, on top of the ring's idle draw. Step 1 measures it.
- **Where to put things (the user's hands, once):**
  - A matte white card (plain printer paper on card stock is enough), flat, square to the lens,
    3 cm in front of the case's front face, filling the picture.
  - The whole rig in the dark: a dark room, or a box over the Raze and the card. With the ring
    off, the frame must read near black.
  - Nothing touches the lens or the ring.
  - The lit LEDs light the card, and the card fills the frame. The region (step 1) goes where the
    card is brightest.
- **HeliOS off the ring for the run:** `PUT /v1/device/leds` with `{"enabled": false}` on
  helios-api, so HeliOS draws nothing on it. lemnosd's default look must also be dark (all 0)
  between pulses. It stays off after the run (step 6).

### The writer: Lemnos, stamped

Styx never drives the ring. Lemnos drives it, and gives each edge's time:

- **What is asked of Lemnos:** a ring write of the chosen "on" (step 1's channels at 255, all
  others 0) or all 0, at 7.3 Hz (unrelated to the frame rate) for the run's length. The light is
  on half the time, so the average draw is half the step's. Each write is stamped on `CLOCK_MONOTONIC` immediately before and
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
  before showing a new colour even at 255, the errors at one exposure would scatter over up to
  0.9 ms instead of a few µs. `analyse.py` prints each exposure's min and max: a scatter of that size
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
1. **Set the light, and pick the region.** Camera at 1000 µs and gain 1000 (step 2's
   settings), ring dark.
   - Take a frame dark, then have Lemnos light the first step (green of LED 0 at 255), take a
     frame lit, and set the ring dark again. Use `styx-measure read --trace ... --roi` for a few
     frames each way, or one raw frame each way.
   - The region: x in bytes across, y in rows down, in the raw plane (at RAW8 one byte is one
     pixel), 80x40 where the lit frame is brightest. `600,380,80,40` is the middle of a 1280x800
     frame.
   - **Clear** means the region mean lit less dark is at least 20 (of 255, RAW8) at 1000 µs.
     If not, take the next step (two channels, then four) and check again. Stop at the first
     step that is clear. Never go past four channels (8.3%).
   - Not clear at four channels: keep four, and raise the analogue gain (`set cam0 gain <milli>
     0`) instead, up to the mode's maximum, until it is. Gain costs no power.
   - Also check the lit region mean at 8000 µs stays below 240 (not clipped). If it clips, go
     back one step or lower the gain.
   - **Current:** read the board's power monitor (lemnosd's `power` device, INA238) with the
     ring dark and then held at the chosen step for 2 s. Write both readings, and the step and
     gain chosen, in the results. If the difference is above 100 mA, stop and say so: the
     estimate above is wrong and the step is too bright for the bench rule.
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
6. **Clean up.** Set the ring dark (all 0) and check that it is. Remove `/run/expmid`, set exposure
   and gain back (`set cam0 exposure auto 0`, `set cam0 gain auto 0`), take the card away, and
   release the locks. Leave HeliOS's ring setting off (`enabled: false`): the bench rule keeps
   the LEDs dark during board work. The coordinator turns it back on when board work is over.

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
