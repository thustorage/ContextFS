#!/usr/bin/env bash
# p121 DAX window-capacity A/B — decides the mechanism behind the
# post-p120 top census class (setupmapping+removemapping = 16-28% of
# ops, 42-66% of daemon serve on the p121 attribution; see
# scripts/spike/p121_post_notify_report.py output).
#
# The question: is the map/unmap volume RECLAIM-driven (256-range
# capacity thrash -> a bigger window collapses it) or LIFECYCLE-driven
# (guest tears down mappings at its own pace regardless of free
# capacity -> window size changes nothing)?
#
# Same cell both arms: pylint-dev__pylint-4661 linear (the most
# map-heavy census shape), aggregate census armed (snap totals only —
# the detail stream's per-release write+flush would inflate the release
# serve class we are comparing), 2+2 interleaved (the §4f single-run-
# noise rule), window 512 MiB (default) vs 2048 MiB.
#
# Usage: OUT=<dir> bash scripts/spike/p121-dax-window-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
INST="${INST:-pylint-dev__pylint-4661}"
OUT="${OUT:-$REPO/out/p121-dax-window-ab-$INST}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2; do
  if [ ! -f "$OUT/w2048-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_FC_DAX_WINDOW=2048 python3 harness.py \
      --adapter agentvfs-fc --instance "$INST" --shape linear \
      --out-dir "$OUT/w2048-$i"
  fi
  if [ ! -f "$OUT/w512-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_FC_DAX_WINDOW=512 python3 harness.py \
      --adapter agentvfs-fc --instance "$INST" --shape linear \
      --out-dir "$OUT/w512-$i"
  fi
done

echo "== p121 DAX window A/B ($INST linear, w2048 vs w512):"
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
    n = lambda op: ops.get(op, [0, 0])[1]
    return {"wall": wall, "ops": sum(v[0] for v in ops.values()),
            "sm": c("setupmapping"), "rm": c("removemapping"),
            "sm_serve_ms": n("setupmapping") / 1e6, "rm_serve_ms": n("removemapping") / 1e6}

arms = {}
for arm in ("w2048", "w512"):
    rows = [cell(d) for d in sorted(out.iterdir())
            if d.is_dir() and d.name.startswith(arm + "-")]
    arms[arm] = rows
    for i, r in enumerate(rows):
        print(f"  {arm}-{i+1}: ops={r['ops']} sm={r['sm']} rm={r['rm']} "
              f"map_serve={r['sm_serve_ms']+r['rm_serve_ms']:.0f}ms wall={r['wall']}s")

if any(len(v) < 2 for v in arms.values()):
    bad.append("missing cells")
else:
    m = lambda arm, k: statistics.median(r[k] for r in arms[arm])
    print(f"  medians: sm {m('w2048','sm')} vs {m('w512','sm')} "
          f"({100*(m('w2048','sm')-m('w512','sm'))/m('w512','sm'):+.1f}%), "
          f"wall {m('w2048','wall')}s vs {m('w512','wall')}s "
          f"({100*(m('w2048','wall')-m('w512','wall'))/m('w512','wall'):+.1f}%)")
    sm_ratio = m("w2048", "sm") / max(m("w512", "sm"), 1)
    verdict = ("CAPACITY-BOUND (reclaim churn): window sizing is the lever"
               if sm_ratio <= 0.7 else
               "LIFECYCLE-BOUND (guest teardown pace): capacity does not move it"
               if sm_ratio >= 0.9 else "MIXED (0.7-0.9): both mechanisms live")
    print(f"  mechanism verdict: {verdict} (sm ratio {sm_ratio:.2f})")
print("P121_DAX_WINDOW_AB: " + ("FAIL — " + "; ".join(bad) if bad else "PASS"))
sys.exit(1 if bad else 0)
EOF
