#!/usr/bin/env bash
# p76 A/B — the no_writeback bundle (the §4be owner decision, priced at
# §4bh: the full flush class = 14.4% of ops). on-arm AGENTVFS_NO_WRITEBACK=1:
# WRITEBACK_CACHE stripped at INIT (nydusd VfsOptions) + FOPEN_NOFLUSH on
# every open/create (AgentVfs) — the kernel honors NOFLUSH only without
# writeback, so the on-arm's flush class should collapse; a dirty RW
# handle's staged drain moves FLUSH→RELEASE (durability unchanged).
#
# fsdig8__pytest-5631 linear, 3+3 interleaved, census armed on ALL cells.
#
# Pre-registered bars:
#   engagement  — on-arm flush.ro AND flush.rw ≈ 0 (vs ~0.9k + ~14.9k);
#                 open.noflush == open+create; flush.ro_noflush == 0
#                 (a flush on a NOFLUSH'd handle = kernel ignoring the flag)
#   write shape — write op count/bytes printed both arms (writethrough
#                 loses guest write coalescing — count may RISE; measure,
#                 don't assume)
#   no-regression — step walls on ≤ off within the §4f noise band; the
#                 hoped-for win is the −14.4% op class
#   correctness — the dig's own rc_validation + completeness oracles
#                 (a shared-writable-mmap consumer would fail here)
#
# Post-flip note (§4bp, 2026-08-29): the knob defaults ON now, so the
# script pins BOTH arms — on =1, off =0 (an unpinned "off" arm would
# engage). The pinned re-run doubles as the stacked wall reading on the
# final posture (memo+defer default-on).
#
# Usage: OUT=<dir> bash scripts/spike/p76-no-writeback-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$REPO/out/p76-no-writeback-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

# 2026-08-30 (p80): the resident AgentENV server's warm FC pool/sandboxes
# (…/aenv/…) are not ours — only agentstate-cell daemons block.
if pgrep -af 'firecracker|nydusd' | grep -v '/aenv/' | grep -q .; then
  echo "leftover agentstate firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  if [ ! -f "$OUT/on-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_NO_WRITEBACK=1 python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/on-$i"
  fi
  if [ ! -f "$OUT/off-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_NO_WRITEBACK=0 python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/off-$i"
  fi
done

echo "== engagement + write shape + wall (census):"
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
            cur = ops.setdefault(op, [0, 0, 0])
            cur[0] += v[0]; cur[1] += v[1]; cur[2] += v[3]
        for st, v in last.get("stages", {}).items():
            cur = stages.setdefault(st, [0, 0])
            cur[0] += v[0]; cur[1] += v[1]
    s = list(d.glob("*/summary.json"))
    wall = json.loads(s[0].read_text())["wall_s"] if s else None
    tot = sum(v[0] for v in ops.values())
    def c(op): return ops.get(op, [0, 0, 0])[0]
    def g(st): return stages.get(st, [0, 0])[0]
    print(f"  {d.name:6s}: ops={tot} flush={c('flush')} "
          f"(ro={g('flush.ro')} rw={g('flush.rw')} on_noflushd={g('flush.ro_noflush')}) "
          f"open.noflush={g('open.noflush')} (open={c('open')} create={c('create')}) "
          f"write={c('write')}/{ops.get('write',[0,0,0])[2]//2**20}MiB wall={wall}s")
EOF
