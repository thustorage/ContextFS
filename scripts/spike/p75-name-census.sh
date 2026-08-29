#!/usr/bin/env bash
# p75 TTL-lever sizing census (2026-08-29): measures the repetition
# structure of the revalidation class (the p74 §4bh top count class —
# lookup+getattr 29% of ops) beyond the current 1.0 s entry/attr timeouts.
#
# Same collection mechanics as the p74 dig: two detail-armed cells of
# fsdig8__pytest-5631 linear on the flipped defaults. The detail stream now
# also carries per-exit lines: lk (lookup miss/hit, FNV-1a name hash) and
# ga (getattr, ino); the report simulates cached-entry absorption at
# candidate TTLs. n=2 sizing, not a perf record — the added lines cost
# ~one write+flush per lookup/getattr (recorded spike overhead, never
# gated on).
#
# Usage: OUT=<dir> bash scripts/spike/p75-name-census.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$REPO/out/p75-name-census}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2; do
  if [ -f "$OUT/detail-$i"/*/run/rc-validation.json ]; then
    echo "[p75] detail-$i complete, skipping"
    continue
  fi
  AGENTVFS_FC_CENSUS=1 AGENTVFS_CENSUS_DETAIL=1 python3 harness.py \
    --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
    --out-dir "$OUT/detail-$i"
done

python3 "$REPO/scripts/spike/p75_ttl_report.py" "$OUT"/detail-*/ | tee "$OUT/report.txt"
