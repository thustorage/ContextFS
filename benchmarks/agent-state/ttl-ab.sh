#!/usr/bin/env bash
# Phase 18 guest-side entry/attr cache TTL decision cell (spec:
# docs/superpowers/specs/2026-08-15-agentvfs-phase18-guest-cache-ttl-design.md).
#
# fsdig8__pytest-5631 linear, AGENTVFS_FC_FUSE_TIMEOUT in {1, 30, 300}
# seconds, 3 reps each, round-robin interleaved (the §4f rule). ALL cells
# run the Phase 16 census AND both Phase 17 reducers (the §4k best-known
# config — reducers don't move op counts, so the count reading is
# uncontaminated; a win stacks onto the 16.2 s frame). The knob is the
# adapter's own nydusd config value (boot AND restore paths) — no daemon
# code change, no plumbing.
#
# Readings: primary = pytest-step op count by class (deterministic per
# §4i); secondary = step wall / Σserve (§4f-noisy, direction-consistent
# only). Ship bar pre-registered in the spec: −25% count at t300 AND −15%
# wall AND clean rc_validation.
#
# Usage: OUT=<dir> bash benchmarks/agent-state/ttl-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

OUT="${OUT:-$(cd "$(dirname "$0")" && pwd)/out/p18-ttl-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"   # absolutize before the cd below
cd "$(dirname "$0")"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

run_cell() {  # <arm> <rep> <ttl-secs>
  AGENTVFS_FC_CENSUS=1 AGENTVFS_DEFER_FSYNC_MS=50 AGENTVFS_ATTRS_MEMO=1 \
  AGENTVFS_FC_FUSE_TIMEOUT="$3" \
    python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/$1-$2"
}

for i in 1 2 3; do
  run_cell t1   "$i" 1
  run_cell t30  "$i" 30
  run_cell t300 "$i" 300
done
