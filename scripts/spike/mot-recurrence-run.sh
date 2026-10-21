#!/usr/bin/env bash
# mot-recurrence-run.sh — run one representative linear cell per workload
# family with AGENTVFS_FC_KEEP=1 (the recurrence classifier,
# mot-recurrence.py, needs the kept store). Records cell-dir → kept-sandbox
# mapping in $OUT/cells.map. Runs sequentially: VM cells want an idle host.
#
# usage: OUT=/mnt/disk/tmp/mot-recurrence bash scripts/spike/mot-recurrence-run.sh [sweb tb ta cg ab ...]
set -u
REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-/mnt/disk/tmp/mot-recurrence}"
MAP="$OUT/cells.map"
mkdir -p "$OUT"
: > "$MAP"

snap() { ls /mnt/disk/asfc 2>/dev/null | sort; }

record() { # <family> <pre-snapshot>
  local fam=$1 pre=$2 cell new
  new=$(comm -13 <(echo "$pre") <(snap) | tr '\n' ',' | sed 's/,$//')
  for cell in "$OUT/$fam"/*agentvfs-fc.linear; do
    [ -f "$cell/verbs-detail.jsonl" ] || continue
    echo -e "$fam\t$cell\t$new" >> "$MAP"
    echo "    mapped: $cell <- asfc/$new"
  done
}

run_gate() { # <family> <gate-script> <KEY=VAL ...>
  local fam=$1 gate=$2; shift 2
  echo "=== $fam: $gate $*"
  local pre; pre="$(snap)"
  env AGENTVFS_FC_KEEP=1 "$@" OUT="$OUT/$fam" bash "$REPO/scripts/$gate" \
    > "$OUT/$fam.gate.log" 2>&1 || echo "WARN: $fam gate exited $?"
  record "$fam" "$pre"
}

run_direct() { # <family> <adapter> <instance>
  local fam=$1 arm=$2 inst=$3
  echo "=== $fam: harness $arm $inst linear"
  local pre; pre="$(snap)"
  mkdir -p "$OUT/$fam"
  (cd "$REPO/benchmarks/agent-state" && AGENTVFS_FC_KEEP=1 timeout 2400 \
    python3 harness.py --adapter "$arm" --instance "$inst" --shape linear \
    --out-dir "$OUT/$fam") > "$OUT/$fam.stdout.log" 2>&1 || echo "WARN: $fam exited $?"
  record "$fam" "$pre"
}

FAMS=("$@")
[ ${#FAMS[@]} -eq 0 ] && FAMS=(sweb tb ta cg ab)

for f in "${FAMS[@]}"; do
  case "$f" in
    sweb) run_direct sweb agentvfs-fc pylint-dev__pylint-4661 ;;
    tb)   run_gate tb gate26-tb-matrix.sh GATE_TB_TASKS=bun-sourcemap-leak GATE_TB_ARMS=tb-agentvfs-fc GATE_TB_SHAPES=linear GATE_TB_AENV=0 ;;
    ta)   run_gate ta gate27-toolathlon-matrix.sh GATE_TA_TASKS=excel-market-research GATE_TA_ARMS=ta-agentvfs-fc GATE_TA_SHAPES=linear GATE_TA_AENV=0 ;;
    cg)   run_gate cg gate28-cybergym-matrix.sh GATE_CG_TASKS=arvo-368 GATE_CG_ARMS=cg-agentvfs-fc GATE_CG_SHAPES=linear GATE_CG_AENV=0 ;;
    ab)   run_gate ab gate29-automationbench-matrix.sh GATE_AB_TASKS=finance.intercompany_balance_recon GATE_AB_ARMS=ab-agentvfs-fc GATE_AB_SHAPES=linear GATE_AB_AENV=0 ;;
    *)    echo "unknown family: $f" ;;
  esac
done
echo "DONE"
cat "$MAP"
