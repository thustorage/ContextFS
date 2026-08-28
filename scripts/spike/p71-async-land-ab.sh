#!/usr/bin/env bash
# p71 — the mem-side async land (--defer-land) cell-level A/B.
# Owner-directed (2026-08-28): the §4bc lever, built. ON = AGENTVFS_FC_ASYNC_LAND=1
# (the fs-arm default), OFF = =0 (the byte-identical sync split). Interleaved
# cells share host drift; FC cells strictly sequential; host otherwise idle.
#
# Cells: sympy reset ×2 ON / ×1 OFF (the §4bc tail-heavy cell), pytest reset
# ×2/×2 (the strongest functional oracle), requests-1921 linear ×2/×2 (the
# steady-state band). Usage: bash scripts/spike/p71-async-land-ab.sh (OUT=
# overrides the results tree).
set -euo pipefail
OUT="${OUT:-/mnt/disk/agentstate/p71-async-land-ab}"
mkdir -p "$OUT"

run() { # arm instance shape rep
  local arm="$1" inst="$2" shape="$3" rep="$4"
  local dir="$OUT/${arm}-${inst##*__}-${shape}-${rep}"
  [[ -d "$dir" ]] && { echo "[p71-ab] skip $dir (exists)"; return; }
  echo "[p71-ab] $(date +%H:%M:%S) $arm $inst $shape rep$rep"
  ( cd benchmarks/agent-state && \
    AGENTVFS_FC_ASYNC_LAND="$([ "$arm" = on ] && echo 1 || echo 0)" \
    python3 harness.py --adapter agentvfs-fc --instance "$inst" \
      --shape "$shape" --out-dir "$dir" ) > "$OUT/${arm}-${inst##*__}-${shape}-${rep}.log" 2>&1 \
    && echo "[p71-ab]   ok" || echo "[p71-ab]   FAILED (see log)"
}

for spec in \
  "sympy__sympy-16597 reset 2 1" \
  "pytest-dev__pytest-5631 reset 2 2" \
  "psf__requests-1921 linear 2 2"; do
  read -r inst shape on_reps off_reps <<< "$spec"
  for rep in $(seq 1 "$on_reps"); do run on "$inst" "$shape" "$rep"; done
  for rep in $(seq 1 "$off_reps"); do run off "$inst" "$shape" "$rep"; done
done

python3 - <<'EOF' > "$OUT/summary.txt"
import json, glob, os
OUT = os.environ.get("OUT", "/mnt/disk/agentstate/p71-async-land-ab")
print(f"{'cell':34s} {'verb':10s} {'lat_ms':>8} {'live_hash':>9} {'land_ms':>7} {'watermark':>9}")
for d in sorted(glob.glob(f"{OUT}/*-*-*")):
    if not os.path.isdir(d):
        continue
    vd = f"{d}/{os.path.basename(d).split('-',1)[1] if False else ''}"
    vds = glob.glob(f"{d}/*.agentvfs-fc.*/verbs-detail.jsonl")
    if not vds:
        print(os.path.basename(d), "NO verbs-detail"); continue
    for line in open(vds[0]):
        r = json.loads(line)
        if r.get("verb") not in ("checkpoint", "rollback"):
            continue
        print(f"{os.path.basename(d):34s} {r['verb']+'/'+(r.get('label') or ''):10s} "
              f"{r.get('latency_us',0)/1000:8.0f} {r.get('live_hash_us',0)/1000:9.0f} "
              f"{r.get('mem_land_us',0)/1000:7.0f} {r.get('mem_watermark','-'):>9}")
    sv = glob.glob(f"{d}/*.agentvfs-fc.*/summary.json")
    if sv:
        s = json.load(open(sv[0]))
        print(f"{os.path.basename(d):34s} rc_mismatch={s.get('rc_mismatch')} status={s.get('status')}")
EOF
echo "[p71-ab] summary -> $OUT/summary.txt"
cat "$OUT/summary.txt"
