#!/usr/bin/env bash
# p121 DAX window follow-ups — three open questions from the v1/v2
# spikes (p121-dax-window-ab.sh / p121-dax-window-ladder.sh), one run:
#
#   Q1 knee: does 4096 MiB move past 2048's numbers, or is 2048 the
#      knee? (v2: sm 9031 -> 5650 -> 2036; rm floor ~1221 suspected to
#      be the end-of-run teardown, w4096 decides.)
#   Q2 restore cost: the window's live mappings are re-established at
#      restore (restore_dax_mappings ~85 us/map); a fuller window could
#      tax the rollback=restore envelope. Reset shape, w512 vs w2048,
#      read = rollback latency_us from perop.csv. Bar: reset-rollback
#      median at w2048 not regressed past +20% of w512 (the flip's
#      frozen-budget headroom check, matrix.json:87 = 1600 ms).
#   Q3 cross-shape engagement: sphinx-doc__sphinx-9229 linear, 1+1,
#      counts only (wall is n=1, never a verdict) — does the sm class
#      collapse on the second storm shape too.
#
# All cells aggregate-census armed, default posture otherwise.
# Usage: OUT=<dir> bash scripts/spike/p121-dax-window-followups.sh
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$REPO/out/p121-dax-window-followups}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

run_cell() { # $1=tag $2=instance $3=shape $4=window_mib
  if [ ! -f "$OUT/$1"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_FC_DAX_WINDOW="$4" python3 harness.py \
      --adapter agentvfs-fc --instance "$2" --shape "$3" \
      --out-dir "$OUT/$1"
  fi
}

for i in 1 2 3; do run_cell "q1-w4096-$i" pylint-dev__pylint-4661 linear 4096; done
for i in 1 2; do
  run_cell "q2-w512-$i"  pylint-dev__pylint-4661 reset 512
  run_cell "q2-w2048-$i" pylint-dev__pylint-4661 reset 2048
done
run_cell "q3-w512-1"  sphinx-doc__sphinx-9229 linear 512
run_cell "q3-w2048-1" sphinx-doc__sphinx-9229 linear 2048

echo "== p121 DAX window follow-ups:"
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
    # rollback latencies from perop.csv (ms)
    rb = []
    for p in d.glob("**/perop.csv"):
        for line in p.read_text().splitlines()[1:]:
            cols = line.split(",")
            if len(cols) > 5 and cols[4].startswith("rollback"):
                try:
                    rb.append(float(cols[5]) / 1000.0)
                except ValueError:
                    pass
    c = lambda op: ops.get(op, [0, 0])[0]
    n = lambda op: ops.get(op, [0, 0])[1]
    return {"wall": summ.get("wall_s"), "ops": sum(v[0] for v in ops.values()),
            "sm": c("setupmapping"), "rm": c("removemapping"),
            "map_ms": (n("setupmapping") + n("removemapping")) / 1e6,
            "rb_ms": rb}

def show(tag):
    rows = [cell(d) for d in sorted(out.iterdir())
            if d.is_dir() and d.name.startswith(tag)]
    for r in rows:
        print(f"  {tag}: ops={r['ops']} sm={r['sm']} rm={r['rm']} "
              f"map={r['map_ms']:.0f}ms wall={r['wall']}s rb_ms={r['rb_ms']}")
    return rows

print(" Q1 knee (pylint linear):")
q1 = show("q1-w4096")
print(" Q2 restore cost (pylint reset):")
q2a, q2b = show("q2-w512"), show("q2-w2048")
print(" Q3 engagement (sphinx linear):")
show("q3-w512")
show("q3-w2048")

if len(q1) == 3:
    sm = statistics.median(r["sm"] for r in q1)
    print(f" Q1: w4096 sm median {sm} (w2048 was 2036, w512 9031) -> "
          + ("knee NOT reached, climbs past 2048" if sm < 0.8 * 2036
             else "knee = 2048 (w4096 flat)"))
if q2a and q2b:
    ra = [x for r in q2a for x in r["rb_ms"]]
    rb = [x for r in q2b for x in r["rb_ms"]]
    if ra and rb:
        ma, mb = statistics.median(ra), statistics.median(rb)
        print(f" Q2: reset-rollback median w512 {ma:.0f} ms vs w2048 {mb:.0f} ms "
              f"({100*(mb-ma)/ma:+.1f}%, bar +20%)")
        if (mb - ma) / ma > 0.20:
            bad.append(f"Q2 restore envelope regressed past +20% ({ma:.0f} -> {mb:.0f} ms)")
print("P121_DAX_FOLLOWUPS: " + ("FAIL — " + "; ".join(bad) if bad else "PASS"))
sys.exit(1 if bad else 0)
EOF
