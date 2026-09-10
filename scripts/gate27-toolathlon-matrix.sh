#!/usr/bin/env bash
# Gate 27 — Toolathlon family regression gate for the agent-state harness.
#
# Slim, fast subset of the toolathlon matrix (benchmarks/agent-state/
# toolathlon_matrix.sh): 4 diverse frozen Toolathlon tasks x
# {linear,fanout,reset} x {ta-agentvfs-fc, ta-agentenv-fc} plus the ta-null
# linear reference per task. Asserts, per cell: completeness ok + zero
# unexpected rc mismatches (cross-arm vs the ta-null reference) + per-shape
# wall budget.
#
# Family: the 15 offline-replayable Toolathlon tasks (hkust-nlp/Toolathlon
# finalpool; pi + deepseek-v4-flash trajectories generated and frozen under
# benchmarks/toolathlon-gen), all sharing one local image
# (toolathlon-task-image-agentstate:20260909) with a per-task seeded
# /workspace. 14 tasks are replay_class=clean; the gate uses clean tasks
# only (cooking-guidance is 'low' — one env-sensitive probe step, needs
# ACCEPTED_RC_DIVERGENCE registration before matrix use).
#
# Task set (workload coverage):
#   excel-market-research         xlsx compute (17 steps)
#   paper-checker                 text edits across a LaTeX tree (37 steps)
#   privacy-desensitization       many small writes, regex transforms (34 steps)
#   university-course-selection   largest trajectory (135 steps), PDF -> xlsx
#
# Budgets (frozen 2026-09-10, evidence: the first-run gate tree
# /mnt/disk/tmp/gate27-toolathlon — 28 cells, max observed walls
# linear 45 s / fanout 622 s / reset 33 s; budgets ≈2.6x. Fanout's floor
# is structural: short trajectories park fork children at the parent's c2
# checkpoint verb and the adapter discards them at its 600 s deadline, so
# every short-task fanout cell lands ~610-660 s — the budget must clear
# that floor. A breach fails the gate; re-budgeting is a separate
# reviewed commit, not a retcon):
#   linear 120s, fanout 1300s, reset 90s (env overrides for debugging only).
#
# Usage: scripts/gate27-toolathlon-matrix.sh
#   OUT=...                      results tree (default /mnt/disk/tmp/gate27-toolathlon; host tmp policy: never /tmp)
#   GATE_TA_TASKS="t,..."        subset (default: the 4 above)
#   GATE_TA_ARMS="arm,..."       subset of {ta-agentvfs-fc,ta-agentenv-fc}
#   GATE_TA_SHAPES="s,..."       subset (default: linear,fanout,reset)
#   GATE_TA_AENV=0               skip the agentenv arm entirely (no server/registry needed)
#   GATE_TA_SKIP_PREFLIGHT=1     skip rootfs/fixture/server/registry preflight
#   GATE_TA_BUDGET_{LINEAR,FANOUT,RESET}=seconds
# Protocol: all cells serial — FC/VM arms never overlap other VM work
# (matrix.json execution contract).
set -u -o pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${OUT:-/mnt/disk/tmp/gate27-toolathlon}"
LOG="$OUT/gate27.log"
FROZEN="$REPO/benchmarks/toolathlon-gen/frozen"
REG="$REPO/benchmarks/toolathlon-gen/toolathlon-tasks.json"
FIX=/mnt/disk/agentstate/fc-fixture

TASKS="${GATE_TA_TASKS:-excel-market-research,paper-checker,privacy-desensitization,university-course-selection}"
ARMS="${GATE_TA_ARMS:-ta-agentvfs-fc,ta-agentenv-fc}"
SHAPES="${GATE_TA_SHAPES:-linear,fanout,reset}"
[ "${GATE_TA_AENV:-1}" = 0 ] && ARMS="${ARMS//,ta-agentenv-fc/}" && ARMS="${ARMS//ta-agentenv-fc/}"
BUDGET_linear="${GATE_TA_BUDGET_LINEAR:-120}"
BUDGET_fanout="${GATE_TA_BUDGET_FANOUT:-1300}"
BUDGET_reset="${GATE_TA_BUDGET_RESET:-90}"
# per-task registry images reuse the base image's tag (toolathlon_agentenv_images.sh)
TA_TAG=$(python3 -c "import json; print(json.load(open('$REG'))['image'].split(':')[-1])")

mkdir -p "$OUT" && : > "$LOG"
say() { echo "[gate27 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
fail() { say "FAIL: $*"; echo "$*" >> "$OUT/FAILURES"; }

IFS=',' read -ra TASKS_A <<< "$TASKS"
IFS=',' read -ra ARMS_A <<< "$ARMS"
IFS=',' read -ra SHAPES_A <<< "$SHAPES"
: > "$OUT/FAILURES"

# ---- preflight -------------------------------------------------------------
if [ "${GATE_TA_SKIP_PREFLIGHT:-0}" != 1 ]; then
  say "preflight: shared rootfs + RAFS fixtures for ${TASKS_A[*]}"
  bash "$REPO/benchmarks/agent-state/toolathlon_rootfs_export.sh" >>"$LOG" 2>&1 \
    || { say "FATAL: rootfs export failed"; exit 2; }
  for t in "${TASKS_A[@]}"; do
    [ -f "$FIX/ta-$t/boot-dax.rafs" ] && continue
    bash "$REPO/benchmarks/agent-state/fc_fixture_toolathlon.sh" "$t" --dax >>"$LOG" 2>&1 \
      || { say "FATAL: fixture build failed for $t"; exit 2; }
  done
  if [[ " ${ARMS_A[*]} " == *" ta-agentenv-fc "* ]]; then
    curl -s -m 5 -H 'X-API-Key: agentstate-swe-bench-retest-2026' \
      http://localhost:8000/sandboxes >/dev/null \
      || { say "FATAL: AgentENV server not answering (:8000) — restart it (baselines-config.md §5), or GATE_TA_AENV=0"; exit 2; }
    # per-task images must already be IN the registry (cold-create pulls
    # them via regctl; the server cannot reach the local docker store)
    for t in "${TASKS_A[@]}"; do
      curl -sf "http://localhost:5050/v2/toolathlon-ta-$t/tags/list" | grep -q "\"$TA_TAG\"" \
        || { say "FATAL: localhost:5050/toolathlon-ta-$t:$TA_TAG not in the local registry — run benchmarks/agent-state/toolathlon_agentenv_images.sh first, or GATE_TA_AENV=0"; exit 2; }
    done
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

# the ta-null linear reference must land FIRST in the same OUT tree
# (validate_rcs reads <task>.ta-null.linear from the parent dir)
for t in "${TASKS_A[@]}"; do run_cell ta-null linear "$t"; done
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
