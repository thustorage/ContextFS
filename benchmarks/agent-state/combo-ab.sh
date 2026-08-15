#!/usr/bin/env bash
# Phase 17 combined-reducer A/B + post-reducer residual re-attribution.
#
# fsdig8__pytest-5631 linear, BOTH reducers stacked
# (AGENTVFS_DEFER_FSYNC_MS=50 + AGENTVFS_ATTRS_MEMO=1) vs census-only,
# 3+3 interleaved (the §4f rule), store on disk (the default sandbox
# path). BOTH arms run the Phase 16 census (AGENTVFS_FC_CENSUS=1), so
# census overhead cancels across arms. Two readings:
#   1. step wall + checkpoint latency: the stacked F2+17-A number,
#      which §4j previously carried only as an extrapolation.
#   2. the on-arm census (census_join.py --stages): the composition of
#      the residual that remains once fsync/opendir are reduced — the
#      Phase 18 attribution input.
# The daemon inherits both knobs through the adapter's env copy
# (_start_nydusd) — no plumbing.
#
# Usage: OUT=<dir> bash benchmarks/agent-state/combo-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

OUT="${OUT:-$(cd "$(dirname "$0")" && pwd)/out/p17-combo-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"   # absolutize before the cd below
cd "$(dirname "$0")"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  AGENTVFS_FC_CENSUS=1 AGENTVFS_DEFER_FSYNC_MS=50 AGENTVFS_ATTRS_MEMO=1 \
    python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/on-$i"
  AGENTVFS_FC_CENSUS=1 python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/off-$i"
done
