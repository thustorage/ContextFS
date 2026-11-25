#!/usr/bin/env bash
# Gate39: frozen real-LLM workload replay and derived collaboration validation.
set -euo pipefail
ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-$ROOT/out/gate39-real-workload}
INSTANCE=${AGENTVFS_GATE39_INSTANCE:-django__django-14404}
REPO_BIN=$ROOT/target/debug/agentvfs-repo
mkdir -p "$OUT"
LOG=$OUT/gate39.log
: >"$LOG"
say() { echo "[gate39 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }

say "RUN build_agentvfs_repo"
cargo build -p agentvfs --locked --bin agentvfs-repo >"$OUT/build.log" 2>&1 || {
  tail -35 "$OUT/build.log" | while read -r line; do say "  | $line"; done
  say "GATE39_FAIL build_agentvfs_repo"
  exit 1
}
say "PASS build_agentvfs_repo"

say "RUN converter_regression"
PYTHONDONTWRITEBYTECODE=1 python3 "$ROOT/benchmarks/trajectory-gen/test_converter.py" >"$OUT/converter.log" 2>&1
PYTHONDONTWRITEBYTECODE=1 python3 "$ROOT/benchmarks/trajectory-gen/test_trace_merge.py" >>"$OUT/converter.log" 2>&1
say "PASS converter_regression"

say "RUN collaboration_adapter_and_authority"
PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  python3 "$ROOT/benchmarks/trajectory-gen/test_collaboration_replay.py" \
  >"$OUT/adapter.log" 2>&1 || {
  tail -50 "$OUT/adapter.log" | while read -r line; do say "  | $line"; done
  say "GATE39_FAIL collaboration_adapter_and_authority"
  exit 1
}
say "PASS collaboration_adapter_and_authority"

say "RUN real_llm_workload instance=$INSTANCE"
PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  python3 "$ROOT/benchmarks/trajectory-gen/collaboration_replay.py" \
    --instance "$INSTANCE" --out-dir "$OUT" --census \
    >"$OUT/real-workload.log" 2>&1 || {
  tail -60 "$OUT/real-workload.log" | while read -r line; do say "  | $line"; done
  say "GATE39_FAIL real_llm_workload"
  exit 1
}
say "PASS real_llm_workload"
say "SCOPE: offline frozen real-LLM edits with explicit derived branch topology;"
say "SCOPE: no live model, TLS, branch ACL, or natural multi-agent-trace claim."
say "GATE39_PASS (4 checks)"
