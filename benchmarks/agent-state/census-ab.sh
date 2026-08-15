#!/usr/bin/env bash
# Phase 16 attribution census A/B (baselines-config.md §4i dig A).
#
# fsdig8__pytest-5631 linear, census ON vs OFF, 3+3 interleaved (the §4f
# single-run-noise rule). The on arm runs AGENTVFS_FC_CENSUS=1: the daemon
# and the memsnap serve arm their census streams (census-<role>-<pid>.jsonl
# under <sandbox>/census, archived to the cell's run dir at teardown) and
# the guest driver emits begin/end step markers around exec steps. The off
# arm is the plain record config — it doubles as the census-overhead
# control and supplies the wall baseline.
#
# Usage: OUT=<dir> bash benchmarks/agent-state/census-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

OUT="${OUT:-$(cd "$(dirname "$0")" && pwd)/out/p16-census-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"   # absolutize before the cd below
cd "$(dirname "$0")"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  AGENTVFS_FC_CENSUS=1 python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/on-$i"
  python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/off-$i"
done
