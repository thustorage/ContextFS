#!/usr/bin/env bash
# Phase 19-S2 decision cell (spec:
# docs/superpowers/specs/2026-08-15-agentvfs-phase19-block-hybrid-arm-design.md).
#
# fsdig8__pytest-5631 linear, 3+3 interleaved (the §4f rule):
#   on-$i  — block arm: RW ext4 image as the guest root (fresh per-cell
#            copy of the fixture image; the run mutates it), via
#            irfs-block.cpio.gz + AGENTVFS_FC_PROBE_DRIVE. No virtiofs
#            mount, no census — the reading is driver-side step walls
#            (steps-log.csv) + whole-run wall. Verb latencies are
#            recorded but VACUOUS on this arm (the CAS tree commits an
#            unchanged delta; flagged semantics-incomplete per spec).
#   off-$i — control arm: the §4k best-known fs config (census armed +
#            DEFER_FSYNC_MS=50 + ATTRS_MEMO=1).
# Ship bar (pre-registered): on-arm pytest-step median ≤ 10 s.
#
# Usage: OUT=<dir> bash benchmarks/agent-state/s2-block-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

FIX=/mnt/disk/agentstate/fc-fixture
IMG="$FIX/fsdig8__pytest-5631/rootfs.ext4"
OUT="${OUT:-$(cd "$(dirname "$0")" && pwd)/out/p19-s2-block-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"   # absolutize before the cd below
cd "$(dirname "$0")"

[ -f "$FIX/irfs-block.cpio.gz" ] || bash ./s2-block-initrd.sh
[ ./s2-block-initrd.sh -nt "$FIX/irfs-block.cpio.gz" ] && bash ./s2-block-initrd.sh

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  cp "$IMG" "$OUT/on-$i.ext4"   # sparse source; the run mutates its copy
  AGENTVFS_FC_INITRD="$FIX/irfs-block.cpio.gz" \
  AGENTVFS_FC_PROBE_DRIVE="$OUT/on-$i.ext4" AGENTVFS_FC_PROBE_RW=1 \
    python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/on-$i"
  AGENTVFS_FC_CENSUS=1 AGENTVFS_DEFER_FSYNC_MS=50 AGENTVFS_ATTRS_MEMO=1 \
    python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/off-$i"
done
