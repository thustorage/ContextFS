#!/usr/bin/env bash
# p125 early-invalidation A/B — the rollback verb pushes an extra coarse
# INVALIDATE_ALL at verb HEAD (before the control lock) so the guest's
# eager apply (~330 ms shrink_dcache_sb on pylint-class dcaches) overlaps
# the verb interior (force-land + swap + delta + pack ~60-80 ms) instead
# of starting after it. Spec:
# docs/superpowers/specs/2026-10-20-agentvfs-p125-early-invalidate-design.md
#
# Same cell both arms: pylint-dev__pylint-4661 RESET (the rollback-carrying
# shape), on the DEFAULT kernel (vmlinuz-notify2probe — the eager apply),
# 2+2 interleaved (the §4f single-run-noise rule). Arm A pins
# AGENTVFS_NOTIFY_EARLY=0 (the p124 posture); arm B runs the default (=1).
#
# Bar (pre-registered): rollback median improves >= 40 ms with every cell
# rc-clean; any redness -> the lever reverts to opt-in.
#
# Usage: OUT=<dir> bash scripts/spike/p125-early-invalidate-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
INST="${INST:-pylint-dev__pylint-4661}"
OUT="${OUT:-$REPO/out/p125-early-invalidate-ab-$INST}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2; do
  if [ ! -f "$OUT/early-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_NOTIFY_EARLY=1 python3 harness.py \
      --adapter agentvfs-fc --instance "$INST" --shape reset \
      --out-dir "$OUT/early-$i"
  fi
  if [ ! -f "$OUT/late-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_NOTIFY_EARLY=0 python3 harness.py \
      --adapter agentvfs-fc --instance "$INST" --shape reset \
      --out-dir "$OUT/late-$i"
  fi
done

echo "== p125 early-invalidation A/B ($INST reset, early vs late):"
python3 - "$OUT" <<'EOF'
import glob, json, pathlib, statistics, sys

out = pathlib.Path(sys.argv[1])
bad = []

def cell(d):
    p = list(d.glob("*/perop.csv"))
    if not p:
        bad.append(f"{d.name}: no perop.csv")
        return None
    rb, ck = [], []
    for line in p[0].read_text().splitlines()[1:]:
        f = line.split(",")
        if len(f) < 9 or f[8] != "ok":
            continue
        (rb if f[4] == "rollback" else ck if f[4] == "checkpoint" else []).append(
            int(f[5]))
    s = list(d.glob("*/summary.json"))
    summ = json.loads(s[0].read_text()) if s else {}
    rc = summ.get("rc_validation", {})
    if rc.get("unexpected", 1) != 0 or not summ.get("completeness", {}).get("ok", False):
        bad.append(f"{d.name}: validation failed: {rc} {summ.get('completeness')}")
    return {"rb_ms": [v / 1000 for v in rb], "ck_ms": [v / 1000 for v in ck],
            "wall": summ.get("wall_s")}

arms = {}
for arm in ("early", "late"):
    rows = [r for d in sorted(out.iterdir())
            if d.is_dir() and d.name.startswith(arm + "-")
            for r in [cell(d)] if r]
    arms[arm] = rows
    for i, r in enumerate(rows):
        print(f"  {arm}-{i+1}: rollback_ms={r['rb_ms']} wall={r['wall']}s")

if any(len(v) < 2 for v in arms.values()):
    bad.append("missing cells")
else:
    m = lambda arm: statistics.median(v for r in arms[arm] for v in r["rb_ms"])
    delta = m("early") - m("late")
    print(f"  rollback medians: early {m('early'):.1f} ms vs late {m('late'):.1f} ms "
          f"({delta:+.1f} ms)")
    if delta > -40:
        bad.append(f"the bar: early must win >= 40 ms of rollback median "
                   f"(got {-delta:+.1f})")
print("P125_EARLY_INVALIDATE_AB: " + ("FAIL — " + "; ".join(bad) if bad else "PASS"))
sys.exit(1 if bad else 0)
EOF
