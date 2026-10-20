#!/usr/bin/env bash
# p126 epoch-lazy-invalidation A/B — the INVALIDATE_ALL apply becomes the
# stock fc->epoch bump (lazy, O(1)) instead of the synchronous
# shrink_dcache_sb (~330 ms on pylint-class dcaches). Spec:
# docs/superpowers/specs/2026-10-20-agentvfs-p126-epoch-lazy-invalidation-design.md
#
# Same cell both arms: pylint-dev__pylint-4661 RESET, 2+2 interleaved,
# census armed (the apply-ack-timeout gauge is a spike assertion — the
# lazy arm must read ZERO: the apply outruns the 250 ms bound now).
#   off-arm: vmlinuz-notify2probe     (the eager shrink, the p124 posture)
#   on-arm:  vmlinuz-notify2lazyprobe (epoch bump)
#
# Bars (pre-registered): on-arm rollback median <= 150 ms (off-arm
# ~330 ms), notify.apply_ack_timeout count 0 on every on-arm cell, every
# cell rc-clean. Failure of any bar -> the lazy kernel stays spike-side.
#
# Usage: OUT=<dir> bash scripts/spike/p126-lazy-inval-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
INST="${INST:-pylint-dev__pylint-4661}"
FIX="${AGENTVFS_FC_FIXTURE:-/mnt/disk/agentstate/fc-fixture}"
OUT="${OUT:-$REPO/out/p126-lazy-inval-ab-$INST}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi
for k in vmlinuz-notify2probe vmlinuz-notify2lazyprobe; do
  [ -f "$FIX/$k" ] || { echo "missing kernel $FIX/$k" >&2; exit 1; }
done

for i in 1 2; do
  if [ ! -f "$OUT/lazy-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_FC_KERNEL="$FIX/vmlinuz-notify2lazyprobe" \
      python3 harness.py \
      --adapter agentvfs-fc --instance "$INST" --shape reset \
      --out-dir "$OUT/lazy-$i"
  fi
  if [ ! -f "$OUT/eager-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_FC_KERNEL="$FIX/vmlinuz-notify2probe" \
      python3 harness.py \
      --adapter agentvfs-fc --instance "$INST" --shape reset \
      --out-dir "$OUT/eager-$i"
  fi
done

echo "== p126 epoch-lazy-invalidation A/B ($INST reset, lazy vs eager):"
python3 - "$OUT" <<'EOF'
import glob, json, pathlib, statistics, sys

out = pathlib.Path(sys.argv[1])
bad = []

def cell(d):
    p = list(d.glob("*/perop.csv"))
    if not p:
        bad.append(f"{d.name}: no perop.csv")
        return None
    rb = []
    for line in p[0].read_text().splitlines()[1:]:
        f = line.split(",")
        if len(f) >= 9 and f[4] == "rollback" and f[8] == "ok":
            rb.append(int(f[5]) / 1000)
    # The apply-ack timeout gauge from the LAST census snap (cumulative).
    ack_to = 0
    for f in glob.glob(str(d / "**" / "census-fs-*.jsonl"), recursive=True):
        last = None
        for line in open(f):
            try:
                o = json.loads(line)
            except json.JSONDecodeError:
                continue
            if o.get("type") == "snap":
                last = o
        if last:
            ack_to += last.get("stages", {}).get("notify.apply_ack_timeout", [0])[0]
    s = list(d.glob("*/summary.json"))
    summ = json.loads(s[0].read_text()) if s else {}
    rc = summ.get("rc_validation", {})
    if rc.get("unexpected", 1) != 0 or not summ.get("completeness", {}).get("ok", False):
        bad.append(f"{d.name}: validation failed: {rc} {summ.get('completeness')}")
    return {"rb_ms": rb, "ack_to": ack_to, "wall": summ.get("wall_s")}

arms = {}
for arm in ("lazy", "eager"):
    rows = [r for d in sorted(out.iterdir())
            if d.is_dir() and d.name.startswith(arm + "-")
            for r in [cell(d)] if r]
    arms[arm] = rows
    for i, r in enumerate(rows):
        print(f"  {arm}-{i+1}: rollback_ms={r['rb_ms']} ack_timeouts={r['ack_to']} "
              f"wall={r['wall']}s")

if any(len(v) < 2 for v in arms.values()):
    bad.append("missing cells")
else:
    m = lambda arm: statistics.median(v for r in arms[arm] for v in r["rb_ms"])
    print(f"  rollback medians: lazy {m('lazy'):.1f} ms vs eager {m('eager'):.1f} ms")
    if m("lazy") > 150:
        bad.append(f"the bar: lazy rollback median <= 150 ms (got {m('lazy'):.1f})")
    ack = sum(r["ack_to"] for r in arms["lazy"])
    if ack != 0:
        bad.append(f"the bar: zero apply-ack timeouts on the lazy arm (got {ack})")
print("P126_LAZY_INVAL_AB: " + ("FAIL — " + "; ".join(bad) if bad else "PASS"))
sys.exit(1 if bad else 0)
EOF
