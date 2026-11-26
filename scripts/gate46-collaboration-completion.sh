#!/usr/bin/env bash
# Gate46: unified workspaces, extended merge semantics, and faithful runtime transfer.
set -euo pipefail
ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-$ROOT/out/gate46-collaboration-completion}
mkdir -p "$OUT"
LOG=$OUT/gate46.log
: >"$LOG"
say() { echo "[gate46 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
run() {
  local name=$1
  shift
  say "RUN $name"
  "$@" >"$OUT/$name.log" 2>&1 || {
    tail -80 "$OUT/$name.log" | while read -r line; do say "  | $line"; done
    say "GATE46_FAIL $name"
    exit 1
  }
  say "PASS $name"
}

run build cargo build -p agentvfs --locked --bin agentvfs-repo --bin memsnap
run workspace_session cargo test -p agentvfs --locked --test workspace_session
run merge_rename cargo test -p agentvfs --locked --test merge_rename
run merge_json_policy cargo test -p agentvfs --locked --test merge_json_policy
run merge_plugins cargo test -p agentvfs --locked --test merge_plugins
run merge_binary cargo test -p agentvfs --locked --test merge_binary
run merge_repository cargo test -p agentvfs --locked --test merge_repository
run runtime_transfer cargo test -p agentvfs --locked --test runtime_transfer
if [ -f "$ROOT/src/agentvfs/tests/runtime_merge.rs" ]; then
  run runtime_merge cargo test -p agentvfs --locked --test runtime_merge
fi
run authority_process cargo test -p agentvfs --locked --test authority_process
run python_sdk env PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$ROOT/target/debug/agentvfs-repo" \
  PYTHONPATH="$ROOT/sdk/python" python3 -m unittest discover -s "$ROOT/sdk/python/tests" -p 'test_*.py' -v
run rust_full cargo test -p agentvfs --locked
run clippy cargo clippy --workspace --locked -- -D warnings
say "SCOPE: API/host/sandbox sessions, rename/AST/JSON/binary merge, layered runtime bundles,"
say "SCOPE: merge-time runtime selection and recapture; no RAM three-way merge."
say "GATE46_PASS"
