#!/usr/bin/env bash
# automationbench_matrix.sh — AutomationBench cells for the agent-state
# harness. Serial cells only (benchmark purity; matrix.json execution
# contract: FC/VM arms never concurrent with other VM work).
#
# Usage:
#   automationbench_matrix.sh null   # ab-null linear x 30 (rc reference; A0 control rows)
#   automationbench_matrix.sh fc     # ab-agentvfs-fc x {linear,fanout,reset} x 30
#   automationbench_matrix.sh aenv   # ab-agentenv-fc  x {linear,fanout,reset} x 30
#   automationbench_matrix.sh all    # null, then fc, then aenv
#
# Skips cells whose run dir exists (idempotent reruns). Per-cell stdout in
# out/<cell>.stdout.log; one-line status rows in out/automationbench-matrix.log.
#
# Deadline note (the toolathlon_matrix.sh lesson): do NOT export
# AGENTSTATE_WAIT_DONE_TIMEOUT_S here — it OVERRIDES the adapter's 600 s
# fork-child wait deadline (adapters_git.py wait_done_timeout_s), and on
# short heap-state trajectories a fork child's suffix slice overlaps the
# parent's c2 checkpoint verb (children park at ATVERB by design). With
# the 600 s default the adapter kills the parked child before the
# driver's own 900 s go-timeout and the cell passes; with a larger
# override the child rc=1s first and completeness fails.
set -u
cd /home/zzh/agentvfs-public
OUT=benchmarks/agent-state/out
LOG=$OUT/automationbench-matrix.log
FROZEN=benchmarks/automationbench-gen/frozen
REG=benchmarks/automationbench-gen/automationbench-tasks.json

mapfile -t TASKS < <(python3 -c "
import json
for t in sorted(json.load(open('$REG'))['tasks']):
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
    null) for t in "${TASKS[@]}"; do run_cell ab-null linear "$t"; done ;;
    fc)   for t in "${TASKS[@]}"; do for s in linear fanout reset; do
            run_cell ab-agentvfs-fc "$s" "$t"; done; done ;;
    aenv) for t in "${TASKS[@]}"; do for s in linear fanout reset; do
            run_cell ab-agentenv-fc "$s" "$t"; done; done ;;
  esac
}

case "${1:-}" in
  null|fc|aenv) phase "$1" ;;
  all) phase null; phase fc; phase aenv ;;
  *) echo "usage: automationbench_matrix.sh null|fc|aenv|all" >&2; exit 2 ;;
esac
echo "$(date '+%m-%d %H:%M') PHASE ${1} DONE" >> "$LOG"
