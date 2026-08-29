#!/usr/bin/env bash
# p77-bisect A/B — atime-only arm (§4bl bisect: the full attrcache-keep
# patch won engagement but REGRESSED wall +5.8% median; this arm keeps only
# the inode.c half — ATIME in the guest cache mask + atime-fill gating —
# and leaves fuse_dir_changed intact, so dir attr invalidation still fires).
# on-arm boots vmlinuz-atimeonly (compound stack + fuse-atime-cache.patch),
# off-arm vmlinuz-compound; the daemon side is IDENTICAL.
#
# fsdig8__pytest-5631 linear, 3+3 interleaved, census armed on ALL cells.
#
# Pre-registered bars:
#   engagement — on-arm getattr ≈ 8-9k (file-side storms absorbed; the dir
#                half stays stormy by design; off-arm ≈ 14.0k; full-patch
#                on-arm measured 7.0k); lookup/compound_ro unchanged
#   no-regression — step walls on ≤ off within the §4f noise band (the
#                question the bisect answers: is the dir-mtime staleness
#                hunk the wall regression?)
#   correctness — the dig's own rc_validation + completeness oracles
#
# Usage: OUT=<dir> bash scripts/spike/p77-atimeonly-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$REPO/out/p77-atimeonly-ab}"
KERNEL_ON=/mnt/disk/agentstate/fc-fixture/vmlinuz-atimeonly
KERNEL_OFF=/mnt/disk/agentstate/fc-fixture/vmlinuz-compound
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

[ -f "$KERNEL_ON" ] || { echo "missing $KERNEL_ON (ATTRCACHE=1 build-guest-kernel.sh)" >&2; exit 1; }
if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  if [ ! -f "$OUT/on-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_FC_KERNEL="$KERNEL_ON" python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/on-$i"
  fi
  if [ ! -f "$OUT/off-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_FC_KERNEL="$KERNEL_OFF" python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/off-$i"
  fi
done

echo "== engagement + wall (census):"
python3 - "$OUT" <<'EOF'
import glob, json, pathlib, sys
out = pathlib.Path(sys.argv[1])
for d in sorted(out.iterdir()):
    if not d.is_dir():
        continue
    files = glob.glob(str(d / "**" / "census-fs-*.jsonl"), recursive=True)
    ops = {}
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
    serve = sum(v[1] for v in ops.values())
    def c(op): return ops.get(op, [0, 0])[0]
    print(f"  {d.name:6s}: ops={tot} getattr={c('getattr')} lookup={c('lookup')} "
          f"compound_ro={c('compound_ro')} serve={serve//10**6}ms wall={wall}s")
EOF
