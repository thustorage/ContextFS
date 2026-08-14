#!/usr/bin/env bash
# Multi-queue serving A/B (Phase 15; the §4g "metadata round trips"
# suspect's reducer candidate, measured on the real dig).
#
# fsdig8 3+3 interleaved (the §4f single-run-noise rule): the on arm runs
# AGENTVFS_FC_REQUEST_QUEUES=2 — the matrix's 2 vCPUs cap the guest's
# per-CPU queue pick at 2, so 2 queues are live — the off arm is the
# default single request queue. Same instance/shape as the §4g cold A/B
# (cold-ab.sh), so the two records compose.
#
# Usage: OUT=<dir> bash benchmarks/agent-state/mq-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

OUT="${OUT:-$(cd "$(dirname "$0")" && pwd)/out/p15-mq-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"   # absolutize before the cd below
cd "$(dirname "$0")"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  AGENTVFS_FC_REQUEST_QUEUES=2 python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/on-$i"
  python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/off-$i"
done
