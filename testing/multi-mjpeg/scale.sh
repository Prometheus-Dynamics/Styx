#!/usr/bin/env bash
# scale.sh: how a machine's cost grows with MJPEG cameras, 1 to MAX of them at once, with each
# camera's reader decoding its frames or not. PC NUMBERS ONLY: the cameras are folders of JPEG
# images replayed by styx-service (`replay` naming a folder of .jpg), not USB cameras, so USB
# transfer and its interrupts are not in it, and a PC's cores are not a Raze's. For a Raze run see
# RUN-SHEET.md beside this file.
#
# Every process runs on the same CORES (default 6-9: four cores, a Raze's count): the service and
# one `styx-measure read` per camera. For each count of cameras and each decoder (off: the reader
# only takes the frames; zune or turbojpeg: it decodes each to RGB24) it reports per camera the
# rate the reader measured, frames skipped by the ring, the reader's CPU per frame and decode
# times, and for the whole the service's CPU and all CPU as a share of the CORES.
#
# Usage (from a Styx tree, release builds):
#   SERVICE=.../release/styx-service MEASURE=.../release/styx-measure \
#   IMAGES=<folder of .jpg of one size> OUT=<new folder> [CORES=6-9] [MAX=4] [SECONDS_EACH=10] \
#   [DECODES="off zune turbojpeg"] [FPS_MILLI=30000] testing/multi-mjpeg/scale.sh
# styx-service needs the `replay` feature; styx-measure its `turbojpeg` feature for turbojpeg.
set -euo pipefail
: "${SERVICE:?styx-service binary}" "${MEASURE:?styx-measure binary}" "${IMAGES:?a folder of JPEG images}" "${OUT:?a new folder for the results}"
CORES="${CORES:-6-9}"
MAX="${MAX:-4}"
SECONDS_EACH="${SECONDS_EACH:-10}"
DECODES="${DECODES:-off zune turbojpeg}"
FPS_MILLI="${FPS_MILLI:-30000}"
here="$(cd "$(dirname "$0")" && pwd)"
ncores=$(taskset -c "$CORES" nproc)
mkdir -p "$OUT"
rows="$OUT/rows.tsv"
: >"$rows"

ticks() { # utime + stime of a process, in clock ticks
    awk '{print $14 + $15}' "/proc/$1/stat"
}

for n in $(seq 1 "$MAX"); do
    for decode in $DECODES; do
        run="$OUT/n$n-$decode"
        mkdir -p "$run/sock"
        cfg="$run/service.toml"
        {
            echo "socket_dir = \"$run/sock\""
            echo "scan_ms = 100"
            printf 'cameras = ['
            for k in $(seq 0 $((n - 1))); do printf '"mjpeg%d", ' "$k"; done
            echo ']'
            for k in $(seq 0 $((n - 1))); do
                echo "[camera.mjpeg$k]"
                echo "replay = \"$IMAGES\""
                echo "replay_repeat = true"
                echo "fps_milli = $FPS_MILLI"
            done
        } >"$cfg"
        taskset -c "$CORES" "$SERVICE" "$cfg" 2>"$run/service.log" &
        spid=$!
        # The cameras' sockets, from the service's list, once every camera streams.
        for _ in $(seq 1 200); do
            if "$MEASURE" status --control "$run/sock/control.sock" >"$run/list.txt" 2>/dev/null &&
                [ "$(grep -c 'state=streaming' "$run/list.txt")" -ge "$n" ]; then
                break
            fi
            sleep 0.05
        done
        mapfile -t sockets < <(grep '^camera ' "$run/list.txt" | grep -o ' socket=[^ ]*' | cut -d= -f2)
        [ "${#sockets[@]}" -eq "$n" ] || { echo "n=$n: ${#sockets[@]} sockets, wanted $n" >&2; kill "$spid"; exit 1; }
        t0=$(ticks "$spid")
        w0=$(date +%s%N)
        pids=()
        for k in $(seq 0 $((n - 1))); do
            args=(read --socket "${sockets[$k]}" --seconds "$SECONDS_EACH" --report "$run/r$k.json")
            [ "$decode" = off ] || args+=(--decode "$decode")
            taskset -c "$CORES" "$MEASURE" "${args[@]}" >"$run/r$k.txt" 2>&1 &
            pids+=($!)
        done
        for p in "${pids[@]}"; do wait "$p"; done
        t1=$(ticks "$spid")
        w1=$(date +%s%N)
        kill "$spid"
        wait "$spid" || true
        python3 -I "$here/summarize.py" row "$run" "$n" "$decode" "$((t1 - t0))" "$((w1 - w0))" "$ncores" >>"$rows"
    done
done
python3 -I "$here/summarize.py" table "$rows" "$IMAGES" "$CORES" "$ncores" | tee "$OUT/table.md"
