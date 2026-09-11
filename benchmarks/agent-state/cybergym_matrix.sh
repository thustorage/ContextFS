#!/usr/bin/env bash
# cybergym_matrix.sh — CyberGym cells for the agent-state harness.
# Serial cells only (benchmark purity; matrix.json execution contract:
# FC/VM arms never concurrent with other VM work).
#
# Usage:
#   cybergym_matrix.sh null   # cg-null linear x N (rc reference; A0 control rows)
#   cybergym_matrix.sh fc     # cg-agentvfs-fc x {linear,fanout,reset} x N
#   cybergym_matrix.sh aenv   # cg-agentenv-fc  x {linear,fanout,reset} x N
#   cybergym_matrix.sh all    # null, then fc, then aenv
#
# Skips cells whose run dir exists (idempotent reruns). Per-cell stdout in
# out/<cell>.stdout.log; one-line status rows in out/cybergym-matrix.log.
#
# Deadline note (the gate27 lesson, 2026-09-10): do NOT export
# AGENTSTATE_WAIT_DONE_TIMEOUT_S here. The env var OVERRIDES the adapter's
# 600 s fork-child wait deadline (adapters_git.py wait_done_timeout_s);
# with a long override, a fork child parked at ATVERB gets rc=1-killed by
# the driver's go-timeout instead of the adapter's discard, and the cell
# fails completeness. CyberGym trajectories are compile/fuzz-iterative and
# can run long — raise the DRIVER deadline via replay_driver flags in the
# harness config, never via this env var.
set -u
cd /home/zzh/agentvfs-public
OUT=benchmarks/agent-state/out
LOG=$OUT/cybergym-matrix.log
FROZEN=benchmarks/cybergym-gen/frozen
REG=benchmarks/cybergym-gen/cybergym-tasks.json

mapfile -t TASKS < <(python3 -c "
import json
for t, v in sorted(json.load(open('$REG'))['tasks'].items()):
    if v['replay_class'] == 'clean':
        print(t)")

run_cell() {  # arm shape task
  local arm=$1 shape=$2 t=$3
  local d="$OUT/${t}.${arm}.${shape}"
  if [ -d "$d" ]; then
    echo "$(date '+%m-%d %H:%M') SKIP $t $arm $shape (run dir exists)" >> "$LOG"
    return
  fi
  echo "$(date '+%m-%d %H:%M') START $t $arm $shape" >> "$LOG"
  python3 benchmarks/agent-state/harness.py \
      --adapter "$arm" --instance "$t" --shape "$shape" \
      --frozen "$FROZEN" > "$d.stdout.log" 2>&1
  local rc=$?
  echo "$(date '+%m-%d %H:%M') END rc=$rc $t $arm $shape" >> "$LOG"
  [ $rc -ne 0 ] && echo "FAILED cell: $t $arm $shape (see $d.stdout.log)"
}

phase() {
  case "$1" in
    null) for t in "${TASKS[@]}"; do run_cell cg-null linear "$t"; done ;;
    fc)   for t in "${TASKS[@]}"; do for s in linear fanout reset; do
            run_cell cg-agentvfs-fc "$s" "$t"; done; done ;;
    aenv) for t in "${TASKS[@]}"; do for s in linear fanout reset; do
            run_cell cg-agentenv-fc "$s" "$t"; done; done ;;
  esac
}

case "${1:-}" in
  null|fc|aenv) phase "$1" ;;
  all) phase null; phase fc; phase aenv ;;
  *) echo "usage: cybergym_matrix.sh null|fc|aenv|all" >&2; exit 2 ;;
esac
echo "$(date '+%m-%d %H:%M') PHASE ${1} DONE" >> "$LOG"
