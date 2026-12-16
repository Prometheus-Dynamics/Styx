"""Summaries for scale.sh: one row per run from styx-measure's reports, then a Markdown table.

  summarize.py row <run dir> <cameras> <decoder> <service ticks> <wall ns> <cores>
  summarize.py table <rows.tsv> <images> <cores list> <cores>
"""

import glob
import json
import os
import sys

TICK_NS = 1e9 / os.sysconf("SC_CLK_TCK")


def row(run, n, decode, service_ticks, wall_ns, cores):
    reports = [json.load(open(p)) for p in sorted(glob.glob(os.path.join(run, "r*.json")))]
    fps = [r["rate"]["measured_fps"] or 0.0 for r in reports]
    skipped = sum(r["frames"]["skipped_by_ring"] for r in reports)
    delivered = sum(r["frames"]["delivered"] for r in reports)
    reader_ns = sum(r["cpu"]["reader_total_ns"] or 0 for r in reports)
    medians = [r["decode"]["time_ns"]["median"] for r in reports if r["decode"]]
    errors = sum(r["decode"]["errors"] for r in reports if r["decode"])
    wall = int(wall_ns)
    service_ns = int(service_ns_of(service_ticks))
    total_share = (service_ns + reader_ns) / wall / int(cores) * 100
    print(
        "\t".join(
            str(v)
            for v in [
                n,
                decode,
                f"{min(fps):.2f}",
                f"{max(fps):.2f}",
                skipped,
                delivered,
                f"{reader_ns / max(delivered, 1) / 1e6:.3f}",
                f"{max(medians) / 1e6:.3f}" if medians else "-",
                errors,
                f"{service_ns / wall * 100:.1f}",
                f"{total_share:.1f}",
            ]
        )
    )


def service_ns_of(ticks):
    return int(ticks) * TICK_NS


def table(rows, images, cores_list, cores):
    files = sorted(glob.glob(os.path.join(images, "*.jp*g")))
    sizes = [os.path.getsize(f) for f in files]
    print(f"PC numbers, not a Raze's. Cameras: replayed JPEG folders ({len(files)} images, "
          f"{sum(sizes) // max(len(sizes), 1)} bytes each on average, {os.path.basename(images.rstrip('/'))}). "
          f"Everything on cores {cores_list} ({cores} cores).\n")
    print("| cameras | decode | reader fps min | reader fps max | skipped | frames | reader CPU ms/frame | "
          "decode median ms (slowest camera) | decode errors | service CPU % of one core | all CPU % of the cores |")
    print("|---|---|---|---|---|---|---|---|---|---|---|")
    for line in open(rows):
        print("| " + " | ".join(line.rstrip("\n").split("\t")) + " |")


if __name__ == "__main__":
    if sys.argv[1] == "row":
        row(*sys.argv[2:8])
    else:
        table(*sys.argv[2:6])
