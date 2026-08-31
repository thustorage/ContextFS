#!/usr/bin/env bash
# p74 post-compound census (2026-08-29): re-measures the fs-arm op profile
# after the p73 flip (compound-RO default-on + the vmlinuz-compound fs-arm
# default) to size what class is dominant now (§4bf follow-through).
#
# Same collection mechanics as the p72 dig: two detail-armed cells of
# fsdig8__pytest-5631 linear (n=2 sizing, not a perf record — the detail
# stream adds per-release write+flush overhead). Both cells carry the
# aggregate census AND the detail stream; the workload itself now runs the
# post-flip defaults (no env overrides beyond the census arms).
#
# Usage: OUT=<dir> bash scripts/spike/p74-post-compound-census.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$REPO/out/p74-post-compound-census}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

# 2026-08-30 (p80): the resident AgentENV server's warm FC pool/sandboxes
# (…/aenv/…) are not ours — only agentstate-cell daemons block.
if pgrep -af 'firecracker|nydusd' | grep -v '/aenv/' | grep -q .; then
  echo "leftover agentstate firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2; do
  if [ -f "$OUT/detail-$i"/*/run/rc-validation.json ]; then
    echo "[p74] detail-$i complete, skipping"
    continue
  fi
  AGENTVFS_FC_CENSUS=1 AGENTVFS_CENSUS_DETAIL=1 python3 harness.py \
    --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
    --out-dir "$OUT/detail-$i"
done

python3 "$REPO/scripts/spike/p74_post_compound_report.py" "$OUT"/detail-*/ | tee "$OUT/report.txt"
