#!/usr/bin/env bash
# toolathlon_matrix.sh — Toolathlon cells for the agent-state harness.
# Serial cells only (benchmark purity; matrix.json execution contract:
# FC/VM arms never concurrent with other VM work).
#
# Usage:
#   toolathlon_matrix.sh null   # ta-null linear x 14 (rc reference; A0 control rows)
#   toolathlon_matrix.sh fc     # ta-agentvfs-fc x {linear,fanout,reset} x 14
#   toolathlon_matrix.sh aenv   # ta-agentenv-fc  x {linear,fanout,reset} x 14
#   toolathlon_matrix.sh all    # null, then fc, then aenv
#
# Skips cells whose run dir exists (idempotent reruns). Per-cell stdout in
# out/<cell>.stdout.log; one-line status rows in out/toolathlon-matrix.log.
#
# Deadline note (2026-09-10, 6/14 fanout cells failed before this fix):
# do NOT export AGENTSTATE_WAIT_DONE_TIMEOUT_S here. tb_matrix.sh sets
# 7200 for its multi-hour trajectories, but the env var OVERRIDES the
# adapter's 600 s fork-child wait deadline (adapters_git.py
# wait_done_timeout_s), and on short Toolathlon trajectories a fork
# child's suffix slice overlaps the parent's c2 checkpoint verb — the
# child parks at ATVERB by design (children are discarded after
# measurement, adapters_fc.py _fork). With the 600 s default the adapter
# kills the parked child before the driver's own 900 s go-timeout
# (replay_driver.py _wait_go_serial_loop: 1800 x 0.5 s) and the cell
# passes (gate27 evidence, same tasks); with 7200 the child rc=1s first
# and completeness fails. All Toolathlon workloads finish far inside 600 s.
set -u
cd /home/zzh/agentvfs-public
OUT=benchmarks/agent-state/out
LOG=$OUT/toolathlon-matrix.log
FROZEN=benchmarks/toolathlon-gen/frozen
REG=benchmarks/toolathlon-gen/toolathlon-tasks.json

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
    null) for t in "${TASKS[@]}"; do run_cell ta-null linear "$t"; done ;;
    fc)   for t in "${TASKS[@]}"; do for s in linear fanout reset; do
            run_cell ta-agentvfs-fc "$s" "$t"; done; done ;;
    aenv) for t in "${TASKS[@]}"; do for s in linear fanout reset; do
            run_cell ta-agentenv-fc "$s" "$t"; done; done ;;
  esac
}

case "${1:-}" in
  null|fc|aenv) phase "$1" ;;
  all) phase null; phase fc; phase aenv ;;
  *) echo "usage: toolathlon_matrix.sh null|fc|aenv|all" >&2; exit 2 ;;
esac
echo "$(date '+%m-%d %H:%M') PHASE ${1} DONE" >> "$LOG"
