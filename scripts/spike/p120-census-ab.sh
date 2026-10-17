#!/usr/bin/env bash
# p120 census A/B — notify phase 2's kill condition 3 (the p120 spec §4):
# the revalidation class (lookup+getattr) on a REAL workload, with wall
# as the bar (the p77 trap: attrcache-keep won engagement and lost the
# wall — this phase's invalidate→update must not repeat that).
#
# Both arms boot vmlinuz-notify2 with a detail-armed census
# (AGENTVFS_FC_CENSUS=1 AGENTVFS_CENSUS_DETAIL=1); the ON arm adds
# AGENTVFS_NOTIFY=1 (channel negotiated → suppression + ATTR_UPDATE push
# + the lifted 30 s TTL backstop), the OFF arm is the same kernel with
# the channel dark (byte-stock behavior — the notify2 dark path is
# separately spike-pinned by p120-attrupdate-spike.sh arm A).
#
# Cells: INST linear, 3+3 interleaved (the §4f single-run-noise rule).
# Pre-registered bars:
#   class  — (lookup+getattr) on-arm median ≤ 50% of off-arm median
#   wall   — on-arm median wall not REGRESSED past the +5% noise band
#            (the bar is one-sided by design: the spec's kill condition is
#            a regression — an improvement, however large, is the point)
#   oracle — every cell's rc-validation passes (behavior unchanged)
#
# Usage: INST=django__django-11532 OUT=<dir> bash scripts/spike/p120-census-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
INST="${INST:-django__django-11532}"
OUT="${OUT:-$REPO/out/p120-census-ab-$INST}"
FIX=${FIX:-/mnt/disk/agentstate/fc-fixture}
KERNEL="${KERNEL:-$FIX/vmlinuz-notify2}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

[ -f "$KERNEL" ] || { echo "missing $KERNEL" >&2; exit 1; }
if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  if [ ! -f "$OUT/on-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_CENSUS_DETAIL=1 AGENTVFS_NOTIFY=1 \
      AGENTVFS_FC_KERNEL="$KERNEL" python3 harness.py \
      --adapter agentvfs-fc --instance "$INST" --shape linear \
      --out-dir "$OUT/on-$i"
  fi
  if [ ! -f "$OUT/off-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_CENSUS_DETAIL=1 \
      AGENTVFS_FC_KERNEL="$KERNEL" python3 harness.py \
      --adapter agentvfs-fc --instance "$INST" --shape linear \
      --out-dir "$OUT/off-$i"
  fi
done

echo "== p120 census A/B ($INST linear, on = notify2 armed):"
python3 - "$OUT" <<'EOF'
import glob, json, pathlib, statistics, sys

out = pathlib.Path(sys.argv[1])
bad = []

def cell(d):
    files = glob.glob(str(d / "**" / "census-fs-*.jsonl"), recursive=True)
    ops = {}
    for f in files:
        last = None
        for line in open(f):
            try:
                o = json.loads(line)
            except json.JSONDecodeError:
                continue
            if o.get("type") == "snap":
                last = o
        if last:
            for op, v in last["fs"].items():
                cur = ops.setdefault(op, [0, 0])
                cur[0] += v[0]
                cur[1] += v[1]
    s = list(d.glob("*/summary.json"))
    summ = json.loads(s[0].read_text()) if s else {}
    wall = summ.get("wall_s")
    rc = summ.get("rc_validation", {})
    ok = (rc.get("unexpected", 1) == 0
          and summ.get("completeness", {}).get("ok", False))
    if not ok:
        bad.append(f"{d.name}: validation failed: {summ.get('rc_validation')} "
                   f"{summ.get('completeness')}")
    c = lambda op: ops.get(op, [0, 0])[0]
    return {"wall": wall, "ops": sum(v[0] for v in ops.values()),
            "getattr": c("getattr"), "lookup": c("lookup")}

arms = {}
for arm in ("on", "off"):
    rows = [cell(d) for d in sorted(out.iterdir())
            if d.is_dir() and d.name.startswith(arm + "-")]
    arms[arm] = rows
    for i, r in enumerate(rows):
        print(f"  {arm}-{i+1}: ops={r['ops']} getattr={r['getattr']} "
              f"lookup={r['lookup']} class={r['getattr']+r['lookup']} wall={r['wall']}s")

mo = statistics.median(r["getattr"] + r["lookup"] for r in arms["on"])
mf = statistics.median(r["getattr"] + r["lookup"] for r in arms["off"])
wo = statistics.median(r["wall"] for r in arms["on"])
wf = statistics.median(r["wall"] for r in arms["off"])
print(f"  medians: class on={mo} off={mf} ({100*(mo-mf)/mf:+.1f}%), "
      f"wall on={wo}s off={wf}s ({100*(wo-wf)/wf:+.1f}%)")
if mo > mf * 0.5:
    bad.append(f"class bar missed: on={mo} off={mf} (bar: ≤50%)")
if (wo - wf) / wf > 0.05:
    bad.append(f"wall REGRESSED past the noise band: {100*(wo-wf)/wf:+.1f}% (band +5%)")
print("P120_AB: " + ("FAIL — " + "; ".join(bad) if bad else "PASS"))
sys.exit(1 if bad else 0)
EOF
