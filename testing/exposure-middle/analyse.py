#!/usr/bin/env python3
"""Board proof of the exposure-middle stamp: where each frame's exposure really was, against the
time Styx gave the frame.

    analyse.py trace.csv pulses.csv [--margin-us 1500] [--light-delay-us 0]

trace.csv  `styx-measure read --trace ... --roi x,y,w,h` on cam0 (columns id, capture_ns,
           reader_ns, sensor_ns, exposure_us, roi_mean_milli), the region on the LED.
pulses.csv the LED's edges: `before_ns,after_ns,level` per line (CLOCK_MONOTONIC before and after
           the write that set the light to `level`, 1 on, 0 off).
--light-delay-us how long after the write the light changes (an addressable LED shows a new
           colour only after its whole frame of data and its reset time): added to every edge.

Global shutter: a frame exposed over [s, e] that an edge at T falls inside is lit for the part of
[s, e] after T (rising) or before it (falling). Its region mean, between the dark and the lit
level, is that fraction f, so the exposure's middle is T + f*E - E/2 (rising) or T - f*E + E/2
(falling). The error is Styx's frame time less that middle: 0 when the stamp is right. The fixed
part of the error (the same at every exposure) is what `[timing]` in the sensor's tuning lacks; a
part that grows with the exposure says the exposure/2 term is wrong.
"""
import csv
import statistics
import sys


def load(path):
    with open(path, newline="") as f:
        return list(csv.DictReader(f))


def main(argv):
    if len(argv) < 3:
        print(__doc__)
        return 2
    margin_ns = 1_500_000
    if "--margin-us" in argv:
        margin_ns = int(float(argv[argv.index("--margin-us") + 1]) * 1000)
    light_delay_ns = 0
    if "--light-delay-us" in argv:
        light_delay_ns = int(float(argv[argv.index("--light-delay-us") + 1]) * 1000)
    frames = [r for r in load(argv[1]) if r["roi_mean_milli"]]
    with open(argv[2]) as f:
        edges = [tuple(int(x) for x in line.split(",")) for line in f if line[0].isdigit()]
    edges = [(b + light_delay_ns, a + light_delay_ns, lv) for b, a, lv in edges]
    edges.sort()
    if not frames or not edges:
        print("no frames with a region mean, or no edges")
        return 1

    def level_at(t):
        level = None
        for before, after, lv in edges:
            if after <= t:
                level = lv
            else:
                break
        return level

    def edges_in(lo, hi):
        return [e for e in edges if lo <= e[0] and e[1] <= hi]

    # The dark and lit levels: frames with no edge anywhere near them.
    dark, lit = [], []
    for r in frames:
        c, half = int(r["capture_ns"]), int(r["exposure_us"]) * 500
        if edges_in(c - 2 * half - margin_ns, c + 2 * half + margin_ns):
            continue
        lv = level_at(c)
        if lv is not None:
            (lit if lv else dark).append(int(r["roi_mean_milli"]))
    if len(dark) < 3 or len(lit) < 3:
        print(f"too few clear frames: {len(dark)} dark, {len(lit)} lit")
        return 1
    d, l = statistics.median(dark), statistics.median(lit)
    print(f"levels (thousandths): dark {d:.0f} (n={len(dark)}), lit {l:.0f} (n={len(lit)})")
    if l - d < 20_000:
        print("the LED lifts the region by less than 20 of 255: move the region or the LED")
        return 1

    by_exposure = {}
    for r in frames:
        c, e_ns = int(r["capture_ns"]), int(r["exposure_us"]) * 1000
        inside = edges_in(c - e_ns // 2 - margin_ns, c + e_ns // 2 + margin_ns)
        if len(inside) != 1:
            continue
        before, after, lv = inside[0]
        t = (before + after) / 2
        f = min(1.0, max(0.0, (int(r["roi_mean_milli"]) - d) / (l - d)))
        if not 0.02 < f < 0.98:
            continue  # the edge was outside the exposure (or too near its end to place)
        middle = t + f * e_ns - e_ns / 2 if lv else t - f * e_ns + e_ns / 2
        by_exposure.setdefault(int(r["exposure_us"]), []).append(
            (c - middle, (after - before) / 2, int(r["sensor_ns"]) - c)
        )
    if not by_exposure:
        print("no frame had an edge inside its exposure")
        return 1
    print("exposure_us  frames  error median/min/max (us)  edge bound (us)  stamp step (us)")
    fixed = []
    for exposure, rows in sorted(by_exposure.items()):
        err = [x[0] / 1000 for x in rows]
        bound = max(x[1] for x in rows) / 1000
        step = statistics.median(x[2] for x in rows) / 1000
        fixed.append(statistics.median(err))
        print(
            f"{exposure:>11}  {len(rows):>6}  {statistics.median(err):>8.1f} / {min(err):.1f} / "
            f"{max(err):.1f}  {bound:>15.1f}  {step:>15.1f}"
        )
    print(
        f"fixed part: {statistics.median(fixed):.1f} us (the frame time is this much after the "
        f"exposure's middle); spread across exposures {max(fixed) - min(fixed):.1f} us"
    )
    print("Styx's time is later than the middle by the fixed part: add it to [timing] (stamp_delay_ns)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
