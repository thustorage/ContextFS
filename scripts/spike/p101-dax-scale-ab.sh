#!/usr/bin/env bash
# p101: DAX value at scale — N CONCURRENT agentvfs-fc cells on the same
# instance, AGENTVFS_FC_DAX on vs off, interleaved reps. The mechanism
# under test: with DAX the marked base trees (/opt/miniconda3, /usr) are
# ONE host page-cache copy (the blobcache) mapped into every guest; with
# DAX off each guest materializes its own copy in guest RAM. Metrics,
# sampled at 1 Hz per phase: MemAvailable, SwapFree, PSI memory some/avg10,
# and the summed Pss of this run's firecracker processes (the sharp
# instrument — shared pages are split across mappers, private copies count
# in full). Plus per-cell wall from each summary.json.
#
# Usage: N=8 REPS=1 OUT=/mnt/disk/tmp/p101 bash scripts/spike/p101-dax-scale-ab.sh
# Env knobs: INST (default pylint-dev__pylint-4661), SHAPE (default linear).
# Pool is forced 0: N cells are the scale dimension; a warm VM per cell is
# not.
set -uo pipefail

N=${N:-8}
REPS=${REPS:-1}
INST=${INST:-pylint-dev__pylint-4661}
SHAPE=${SHAPE:-linear}
OUT=${OUT:-/mnt/disk/tmp/p101}
REPO=$(cd "$(dirname "$0")/../.." && pwd)
HARNESS=$REPO/benchmarks/agent-state

# ---- preflight: this spike owns the host's FC/nydusd capacity -----------
if pgrep -af 'firecracker|nydusd|memsnap' | grep -v '/aenv/' >&2; then
    echo "p101: stray firecracker/nydusd/memsnap processes — aborting" >&2
    exit 1
fi
[ -r /dev/userfaultfd ] && [ -w /dev/userfaultfd ] || {
    echo "p101: /dev/userfaultfd not accessible" >&2; exit 1; }
mkdir -p "$OUT"

sampler() {  # $1 = csv path; 1 Hz until killed
    echo "ts,mem_avail_kb,swap_free_kb,psi_mem_some_avg10,fc_pss_kb" > "$1"
    while :; do
        ts=$(date +%s)
        avail=$(awk '/^MemAvailable:/{print $2}' /proc/meminfo)
        swapf=$(awk '/^SwapFree:/{print $2}' /proc/meminfo)
        psi=$(awk -F'[= ]' '/^some/{print $3}' /proc/pressure/memory)
        pss=0
        for p in $(pgrep -f -- '--id agentstate-'); do
            v=$(awk '/^Pss:/{print $2}' "/proc/$p/smaps_rollup" 2>/dev/null)
            [ -n "$v" ] && pss=$((pss + v))
        done
        echo "$ts,$avail,$swapf,$psi,$pss" >> "$1"
        sleep 1
    done
}

run_phase() {  # $1 = arm (on|off), $2 = rep
    local arm=$1 rep=$2 dax=1
    [ "$arm" = off ] && dax=0
    local csv="$OUT/sampler-$arm-r$rep.csv"
    echo "== phase $arm r$rep (N=$N DAX=$dax) $(date +%T) =="
    sampler "$csv" &
    local spid=$!
    local pids=() i
    for i in $(seq 1 "$N"); do
        (cd "$HARNESS" && AGENTVFS_FC_DAX=$dax AGENTVFS_FC_POOL=0 \
            python3 harness.py --adapter agentvfs-fc --instance "$INST" \
            --shape "$SHAPE" --out-dir "$OUT/$arm-r$rep/n$i" \
            > "$OUT/$arm-r$rep-n$i.log" 2>&1) &
        pids+=($!)
    done
    local rc=0 p
    for p in "${pids[@]}"; do wait "$p" || rc=1; done
    kill "$spid" 2>/dev/null
    wait "$spid" 2>/dev/null
    echo "== phase $arm r$rep done rc=$rc $(date +%T) =="
    return $rc
}

rc=0
for rep in $(seq 1 "$REPS"); do
    for arm in ${ARMS:-on off}; do
        run_phase "$arm" "$rep" || rc=1
    done
done

# ---- per-cell outcomes ---------------------------------------------------
python3 - "$OUT" <<'EOF'
import json, sys
from pathlib import Path
out = Path(sys.argv[1])
for s in sorted(out.glob("*-r*/n*/*/summary.json")):
    d = s.parent
    j = json.loads(s.read_text())
    print(f"{d.parent.parent.name}/{d.parent.name}: wall={j['wall_s']}s "
          f"verbs={j['verbs']} rc_unexpected={j['rc_validation']['unexpected']} "
          f"complete={j['completeness']['ok']} err={j.get('error','-')}")
for d in sorted(out.glob("*-r*/n*/*")):
    if d.is_dir() and not (d / "summary.json").exists():
        print(f"{d.parent.parent.name}/{d.parent.name}: NO SUMMARY (cell died)")
EOF
exit $rc
