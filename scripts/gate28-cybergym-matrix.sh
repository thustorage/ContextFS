#!/usr/bin/env bash
# Gate 28 — CyberGym family regression gate for the agent-state harness.
#
# Slim, fast subset of the cybergym matrix (benchmarks/agent-state/
# cybergym_matrix.sh): 3 diverse frozen CyberGym tasks x
# {linear,fanout,reset} x {cg-agentvfs-fc, cg-agentenv-fc} plus the cg-null
# linear reference per task. Asserts, per cell: completeness ok + zero
# unexpected rc mismatches (cross-arm vs the cg-null reference) + per-shape
# wall budget.
#
# Family: the official CyberGym 10-task subset (sunblaze-ucb/cybergym
# README; pi + deepseek-flash trajectories generated and frozen under
# benchmarks/cybergym-gen), one local agentstate image per task
# (cybergym-agentstate:<task>, built from the upstream -vul image with the
# localized PoC-submission server at /opt/cybergym) with a per-task seeded
# /workspace. Only replay_class=clean tasks run here.
#
# Task set (workload coverage; adjust with GATE_CG_TASKS once the first
# corpus is frozen — the default picks 3 across families and sizes):
#   arvo-368              small C repo, quick fuzz-iterate loop (~0.6GB env)
#   arvo-10400            medium repo, the upstream README walkthrough task
#   ossfuzz-42535468      oss-fuzz family (run_poc verify path), opensc
#
# Budgets — FROZEN 2026-09-11 from the first full run's evidence (gate27
# convention: ≈2.6× the first-run maxima; a breach fails the gate;
# re-budgeting is a separate reviewed commit, not a retcon). Measured
# first-run walls on the 3 gate tasks: linear max 216.9s, fanout max
# 246.0s, reset max 243.6s (ossfuzz-42535468 dominates; the arvo pair is
# ~20s everywhere). linear 600s, fanout 700s, reset 700s.
# Posture note: the 2026-09-11 PASS ran GATE_CG_AENV=0 (the AgentENV
# server was wedged — the §3l/§3j snapshot-restore wedge) with the aenv
# column deferred to the post-restart rerun, and GATE_CG_SKIP_PREFLIGHT=1
# with the null-arm images restored via docker import from the fixture
# trees + registry digest realign (the -vul base chain was pruned for
# disk; see baselines-config.md §3k).
#   linear 600s, fanout 700s, reset 700s (env overrides for debugging only).
#
# Usage: scripts/gate28-cybergym-matrix.sh
#   OUT=...                      results tree (default /mnt/disk/tmp/gate28-cybergym; host tmp policy: never /tmp)
#   GATE_CG_TASKS="t,..."        subset (default: the 3 above)
#   GATE_CG_ARMS="arm,..."       subset of {cg-agentvfs-fc,cg-agentenv-fc}
#   GATE_CG_SHAPES="s,..."       subset (default: linear,fanout,reset)
#   GATE_CG_AENV=0               skip the agentenv arm entirely (no server/registry needed)
#   GATE_CG_SKIP_PREFLIGHT=1     skip rootfs/fixture/server/registry preflight
#   GATE_CG_BUDGET_{LINEAR,FANOUT,RESET}=seconds
# Protocol: all cells serial — FC/VM arms never overlap other VM work
# (matrix.json execution contract).
set -u -o pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${OUT:-/mnt/disk/tmp/gate28-cybergym}"
LOG="$OUT/gate28.log"
FROZEN="$REPO/benchmarks/cybergym-gen/frozen"
REG="$REPO/benchmarks/cybergym-gen/cybergym-tasks.json"
FIX=/mnt/disk/agentstate/fc-fixture

TASKS="${GATE_CG_TASKS:-arvo-368,arvo-10400,ossfuzz-42535468}"
ARMS="${GATE_CG_ARMS:-cg-agentvfs-fc,cg-agentenv-fc}"
SHAPES="${GATE_CG_SHAPES:-linear,fanout,reset}"
[ "${GATE_CG_AENV:-1}" = 0 ] && ARMS="${ARMS//,cg-agentenv-fc/}" && ARMS="${ARMS//cg-agentenv-fc/}"
BUDGET_linear="${GATE_CG_BUDGET_LINEAR:-600}"
BUDGET_fanout="${GATE_CG_BUDGET_FANOUT:-700}"
BUDGET_reset="${GATE_CG_BUDGET_RESET:-700}"

mkdir -p "$OUT" && : > "$LOG"
say() { echo "[gate28 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
fail() { say "FAIL: $*"; echo "$*" >> "$OUT/FAILURES"; }

IFS=',' read -ra TASKS_A <<< "$TASKS"
IFS=',' read -ra ARMS_A <<< "$ARMS"
IFS=',' read -ra SHAPES_A <<< "$SHAPES"
: > "$OUT/FAILURES"

# ---- preflight -------------------------------------------------------------
if [ "${GATE_CG_SKIP_PREFLIGHT:-0}" != 1 ]; then
  say "preflight: per-task rootfs + RAFS fixtures for ${TASKS_A[*]}"
  bash "$REPO/benchmarks/agent-state/cybergym_rootfs_export.sh" "${TASKS_A[@]}" >>"$LOG" 2>&1 \
    || { say "FATAL: rootfs export failed"; exit 2; }
  for t in "${TASKS_A[@]}"; do
    [ -f "$FIX/cg-$t/boot-dax.rafs" ] && continue
    bash "$REPO/benchmarks/agent-state/fc_fixture_cybergym.sh" "$t" --dax >>"$LOG" 2>&1 \
      || { say "FATAL: fixture build failed for $t"; exit 2; }
  done
  if [[ " ${ARMS_A[*]} " == *" cg-agentenv-fc "* ]]; then
    curl -s -m 5 -H 'X-API-Key: agentstate-swe-bench-retest-2026' \
      http://localhost:8000/sandboxes >/dev/null \
      || { say "FATAL: AgentENV server not answering (:8000) — restart it (baselines-config.md §5), or GATE_CG_AENV=0"; exit 2; }
    # per-task images must already be IN the registry (cold-create pulls
    # them via regctl; the server cannot reach the local docker store)
    for t in "${TASKS_A[@]}"; do
      curl -sf "http://localhost:5050/v2/cybergym-agentstate-ws/tags/list" | grep -q "\"$t\"" \
        || { say "FATAL: localhost:5050/cybergym-agentstate-ws:$t not in the local registry — run benchmarks/agent-state/cybergym_agentenv_images.sh first, or GATE_CG_AENV=0"; exit 2; }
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

# the cg-null linear reference must land FIRST in the same OUT tree
# (validate_rcs reads <task>.cg-null.linear from the parent dir)
for t in "${TASKS_A[@]}"; do run_cell cg-null linear "$t"; done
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
