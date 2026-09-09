#!/usr/bin/env bash
# Gate 26 — terminal-bench family regression gate for the agent-state harness.
#
# Slim, fast subset of the §3i matrix (baselines-config.md): 4 diverse frozen
# terminal-bench-4.0 tasks x {linear,fanout,reset} x {tb-agentvfs-fc,
# tb-agentenv-fc} plus the tb-null linear reference per task. Asserts, per
# cell: completeness ok + zero unexpected rc mismatches (cross-arm vs the
# tb-null reference) + per-shape wall budget.
#
# Task set (the fix-class coverage from the §3i run):
#   bun-sourcemap-leak       fast (47 steps), node/bun tooling
#   wal-recovery-ordering    slim python:* layout (/usr/local/bin only), no pgrep
#   freecad-spring-clip      conda env + PYTHONPATH class (image ENV baking)
#   production-planning      /tmp-heavy IO, dump/restore content-sensitive
#
# Budgets (frozen 2026-09-09, evidence: the §3i matrix walls — max observed
# linear 1221 s / fanout 618 s / reset 378 s; budgets ≈2x. A breach fails the
# gate; re-budgeting is a separate reviewed commit, not a retcon):
#   linear 2400s, fanout 1500s, reset 900s (env overrides for debugging only).
#
# Usage: scripts/gate26-tb-matrix.sh
#   OUT=...                      results tree (default /mnt/disk/tmp/gate26-tb; host tmp policy: never /tmp)
#   GATE_TB_TASKS="t,..."        subset (default: the 4 above)
#   GATE_TB_ARMS="arm,..."       subset of {tb-agentvfs-fc,tb-agentenv-fc}
#   GATE_TB_SHAPES="s,..."       subset (default: linear,fanout,reset)
#   GATE_TB_AENV=0               skip the agentenv arm entirely (no server needed)
#   GATE_TB_SKIP_PREFLIGHT=1     skip rootfs/fixture/server preflight
#   GATE_TB_BUDGET_{LINEAR,FANOUT,RESET}=seconds
# Protocol: all cells serial — FC/VM arms never overlap other VM work
# (matrix.json execution contract).
set -u -o pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${OUT:-/mnt/disk/tmp/gate26-tb}"
LOG="$OUT/gate26.log"
FROZEN="$REPO/benchmarks/terminal-bench-gen/frozen"
REG="$REPO/benchmarks/terminal-bench-gen/tb-tasks.json"
FIX=/mnt/disk/agentstate/fc-fixture

TASKS="${GATE_TB_TASKS:-bun-sourcemap-leak,wal-recovery-ordering,freecad-spring-clip,production-planning}"
ARMS="${GATE_TB_ARMS:-tb-agentvfs-fc,tb-agentenv-fc}"
SHAPES="${GATE_TB_SHAPES:-linear,fanout,reset}"
[ "${GATE_TB_AENV:-1}" = 0 ] && ARMS="${ARMS//,tb-agentenv-fc/}" && ARMS="${ARMS//tb-agentenv-fc/}"
BUDGET_linear="${GATE_TB_BUDGET_LINEAR:-2400}"
BUDGET_fanout="${GATE_TB_BUDGET_FANOUT:-1500}"
BUDGET_reset="${GATE_TB_BUDGET_RESET:-900}"

mkdir -p "$OUT" && : > "$LOG"
say() { echo "[gate26 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
fail() { say "FAIL: $*"; echo "$*" >> "$OUT/FAILURES"; }

IFS=',' read -ra TASKS_A <<< "$TASKS"
IFS=',' read -ra ARMS_A <<< "$ARMS"
IFS=',' read -ra SHAPES_A <<< "$SHAPES"
: > "$OUT/FAILURES"

# ---- preflight -------------------------------------------------------------
if [ "${GATE_TB_SKIP_PREFLIGHT:-0}" != 1 ]; then
  say "preflight: rootfs exports + RAFS fixtures for ${TASKS_A[*]}"
  bash "$REPO/benchmarks/agent-state/tb_rootfs_export.sh" "${TASKS_A[@]}" >>"$LOG" 2>&1 \
    || { say "FATAL: rootfs export failed"; exit 2; }
  for t in "${TASKS_A[@]}"; do
    [ -f "$FIX/tb-$t/boot-dax.rafs" ] && continue
    bash "$REPO/benchmarks/agent-state/fc_fixture_tb.sh" "$t" --dax >>"$LOG" 2>&1 \
      || { say "FATAL: fixture build failed for $t"; exit 2; }
  done
  if [[ " ${ARMS_A[*]} " == *" tb-agentenv-fc "* ]]; then
    curl -s -m 5 -H 'X-API-Key: agentstate-swe-bench-retest-2026' \
      http://localhost:8000/sandboxes >/dev/null \
      || { say "FATAL: AgentENV server not answering (:8000) — restart it (baselines-config.md §5), or GATE_TB_AENV=0"; exit 2; }
  fi
fi

# ---- cells -------------------------------------------------------------------
PASS=0; COUNT=0
run_cell() {  # arm shape task
  local arm=$1 shape=$2 t=$3 budget
  budget_var="BUDGET_$shape"; budget="${!budget_var}"
  local d="$OUT/${t}.${arm}.${shape}"
  COUNT=$((COUNT+1))
  if [ -d "$d" ]; then
    say "SKIP $t $arm $shape (exists)"
  else
    say "CELL $t $arm $shape (budget ${budget}s)"
    timeout "$budget" python3 "$REPO/benchmarks/agent-state/harness.py" \
      --adapter "$arm" --instance "$t" --shape "$shape" \
      --frozen "$FROZEN" --out-dir "$OUT" > "$d.stdout.log" 2>&1
    [ $? -eq 124 ] && { fail "$t $arm $shape budget ${budget}s exceeded"; return; }
  fi
  local s="$d/summary.json"
  [ -f "$s" ] || { fail "$t $arm $shape: no summary.json (harness crash — $d.stdout.log)"; return; }
  python3 - "$s" "$t" "$arm" "$shape" <<'EOF' >>"$LOG" 2>&1
import json, sys
s, t, arm, shape = json.load(open(sys.argv[1])), *sys.argv[2:5]
comp, rcv = s["completeness"], s["rc_validation"]
ok = comp["ok"] and rcv["unexpected"] == 0 and "error" not in s
print(f"  wall={s['wall_s']}s verbs={s['verbs']} comp={comp['executed']}/{comp['expected']} rc_unexp={rcv['unexpected']}")
sys.exit(0 if ok else 1)
EOF
  if [ $? -eq 0 ]; then PASS=$((PASS+1)); else fail "$t $arm $shape (see $d.stdout.log, $d/run/rc-validation.json)"; fi
}

# the tb-null linear reference must land FIRST in the same OUT tree
# (validate_rcs reads <task>.tb-null.linear from the parent dir)
for t in "${TASKS_A[@]}"; do run_cell tb-null linear "$t"; done
for t in "${TASKS_A[@]}"; do
  for shape in "${SHAPES_A[@]}"; do
    for arm in "${ARMS_A[@]}"; do run_cell "$arm" "$shape" "$t"; done
  done
done

# ---- verdict -------------------------------------------------------------------
say "verb table (this tree):"
python3 "$REPO/benchmarks/agent-state/tb_report.py" --out-dir "$OUT" 2>&1 \
  | sed -n '/verb latency/,$p' | tee -a "$LOG"
echo
say "RESULT: $PASS/$COUNT cells green; failures: $(grep -c . "$OUT/FAILURES" 2>/dev/null || echo 0)"
[ "$PASS" -eq "$COUNT" ]
