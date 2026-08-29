#!/usr/bin/env bash
# p73 B1 A/B — compound read-only open (vendor opcode FUSE_COMPOUND_RO,
# guest kernel patch + daemon knob; one round trip replaces an RO
# small-file open+read+flush+release chain, the reply filling the guest
# page cache directly).
#
# fsdig8__pytest-5631 linear, 3+3 interleaved, census armed on ALL cells.
#   on      — vmlinuz-compound + AGENTVFS_COMPOUND_RO=1
#   off     — the pre-flip production shape, BOTH PINNED (stock vmlinuz +
#             AGENTVFS_COMPOUND_RO=0): since the 2026-08-29 flip the daemon
#             defaults the knob ON and the fs-arm kernel to
#             vmlinuz-compound — an unpinned "off" arm would engage.
#   ctl-keng — vmlinuz-compound, knob OFF: the guest offers, the daemon
#              stays silent → fc->compound_ro stays 0, stock path (zero
#              compound_ro ops, wall ≈ off-arm)
#   ctl-darm — stock vmlinuz, knob ON: the daemon advertises, the guest
#              never offers → never engages (zero compound_ro ops)
#
# Pre-registered bars:
#   engagement — on-arm compound_ro op count ≈ 7k/cell (p72 sizing: the
#                compound-RO scope ≈ 14.4% of all ops, ~7k RO chains with
#                mean 1.1 reads); open/read/flush/release drop by the
#                compounded class; declines stay small
#   serve      — the compounded ops' serve time collapses into one op
#   no-regression — step walls −≥8% median vs off-arm (the spec's bar);
#                control cells within the §4f noise band
#   correctness — the dig's own rc_validation + completeness oracles
#
# Usage: OUT=<dir> bash scripts/spike/p73-compound-ab.sh
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$REPO/out/p73-compound-ab}"
KERNEL_COMPOUND=/mnt/disk/agentstate/fc-fixture/vmlinuz-compound
KERNEL_STOCK=/mnt/disk/agentstate/fc-fixture/vmlinuz
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

[ -f "$KERNEL_COMPOUND" ] || { echo "missing $KERNEL_COMPOUND" >&2; exit 1; }
if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  if [ ! -f "$OUT/on-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_COMPOUND_RO=1 \
      AGENTVFS_FC_KERNEL="$KERNEL_COMPOUND" python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/on-$i"
  fi
  if [ ! -f "$OUT/off-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_COMPOUND_RO=0 \
      AGENTVFS_FC_KERNEL="$KERNEL_STOCK" python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/off-$i"
  fi
done
# Control cells (one each): engagement must be ZERO on both.
if [ ! -f "$OUT/ctl-keng"/*/run/rc-validation.json ]; then
  AGENTVFS_FC_CENSUS=1 AGENTVFS_COMPOUND_RO=0 \
    AGENTVFS_FC_KERNEL="$KERNEL_COMPOUND" python3 harness.py \
    --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
    --out-dir "$OUT/ctl-keng"
fi
if [ ! -f "$OUT/ctl-darm"/*/run/rc-validation.json ]; then
  AGENTVFS_FC_CENSUS=1 AGENTVFS_COMPOUND_RO=1 \
    AGENTVFS_FC_KERNEL="$KERNEL_STOCK" python3 harness.py \
    --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
    --out-dir "$OUT/ctl-darm"
fi

echo "== engagement + serve (census):"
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
            cur = ops.setdefault(op, [0, 0])
            cur[0] += v[0]; cur[1] += v[1]
        for st, v in last.get("stages", {}).items():
            cur = stages.setdefault(st, [0, 0])
            cur[0] += v[0]; cur[1] += v[1]
    s = list(d.glob("*/summary.json"))
    wall = json.loads(s[0].read_text())["wall_s"] if s else None
    tot = sum(v[0] for v in ops.values())
    def c(op): return ops.get(op, [0, 0])[0]
    dec = stages.get("compound_ro.decline", [0, 0])[0]
    print(f"  {d.name:10s}: ops={tot} compound_ro={c('compound_ro')} "
          f"decline={dec} open={c('open')} read={c('read')} "
          f"flush={c('flush')} release={c('release')} wall={wall}s")
EOF
