#!/usr/bin/env bash
# Phase 20-S1 serve-path decision cell: CAS seekable compression A/B.
#
# fsdig8__pytest-5631 linear, 3+3 interleaved (the §4f rule), census armed
# on BOTH arms (census overhead cancels). Both arms run the §4k best-known
# config (AGENTVFS_DEFER_FSYNC_MS=50 + AGENTVFS_ATTRS_MEMO=1); the on-arm
# adds AGENTVFS_STORE_ZSTD=1, which the daemon's store creation reads
# (version "3\n", zstd-3 c-records for blob/chunk/mem-page records; the
# daemon inherits the knob through the adapter's env copy — no plumbing).
#
# Readings (pre-registered in the spec):
#   1. PRIMARY: pytest-step wall. KILL BAR: on-arm median regresses past
#      the §4f noise band vs the off-arm (decompression sits on the
#      measured-hot first-touch read path).
#   2. Secondary: read-path CPU per op (census), checkpoint-verb latency
#      (mem.pack compression cost), store bytes (the S0 ratio realized on
#      the real dig content), repeat-decompress pressure.
# A step-wall WIN is a bonus to record, not the bar — this phase moves
# bytes, not latency.
#
# Usage: OUT=<dir> bash benchmarks/agent-state/compress-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

OUT="${OUT:-$(cd "$(dirname "$0")" && pwd)/out/p20-compress-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"   # absolutize before the cd below
cd "$(dirname "$0")"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  AGENTVFS_FC_CENSUS=1 AGENTVFS_DEFER_FSYNC_MS=50 AGENTVFS_ATTRS_MEMO=1 \
    AGENTVFS_STORE_ZSTD=1 \
    python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/on-$i"
  AGENTVFS_FC_CENSUS=1 AGENTVFS_DEFER_FSYNC_MS=50 AGENTVFS_ATTRS_MEMO=1 \
    python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/off-$i"
done

echo "compress-ab done -> $OUT (join: python3 census_join.py --stages $OUT/on-* $OUT/off-*)"
