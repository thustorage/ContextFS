#!/usr/bin/env bash
# p94 — guest-side compound-decline skip A/B (the p91 residual, §4cg):
# vmlinuz-compound rebuilt with fuse-compound-dax-skip.patch (never compound
# an S_DAX inode — the daemon declines those unconditionally, so the attempt
# is a guaranteed-wasted round trip: 44% of compound attempts on the flipped
# posture, p92 census).
#
# Arms (fsdig8 reset, census armed, 2+2 interleaved):
#   old = vmlinuz-compound-noskip (the p92 kernel)
#   new = vmlinuz-compound        (with the skip)
# Assertions: declines ~0 on new (vs ~5.7k), compound served unchanged,
# total ops down by ~the decline count, oracles green both arms.
#
# Usage: bash scripts/spike/p94-compound-daxskip-ab.sh   (host idle)
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO/benchmarks/agent-state"
OUT="${OUT:-/mnt/disk/tmp/p94-daxskip-ab}"
mkdir -p "$OUT"
FIX=/mnt/disk/agentstate/fc-fixture

wait_clear() {
  for _ in $(seq 1 240); do
    if ! pgrep -af 'firecracker|nydusd|memsnap' | grep -v '/aenv/' | grep -q .; then
      return 0
    fi
    sleep 0.5
  done
  echo "processes still alive after 120 s" >&2
  return 1
}

wait_clear

for i in 1 2; do
  for arm in old new; do
    cell="$OUT/$arm-$i"
    [ -f "$cell"/*/run/rc-validation.json ] && continue
    if [ "$arm" = old ]; then K="$FIX/vmlinuz-compound-noskip"; else K="$FIX/vmlinuz-compound"; fi
    echo "== p94 $arm-$i (kernel $(basename "$K"))"
    env AGENTVFS_FC_CENSUS=1 AGENTVFS_FC_KERNEL="$K" python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape reset \
      --out-dir "$cell" >/dev/null
    wait_clear
  done
done

python3 - "$OUT" <<'PY'
import glob, json, sys

out = sys.argv[1]
print(f"{'cell':<8} {'compound':>8} {'declines':>8} {'total_ops':>9} {'wall_s':>7} {'rc_ok':>5}")
for cell in sorted(glob.glob(f"{out}/*-*")):
    runs = glob.glob(f"{cell}/*/run")
    if not runs:
        continue
    rc = json.load(open(runs[0] + "/rc-validation.json"))
    wall = json.load(open(glob.glob(f"{cell}/*/summary.json")[0])).get("wall_s")
    comp = decl = ops = 0
    for f in glob.glob(f"{cell}/**/census-fs-*.jsonl", recursive=True):
        last = None
        for line in open(f):
            try: o = json.loads(line)
            except json.JSONDecodeError: continue
            if o.get("type") == "snap": last = o
        if last:
            comp += last.get("fs", {}).get("compound_ro", [0])[0]
            decl += last.get("stages", {}).get("compound_ro.decline", [0,0,0,0])[0]
            ops += sum(v[0] for v in last.get("fs", {}).values())
    name = cell.split("/")[-1]
    print(f"{name:<8} {comp:>8} {decl:>8} {ops:>9} {wall:>7.1f} {str(rc['completeness']['ok']):>5}")
PY
