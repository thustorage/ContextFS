#!/usr/bin/env bash
# p78 A/B — the Phase-17 opt-in reducers re-measured on the post-p76
# profile (§4k redux; items 3+4 of the §4bi menu). on-arm:
# AGENTVFS_DEFER_FSYNC_MS=50 (17-F2 deferred Tier 2 — the §4bi fsync class,
# 52–56% of serve) + AGENTVFS_ATTRS_MEMO=1 (17-A attrs memo — cuts
# probe_attrs inside the p72 fh0 snapshot rebuilds, the §4bi readdirplus
# class). Both knobs are landed, opt-in, and the defer one's contract edit
# is owner-approved (design-doc §4.2 rider); this A/B re-prices them on the
# current profile for a default-on decision. The fh0 readdirplus path did
# not exist in the §4k shape — the memo's effect on it is measured fresh.
#
# fsdig8__pytest-5631 linear, 3+3 interleaved, census armed on ALL cells.
#
# Pre-registered bars:
#   fsync      — on-arm fsync serve collapses (§4k: 2.6–3.2 s → 4–10 ms/step)
#   readdirplus — probe_attrs cut ≈ −67% (§4j memo number) on fh0 rebuilds
#   serve      — total serve −50%..−62% (§4k band) on the current profile
#   wall       — step walls: win expected (§4k measured −15…−19% on the
#                pytest step; whole-cell bar: beyond the §4f noise band)
#   correctness — the dig's own rc_validation + completeness oracles
#
# Usage: OUT=<dir> bash scripts/spike/p78-reducers-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$REPO/out/p78-reducers-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  if [ ! -f "$OUT/on-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_DEFER_FSYNC_MS=50 AGENTVFS_ATTRS_MEMO=1 \
      python3 harness.py --adapter agentvfs-fc --instance fsdig8__pytest-5631 \
      --shape linear --out-dir "$OUT/on-$i"
  fi
  if [ ! -f "$OUT/off-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/off-$i"
  fi
done

echo "== engagement + serve + wall (census):"
python3 - "$OUT" <<'EOF'
import glob, json, pathlib, sys
out = pathlib.Path(sys.argv[1])
for d in sorted(out.iterdir()):
    if not d.is_dir():
        continue
    files = glob.glob(str(d / "**" / "census-fs-*.jsonl"), recursive=True)
    ops, stages = {}, {}
    for f in files:
        last = None
        for line in open(f):
            try: o = json.loads(line)
            except json.JSONDecodeError: continue
            if o.get("type") == "snap": last = o
        for op, v in last["fs"].items():
            cur = ops.setdefault(op, [0, 0]); cur[0] += v[0]; cur[1] += v[1]
        for st, v in last.get("stages", {}).items():
            cur = stages.setdefault(st, [0, 0]); cur[0] += v[0]; cur[1] += v[1]
    s = list(d.glob("*/summary.json"))
    wall = json.loads(s[0].read_text())["wall_s"] if s else None
    tot = sum(v[0] for v in ops.values())
    serve = sum(v[1] for v in ops.values())
    def c(op): return ops.get(op, [0, 0])[0]
    def ms(k): return ops.get(k, [0, 0])[1] // 10**6
    def sms(st): return stages.get(st, [0, 0])[1] // 10**6
    def sc(st): return stages.get(st, [0, 0])[0]
    print(f"  {d.name:6s}: ops={tot} serve={serve//10**6}ms "
          f"fsync={c('fsync')}/{ms('fsync')}ms rd+={c('readdirplus')}/{ms('readdirplus')}ms "
          f"tier2={sms('store.tier2_fsync')}ms probe_attrs={sms('opendir.probe_attrs')}ms "
          f"memo(h/m)={sc('attrs.memo_hit')}/{sc('attrs.memo_miss')} wall={wall}s")
EOF
