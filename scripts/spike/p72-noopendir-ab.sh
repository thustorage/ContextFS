#!/usr/bin/env bash
# p72 A2 A/B — no_opendir negotiation (nydusd-side knob AGENTVFS_NOOPENDIR=1,
# read at create_vfs_backend; the kernel then sends READDIR/READDIRPLUS with
# fh=0 and no OPENDIR/RELEASEDIR pairs).
#
# fsdig8__pytest-5631 linear, 3+3 interleaved, census armed on BOTH arms.
#
# Pre-registered bars:
#   engagement — on-arm opendir/releasedir op counts ~0 (vs ~4.3k each),
#                tight x3; readdirplus carry the fh==0 path
#   serve      — on-arm loses the per-opendir snapshot build (p72 sizing:
#                opendir = 21% of daemon serve)
#   no-regression — step walls within the off-arm's §4f noise band
#   correctness — the dig's own rc_validation + completeness oracles
#
# Usage: OUT=<dir> bash scripts/spike/p72-noopendir-ab.sh
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$REPO/out/p72-noopendir-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  if [ ! -f "$OUT/on-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_NOOPENDIR=1 python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/on-$i"
  fi
  if [ ! -f "$OUT/off-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/off-$i"
  fi
done

echo "== engagement + serve (census):"
python3 - "$OUT" <<'EOF'
import glob, json, pathlib, statistics, sys
out = pathlib.Path(sys.argv[1])
for arm in ("on", "off"):
    for d in sorted(out.glob(f"{arm}-*")):
        files = glob.glob(str(d / "**" / "census-fs-*.jsonl"), recursive=True)
        ops, walls = {}, []
        for f in files:
            last = None
            for line in open(f):
                try: o = json.loads(line)
                except json.JSONDecodeError: continue
                if o.get("type") == "snap": last = o
            for op, v in last["fs"].items():
                cur = ops.setdefault(op, [0, 0])
                cur[0] += v[0]; cur[1] += v[1]
        s = list(d.glob("*/summary.json"))
        wall = json.loads(s[0].read_text())["wall_s"] if s else None
        tot = sum(v[0] for v in ops.values())
        od = ops.get("opendir", [0, 0]); rd = ops.get("releasedir", [0, 0])
        rp = ops.get("readdirplus", [0, 0]); rdd = ops.get("readdir", [0, 0])
        print(f"  {arm} {d.name}: ops={tot} opendir={od[0]} releasedir={rd[0]} "
              f"readdir={rdd[0]} readdirplus={rp[0]} "
              f"opendir_serve={od[1]/1e9:.3f}s wall={wall}s")
EOF
