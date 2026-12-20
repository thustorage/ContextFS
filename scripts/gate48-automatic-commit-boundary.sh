#!/usr/bin/env bash
# Gate48: explicit turn/tool-call and idle-quiesce WorkspaceSession boundaries.
set -euo pipefail
ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-$ROOT/out/gate48-automatic-commit-boundary}
REPO_BIN=${AGENTVFS_REPO_BIN:-$ROOT/target/debug/agentvfs-repo}
mkdir -p "$OUT"
LOG=$OUT/gate48.log
: >"$LOG"
say() { echo "[gate48 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
run() {
  local name=$1
  shift
  say "RUN $name"
  "$@" >"$OUT/$name.log" 2>&1 || {
    tail -80 "$OUT/$name.log" | while read -r line; do say "  | $line"; done
    say "GATE48_FAIL $name"
    exit 1
  }
  say "PASS $name"
}

run build cargo build -p agentvfs --locked --bin agentvfs-repo --bin memsnap
run workspace_session cargo test -p agentvfs --locked --test workspace_session
run protocol_hardening cargo test -p agentvfs --locked --test protocol_hardening
run authority_process cargo test -p agentvfs --locked --test authority_process
run boundary_sdk env PYTHONDONTWRITEBYTECODE=1 PYTHONPATH="$ROOT/sdk/python" \
  python3 -m unittest discover -s "$ROOT/sdk/python/tests" -p 'test_boundary.py' -v
run boundary_dogfood env PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  PYTHONPATH="$ROOT/sdk/python" python3 "$ROOT/sdk/python/boundary_dogfood.py"
run quiesce_stress env PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  PYTHONPATH="$ROOT/sdk/python" bash -c 'for iteration in $(seq 1 10); do
    python3 "$1" || exit 1
  done' _ "$ROOT/sdk/python/boundary_dogfood.py"
run python_sdk env PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  PYTHONPATH="$ROOT/sdk/python" python3 -m unittest discover -s "$ROOT/sdk/python/tests" -p 'test_*.py' -v
if [[ ${GATE48_SKIP_RUST_FULL:-0} != 1 ]]; then
  run rust_full cargo test -p agentvfs --locked
  run clippy cargo clippy --workspace --locked -- -D warnings
fi
say "SCOPE: legacy-compatible Turn plus session turn/tool-call and idle quiesce boundaries;"
say "SCOPE: authority Host/API sessions, drift continuation, kill -9 recovery, and 10 dogfood repeats."
say "SCOPE: no silent CAS rebase, no new sandbox checkpoint protocol, no RAM merge."
say "GATE48_PASS"
