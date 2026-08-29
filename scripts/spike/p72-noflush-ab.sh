#!/usr/bin/env bash
# p72 A1 A/B — FOPEN_NOFLUSH on read-only opens (daemon knob
# AGENTVFS_NOFLUSH_RO=1, inherited by nydusd via the adapter's env copy).
#
# fsdig8__pytest-5631 linear, 3+3 interleaved, census armed on BOTH arms
# (the engagement proof is the flush op count dropping by the p72-sized
# flush.ro share; the wall read is §4f-suggestive at n=3).
#
# Pre-registered bars:
#   engagement — on-arm flush count < off-arm by ~7.9k (±10%), tight x3
#   no-regression — on-arm step walls within the off-arm's §4f noise band
#   correctness — the dig's own rc_validation + completeness oracles
#
# Usage: OUT=<dir> bash scripts/spike/p72-noflush-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$REPO/out/p72-noflush-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  if [ ! -f "$OUT/on-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_NOFLUSH_RO=1 python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/on-$i"
  fi
  if [ ! -f "$OUT/off-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/off-$i"
  fi
done

echo "== flush / total-op engagement (census):"
for d in "$OUT"/on-* "$OUT"/off-*; do
  python3 "$REPO/scripts/spike/p72_detail_report.py" "$d" 2>/dev/null | grep -E "^==|A1 NOFLUSH"
done
echo "== cell walls:"
python3 - "$OUT" <<'EOF'
import json, statistics, sys, pathlib
out = pathlib.Path(sys.argv[1])
for arm in ("on", "off"):
    walls = []
    for d in sorted(out.glob(f"{arm}-*")):
        s = list(d.glob("*/summary.json"))
        if s:
            walls.append(json.loads(s[0].read_text())["wall_s"])
    print(f"  {arm}: {walls} median {statistics.median(walls):.2f}s" if walls else f"  {arm}: no cells")
EOF
