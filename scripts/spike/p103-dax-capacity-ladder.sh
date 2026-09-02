#!/usr/bin/env bash
# p103: DAX capacity ladder (v2 — custom capread initrd; v1's harness path
# never reached the guest: the FC arm's trajectory is BAKED into the
# fixture, harness --frozen is advisory there). Each cell boots the pylint
# fixture on a custom initrd (no 2.8 GiB RAM pre-fault), reads a FIXED
# marked set (first 3000 .so/.so.*/.py under /opt/miniconda3/lib +
# /usr/lib), prints CAPREAD_DONE, and holds idle. The host samples at
# 1 Hz: FC Pss sum (shared pages are split across mappers — the honest
# shared-copy metric), MemAvailable, PSI. DAX-on keeps ONE host copy of
# the marked set; DAX-off materializes N private guest page-cache copies.
# Ladder: N=1,4,8 x arm on/off. Not gate cells — no wall claim.
#
# Usage: NS="1 4 8" OUT=/mnt/disk/tmp/p103 bash scripts/spike/p103-dax-capacity-ladder.sh
# Env: CAP_HOLD (default 120 s), CAP_INST (default pylint-dev__pylint-4661).
set -uo pipefail

NS=${NS:-1 4 8}
ARMS=${ARMS:-on off}
CAP_HOLD=${CAP_HOLD:-120}
CAP_INST=${CAP_INST:-pylint-dev__pylint-4661}
OUT=${OUT:-/mnt/disk/tmp/p103}
FIX=${FIX:-/mnt/disk/agentstate/fc-fixture}
REPO=$(cd "$(dirname "$0")/../.." && pwd)
CELLDRV=$REPO/benchmarks/agent-state/p103_cell.py

if pgrep -af 'firecracker|nydusd|memsnap' | grep -v '/aenv/' >&2; then
    echo "p103: stray firecracker/nydusd/memsnap processes — aborting" >&2
    exit 1
fi
for v in dax plain; do
    [ -f "$FIX/irfs-capread-$v.cpio.gz" ] || {
        echo "p103: $FIX/irfs-capread-$v.cpio.gz missing (see README notes)" >&2
        exit 1; }
done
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

run_phase() {  # $1 = arm (on|off), $2 = N
    local arm=$1 n=$2 dax=1 ird=plain
    if [ "$arm" = off ]; then dax=0; fi
    [ "$dax" = 1 ] && ird=dax
    local csv="$OUT/sampler-$arm-n$n.csv"
    echo "== phase $arm N=$n (DAX=$dax) $(date +%T) =="
    sampler "$csv" &
    local spid=$!
    local pids=() i
    for i in $(seq 1 "$n"); do
        AGENTVFS_FC_DAX=$dax AGENTVFS_FC_POOL=0 CAP_HOLD=$CAP_HOLD \
            CAP_INST=$CAP_INST \
            AGENTVFS_FC_INITRD="$FIX/irfs-capread-$ird.cpio.gz" \
            python3 "$CELLDRV" "$OUT/$arm-n$n/c$i" \
            > "$OUT/$arm-n$n-c$i.log" 2>&1 &
        pids+=($!)
    done
    local rc=0 p
    for p in "${pids[@]}"; do wait "$p" || rc=1; done
    kill "$spid" 2>/dev/null
    wait "$spid" 2>/dev/null
    echo "== phase $arm N=$n done rc=$rc $(date +%T) =="
    return $rc
}

rc=0
for n in $NS; do
    for arm in $ARMS; do
        run_phase "$arm" "$n" || rc=1
    done
done

python3 - "$OUT" <<'EOF'
import csv, sys
from pathlib import Path
out = Path(sys.argv[1])
print(f"{'phase':12} {'peak_pss_GB':>11} {'late_pss_GB':>11} "
      f"{'min_avail_GB':>12} {'psi_max':>7}")
for f in sorted(out.glob("sampler-*.csv")):
    rows = list(csv.DictReader(open(f)))
    if not rows:
        continue
    pss = [int(r["fc_pss_kb"]) for r in rows]
    avail = [int(r["mem_avail_kb"]) for r in rows]
    psi = [float(r["psi_mem_some_avg10"]) for r in rows]
    tail = pss[-30:] if len(pss) >= 30 else pss
    tail.sort()
    print(f"{f.stem.replace('sampler-',''):12} {max(pss)/1e6:11.2f} "
          f"{tail[len(tail)//2]/1e6:11.2f} {min(avail)/1e6:12.2f} {max(psi):7.1f}")
EOF
exit $rc
