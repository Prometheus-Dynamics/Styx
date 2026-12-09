#!/bin/sh
# The lander's push: HEAD goes to origin/dev only when its Gate-Lanes and Gate-Tree trailers match
# a green gate record of its tree (scripts/gate.py verify-push), and only as a fast-forward.
#   scripts/land.sh
set -eu
cd "$(dirname "$0")/.."
git fetch -q origin
python3 scripts/gate.py verify-push HEAD --onto origin/dev
git merge-base --is-ancestor origin/dev HEAD || { echo "land: HEAD is not on origin/dev: rebase, then run the gate" >&2; exit 1; }
git push origin HEAD:dev
# A toolchain no seed has yet: its seed is baked now, in the background (scripts/seed-bake.sh).
scripts/seed-bake.sh --if-due --background || echo "land: the seed bake did not start (the landing stands)" >&2
