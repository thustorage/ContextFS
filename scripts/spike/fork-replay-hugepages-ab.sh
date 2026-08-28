#!/usr/bin/env bash
# §4az fork-replay residual — the hugepages arm of the A/B.
# Owner reserved vm.nr_hugepages (2026-08-28). hp = AGENTVFS_FC_HUGEPAGES=1
# (hugetlbfs-backed guests, the §4c granule-fill mechanism), stock = default.
# Cells: the two heaviest fanout cells (§4az: requests-6028 f2 ~110 s, sympy
# f2 ~101 s). FC cells strictly sequential; host otherwise idle.
# Usage: bash scripts/spike/fork-replay-hugepages-ab.sh (OUT= overrides).
set -euo pipefail
OUT="${OUT:-/mnt/disk/agentstate/fork-replay-hugepages-ab}"
mkdir -p "$OUT"

free_hp=$(awk '/HugePages_Free/{print $2}' /proc/meminfo)
echo "[fr-ab] HugePages_Free=$free_hp (the adapter raises if short)"

run() { # arm instance rep
  local arm="$1" inst="$2" rep="$3"
  local dir="$OUT/${arm}-${inst##*__}-${rep}"
  [[ -d "$dir" ]] && { echo "[fr-ab] skip $dir (exists)"; return; }
  echo "[fr-ab] $(date +%H:%M:%S) $arm $inst fanout rep$rep"
  ( cd benchmarks/agent-state && \
    AGENTVFS_FC_HUGEPAGES="$([ "$arm" = hp ] && echo 1 || echo 0)" \
    python3 harness.py --adapter agentvfs-fc --instance "$inst" \
      --shape fanout --out-dir "$dir" ) > "$OUT/${arm}-${inst##*__}-${rep}.log" 2>&1 \
    && echo "[fr-ab]   ok" || echo "[fr-ab]   FAILED (see log)"
}

for inst in psf__requests-6028 sympy__sympy-16597; do
  run stock "$inst" 1
  run hp "$inst" 1
done

python3 - <<'EOF' > "$OUT/summary.txt"
import glob, json, os, csv, io
OUT = os.environ.get("OUT", "/mnt/disk/agentstate/fork-replay-hugepages-ab")
for d in sorted(glob.glob(f"{OUT}/*-*")):
    if not os.path.isdir(d):
        continue
    name = os.path.basename(d)
    vds = glob.glob(f"{d}/*.agentvfs-fc.*/verbs-detail.jsonl")
    for line in open(vds[0]):
        r = json.loads(line)
        if r.get("verb") == "fork":
            print(f"{name:28s} fork/{r.get('label')} wall {r['latency_us']/1e6:7.2f} s")
    # f2 children suffix: steps-log rows at the guest-f2-c*.log tails —
    # exec rows with a duration column; report the heavy (>5 s) ones.
    for g in sorted(glob.glob(f"{d}/*.agentvfs-fc.*/run/guest-f2-c*.log")):
        rows = [r for r in csv.reader(io.StringIO(open(g).read())) if len(r) >= 7 and r[3] == "exec"]
        heavy = [(r[0], float(r[5])) for r in rows if r[5].replace('.','',1).isdigit() and float(r[5]) > 5]
        tot = sum(float(r[5]) for r in rows if r[5].replace('.','',1).isdigit())
        print(f"{name:28s} {os.path.basename(g):16s} exec_total {tot:7.2f} s  heavy {[f'{i}:{d:.1f}' for i,d in heavy]}")
EOF
echo "[fr-ab] summary -> $OUT/summary.txt"
cat "$OUT/summary.txt"
