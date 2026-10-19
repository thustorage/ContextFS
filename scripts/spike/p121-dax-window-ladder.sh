#!/usr/bin/env bash
# p121 DAX window ladder v2 — the wall-clock follow-through of
# p121-dax-window-ab.sh (which pinned the mechanism: CAPACITY-BOUND,
# setupmapping −77% at 512→2048 MiB on pylint linear; its wall read was
# poisoned by the session's first-cell cold artifact at n=2).
#
# v2: one discarded warmup cell first (warms the fixture blobcache and
# the shared DAX cache), then three arms 512/1024/2048 MiB x 3 counted,
# fully interleaved, medians reported. Reuses any completed arm cell
# whose rc-validation.json already exists under the same OUT (the v1
# 512/2048 pairs seed two of the arms when OUT is unchanged).
#
# Bars (pre-registered before the run):
#   engagement — setupmapping median drops >=50% from w512 to the knee arm
#   wall       — knee arm median wall not regressed past +5% of w512
#   oracle     — every cell's rc-validation passes
# Knee read: w4096-equivalent arms only if 2048 is not flat vs 1024.
#
# Usage: INST=pylint-dev__pylint-4661 OUT=<dir> bash scripts/spike/p121-dax-window-ladder.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
INST="${INST:-pylint-dev__pylint-4661}"
OUT="${OUT:-$REPO/out/p121-dax-window-ladder-$INST}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

run_cell() { # $1=tag $2=window_mib
  if [ ! -f "$OUT/$1"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_FC_DAX_WINDOW="$2" python3 harness.py \
      --adapter agentvfs-fc --instance "$INST" --shape linear \
      --out-dir "$OUT/$1"
  fi
}

# warmup: same instance, default window, output never read
if [ ! -f "$OUT/warmup"/*/run/rc-validation.json ]; then
  AGENTVFS_FC_CENSUS=1 python3 harness.py \
    --adapter agentvfs-fc --instance "$INST" --shape linear \
    --out-dir "$OUT/warmup" >/dev/null
fi
echo "[p121] warmup done"

for i in 1 2 3; do
  run_cell "w512-$i" 512
  run_cell "w1024-$i" 1024
  run_cell "w2048-$i" 2048
done

echo "== p121 DAX window ladder ($INST linear, warmup discarded):"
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
    rc = summ.get("rc_validation", {})
    ok = (rc.get("unexpected", 1) == 0
          and summ.get("completeness", {}).get("ok", False))
    if not ok:
        bad.append(f"{d.name}: validation failed")
    c = lambda op: ops.get(op, [0, 0])[0]
    n = lambda op: ops.get(op, [0, 0])[1]
    return {"wall": summ.get("wall_s"), "ops": sum(v[0] for v in ops.values()),
            "sm": c("setupmapping"), "rm": c("removemapping"),
            "map_ms": (n("setupmapping") + n("removemapping")) / 1e6}

arms = {}
for arm in ("w512", "w1024", "w2048"):
    rows = [cell(d) for d in sorted(out.iterdir())
            if d.is_dir() and d.name.startswith(arm + "-")]
    arms[arm] = rows
    for i, r in enumerate(rows):
        print(f"  {arm}-{i+1}: ops={r['ops']} sm={r['sm']} rm={r['rm']} "
              f"map_serve={r['map_ms']:.0f}ms wall={r['wall']}s")

if any(len(v) < 3 for v in arms.values()):
    bad.append("missing cells")
else:
    m = lambda arm, k: statistics.median(r[k] for r in arms[arm])
    print(f"  {'arm':<7} {'sm':>6} {'rm':>6} {'map_ms':>7} {'ops':>7} {'wall':>6}")
    for arm in ("w512", "w1024", "w2048"):
        print(f"  {arm:<7} {m(arm,'sm'):>6} {m(arm,'rm'):>6} "
              f"{m(arm,'map_ms'):>6.0f} {m(arm,'ops'):>7} {m(arm,'wall'):>5.1f}s")
    sm512 = m("w512", "sm")
    knee = "w2048" if m("w2048", "sm") < 0.9 * m("w1024", "sm") else "w1024"
    print(f"  knee arm: {knee}")
    if m(knee, "sm") > sm512 * 0.5:
        bad.append(f"engagement bar missed: {knee} sm {m(knee,'sm')} vs w512 {sm512}")
    if (m(knee, "wall") - m("w512", "wall")) / m("w512", "wall") > 0.05:
        bad.append(f"wall regressed past +5%: {m(knee,'wall')}s vs {m('w512','wall')}s")
print("P121_DAX_LADDER: " + ("FAIL — " + "; ".join(bad) if bad else "PASS"))
sys.exit(1 if bad else 0)
EOF
