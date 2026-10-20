#!/usr/bin/env bash
# p127 cache-priming SIZING spike — quantifies the post-rollback
# first-touch revalidation storm (the p126 lazy epoch keeps the dentries
# alive but epoch-stale; priming would re-stamp the hot set without wire
# round trips). Spec:
# docs/superpowers/specs/2026-10-20-agentvfs-p127-cache-priming-design.md
#
# ONE pylint reset cell, census DETAIL armed (the per-op lk/ga streams),
# on the p126 lazy kernel (the target posture; the storm's volume is
# posture-independent — an epoch-stale revalidation issues the same
# LOOKUPs a shrink-forced miss does). The daemon stamps an "rb-end"
# census marker at each rollback's verb end (p127 instrumentation).
#
# The report (p127_prime_report.py) prints, per rollback: storm ops in
# [GO, GO+10s], their share of the window's ops, the absorbable subset
# (targets seen before the rollback = the primable re-touch class), and
# the priced win at the cell's own measured lookup/getattr serve cost.
# Fund bars (pre-registered, spec §2): storm >= 5% of window ops AND
# absorption >= 30% of the storm AND priced win >= 200 ms per rollback.
#
# Usage: OUT=<dir> bash scripts/spike/p127-prime-sizing.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
INST="${INST:-pylint-dev__pylint-4661}"
FIX="${AGENTVFS_FC_FIXTURE:-/mnt/disk/agentstate/fc-fixture}"
KERNEL="${AGENTVFS_FC_KERNEL:-$FIX/vmlinuz-notify2lazyprobe}"
OUT="${OUT:-$REPO/out/p127-prime-sizing-$INST}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi
[ -f "$KERNEL" ] || { echo "missing kernel $KERNEL" >&2; exit 1; }

if [ ! -f "$OUT/cell-1"/*/run/rc-validation.json ]; then
  AGENTVFS_FC_CENSUS=1 AGENTVFS_CENSUS_DETAIL=1 AGENTVFS_FC_KERNEL="$KERNEL" \
    python3 harness.py \
    --adapter agentvfs-fc --instance "$INST" --shape reset \
    --out-dir "$OUT/cell-1"
fi

echo "== p127 prime sizing ($INST reset, kernel $(basename "$KERNEL")):"
python3 "$REPO/scripts/spike/p127_prime_report.py" "$OUT/cell-1"
