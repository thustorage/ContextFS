#!/usr/bin/env bash
# Gate47: protocol compatibility, crash recovery, and concurrency hardening.
set -euo pipefail
ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-$ROOT/out/gate47-protocol-hardening}
REPO_BIN=${AGENTVFS_REPO_BIN:-$ROOT/target/debug/agentvfs-repo}
mkdir -p "$OUT"
LOG=$OUT/gate47.log
: >"$LOG"
say() { echo "[gate47 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
run() {
  local name=$1
  shift
  say "RUN $name"
  "$@" >"$OUT/$name.log" 2>&1 || {
    tail -80 "$OUT/$name.log" | while read -r line; do say "  | $line"; done
    say "GATE47_FAIL $name"
    exit 1
  }
  say "PASS $name"
}

run build cargo build -p agentvfs --locked --bin agentvfs-repo --bin memsnap
run protocol_hardening cargo test -p agentvfs --locked --test protocol_hardening
run commit_protocol cargo test -p agentvfs --locked --lib commit::tests::
run plugin_protocol cargo test -p agentvfs --locked --lib merge_plugins::tests::
run workspace_recovery cargo test -p agentvfs --locked --test workspace_session
run runtime_transfer cargo test -p agentvfs --locked --test runtime_transfer
run runtime_merge cargo test -p agentvfs --locked --test runtime_merge
run authority_process cargo test -p agentvfs --locked --test authority_process
run concurrent_recovery bash -c 'for iteration in $(seq 1 25); do
  cargo test -p agentvfs --locked --test control commit_rollback_concurrent_consistent -- --exact || exit 1
done'
run python_sdk env PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  PYTHONPATH="$ROOT/sdk/python" python3 -m unittest discover -s "$ROOT/sdk/python/tests" -p 'test_*.py' -v
run rust_full cargo test -p agentvfs --locked
run clippy cargo clippy --workspace --locked -- -D warnings
say "SCOPE: AVC/AVPA/AVPB/Workspace/Merge/plugin protocol versions and fail-closed upgrades;"
say "SCOPE: prepare/CAS/adopt kill -9 recovery, runtime range/recapture, and 25 concurrent repeats."
say "SCOPE: no TLS, per-branch ACL, RAM merge, or multi-writer pack-store claim."
say "GATE47_PASS"
