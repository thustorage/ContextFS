#!/usr/bin/env bash
# Gate 29 — AutomationBench family regression gate for the agent-state
# harness.
#
# Slim, fast subset of the automationbench matrix (benchmarks/agent-state/
# automationbench_matrix.sh): 4 diverse frozen AutomationBench tasks x
# {linear,fanout,reset} x {ab-agentvfs-fc, ab-agentenv-fc} plus the ab-null
# linear reference per task. Asserts, per cell: completeness ok + zero
# unexpected rc mismatches (cross-arm vs the ab-null reference) + per-shape
# wall budget.
#
# Family: the first HEAP-STATE benchmark family — the whole simulated SaaS
# environment is one in-process pydantic WorldState (zapier/AutomationBench,
# clone at benchmarks/AutomationBench; 30 stratified tasks under
# benchmarks/automationbench-gen), replayed as {"kind":"toolcall"} steps
# against the ab_playback helper's heap. agentvfs-fc KEEPS its default
# fs+memory checkpoint here: memsnap capturing the live ~250MB python heap
# IS the workload. The trailing __ab_eval__ step's rc is the task's strict
# rubric pass/fail — deterministic world, so every arm must agree.
#
# Task set (workload coverage across domains/services):
#   finance.intercompany_balance_recon   sheets-only recon (smallest world)
#   hr.twilio_interview_reminders        reminders via sms + drive lookup
#   marketing.engagement_optimization    slack routing, densest assertions
#   sales.sheets_reconciliation          sheets+salesforce, largest world
#
# Budgets (PROVISIONAL — mirroring gate27's frozen toolathlon budgets until
# the first measured run lands evidence; re-budgeting is a separate
# reviewed commit, not a retcon. Fanout's floor is structural: short
# trajectories park fork children at the parent's c2 checkpoint verb and
# the adapter discards them at its 600 s deadline, so short-task fanout
# cells land ~610-660 s — the budget must clear that floor):
#   linear 120s, fanout 1300s, reset 90s (env overrides for debugging only).
#
# Usage: scripts/gate29-automationbench-matrix.sh
#   OUT=...                      results tree (default /mnt/disk/tmp/gate29-automationbench; host tmp policy: never /tmp)
#   GATE_AB_TASKS="t,..."        subset (default: the 4 above)
#   GATE_AB_ARMS="arm,..."       subset of {ab-agentvfs-fc,ab-agentenv-fc}
#   GATE_AB_SHAPES="s,..."       subset (default: linear,fanout,reset)
#   GATE_AB_AENV=0               skip the agentenv arm entirely (no server/registry needed)
#   GATE_AB_SKIP_PREFLIGHT=1     skip rootfs/fixture/server/registry preflight
#   GATE_AB_BUDGET_{LINEAR,FANOUT,RESET}=seconds
# Protocol: all cells serial — FC/VM arms never overlap other VM work
# (matrix.json execution contract).
set -u -o pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${OUT:-/mnt/disk/tmp/gate29-automationbench}"
LOG="$OUT/gate29.log"
FROZEN="$REPO/benchmarks/automationbench-gen/frozen"
REG="$REPO/benchmarks/automationbench-gen/automationbench-tasks.json"
FIX=/mnt/disk/agentstate/fc-fixture

TASKS="${GATE_AB_TASKS:-finance.intercompany_balance_recon,hr.twilio_interview_reminders,marketing.engagement_optimization,sales.sheets_reconciliation}"
ARMS="${GATE_AB_ARMS:-ab-agentvfs-fc,ab-agentenv-fc}"
SHAPES="${GATE_AB_SHAPES:-linear,fanout,reset}"
[ "${GATE_AB_AENV:-1}" = 0 ] && ARMS="${ARMS//,ab-agentenv-fc/}" && ARMS="${ARMS//ab-agentenv-fc/}"
BUDGET_linear="${GATE_AB_BUDGET_LINEAR:-120}"
BUDGET_fanout="${GATE_AB_BUDGET_FANOUT:-1300}"
BUDGET_reset="${GATE_AB_BUDGET_RESET:-90}"
# the shared registry image reuses the fixture image's tag
AB_TAG=$(python3 -c "import json; print(json.load(open('$REG'))['image'].split(':')[-1])")

mkdir -p "$OUT" && : > "$LOG"
say() { echo "[gate29 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
fail() { say "FAIL: $*"; echo "$*" >> "$OUT/FAILURES"; }

IFS=',' read -ra TASKS_A <<< "$TASKS"
IFS=',' read -ra ARMS_A <<< "$ARMS"
IFS=',' read -ra SHAPES_A <<< "$SHAPES"
: > "$OUT/FAILURES"

# ---- preflight -------------------------------------------------------------
if [ "${GATE_AB_SKIP_PREFLIGHT:-0}" != 1 ]; then
  say "preflight: shared rootfs + RAFS fixtures for ${TASKS_A[*]}"
  bash "$REPO/benchmarks/agent-state/automationbench_rootfs_export.sh" >>"$LOG" 2>&1 \
    || { say "FATAL: rootfs export failed"; exit 2; }
  for t in "${TASKS_A[@]}"; do
    [ -f "$FIX/ab-$t/boot-dax.rafs" ] && continue
    bash "$REPO/benchmarks/agent-state/fc_fixture_automationbench.sh" "$t" --dax >>"$LOG" 2>&1 \
      || { say "FATAL: fixture build failed for $t"; exit 2; }
  done
  if [[ " ${ARMS_A[*]} " == *" ab-agentenv-fc "* ]]; then
    curl -s -m 5 -H 'X-API-Key: agentstate-swe-bench-retest-2026' \
      http://localhost:8000/sandboxes >/dev/null \
      || { say "FATAL: AgentENV server not answering (:8000) — restart it (baselines-config.md §5), or GATE_AB_AENV=0"; exit 2; }
    # the shared image must already be IN the registry (cold-create pulls
    # it via regctl; the server cannot reach the local docker store)
    curl -sf "http://localhost:5050/v2/automationbench-ab/tags/list" | grep -q "\"$AB_TAG\"" \
      || { say "FATAL: localhost:5050/automationbench-ab:$AB_TAG not in the local registry — run benchmarks/agent-state/automationbench_agentenv_images.sh first, or GATE_AB_AENV=0"; exit 2; }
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

# the ab-null linear reference must land FIRST in the same OUT tree
# (validate_rcs reads <task>.ab-null.linear from the parent dir)
for t in "${TASKS_A[@]}"; do run_cell ab-null linear "$t"; done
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
