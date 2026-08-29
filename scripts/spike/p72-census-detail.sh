#!/usr/bin/env bash
# p72 census-detail sizing dig (2026-08-28): measures the fs-arm op-count
# levers' scope on the record workload before any of them is built.
#
#   A1 (FOPEN_NOFLUSH on RO opens)  <- stage gauges open.ro/rw, flush.ro/rw
#   A2 (no_opendir revival)         <- the existing opendir op/stage timers
#   B1 (walk/compound fusion)       <- detail lu_depth histogram + chain lines
#
# Two detail-armed cells of fsdig8__pytest-5631 linear (n=2 sizing, not a
# perf record — the detail stream adds per-release write+flush overhead).
# Census disarmed-arm overhead is irrelevant here: BOTH cells carry the
# aggregate census AND the detail stream.
#
# Usage: OUT=<dir> bash scripts/spike/p72-census-detail.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$REPO/out/p72-census-detail}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2; do
  if [ -f "$OUT/detail-$i"/*/run/rc-validation.json ]; then
    echo "[p72] detail-$i complete, skipping"
    continue
  fi
  AGENTVFS_FC_CENSUS=1 AGENTVFS_CENSUS_DETAIL=1 python3 harness.py \
    --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
    --out-dir "$OUT/detail-$i"
done

python3 "$REPO/scripts/spike/p72_detail_report.py" "$OUT"/detail-*/ | tee "$OUT/report.txt"
