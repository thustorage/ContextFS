#!/usr/bin/env bash
# Phase 17 opendir-cache A/B (spec:
# docs/superpowers/specs/2026-08-15-agentvfs-phase17-fsync-opendir-reducers-design.md).
#
# fsdig8__pytest-5631 linear, AGENTVFS_OPENDIR_CACHE=1 vs default (off),
# 3+3 interleaved (the §4f rule). BOTH arms run the Phase 16 census
# (AGENTVFS_FC_CENSUS=1) — the reading is the census-side opendir serve
# time + cache hit rate (census_join.py --stages), so the census overhead
# cancels across arms. The daemon inherits AGENTVFS_OPENDIR_CACHE through
# the adapter's env copy (_start_nydusd) — no plumbing.
#
# Usage: OUT=<dir> bash benchmarks/agent-state/cache-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

OUT="${OUT:-$(cd "$(dirname "$0")" && pwd)/out/p17-cache-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"   # absolutize before the cd below
cd "$(dirname "$0")"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  AGENTVFS_FC_CENSUS=1 AGENTVFS_OPENDIR_CACHE=1 python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/on-$i"
  AGENTVFS_FC_CENSUS=1 python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/off-$i"
done
