#!/usr/bin/env bash
# Phase 17-A attrs-memo A/B (spec:
# docs/superpowers/specs/2026-08-15-agentvfs-phase17-fsync-opendir-reducers-design.md;
# the 17-M stage tables redirected here — probe_attrs is ~47% of the
# real dig's opendir serve).
#
# fsdig8__pytest-5631 linear, AGENTVFS_ATTRS_MEMO=1 vs unset, 3+3
# interleaved (the §4f rule). BOTH arms run the Phase 16 census: the
# reading is census-side probe_attrs/opendir serve + memo hit rate
# (census_join.py --stages), overhead cancels across arms. The daemon
# inherits AGENTVFS_ATTRS_MEMO through the adapter's env copy
# (_start_nydusd) — no plumbing.
#
# Usage: OUT=<dir> bash benchmarks/agent-state/memo-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

OUT="${OUT:-$(cd "$(dirname "$0")" && pwd)/out/p17-memo-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"   # absolutize before the cd below
cd "$(dirname "$0")"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  AGENTVFS_FC_CENSUS=1 AGENTVFS_ATTRS_MEMO=1 python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/on-$i"
  AGENTVFS_FC_CENSUS=1 python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/off-$i"
done
