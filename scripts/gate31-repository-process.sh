#!/usr/bin/env bash
# gate31: real-process evidence for the Pando M1 repository authority.
#
# Scope of THIS script (deliberately narrow, never faked):
#   1. cargo test -p agentvfs --test authority_process — the resident
#      `agentvfs-repo serve` sidecar plus multiple independent CLI OS
#      processes over the Unix socket (line-JSON): disjoint host edits →
#      clean two-parent merge, cross-process theirs resolution of a
#      same-file conflict, a concurrent merge-commit race with exactly one
#      winner (loser WouldBlock, plan inspectable/abortable), dirty-workspace
#      GC refusal cleared by commit+checkpoint, and a kill -9 crash whose
#      locks a same-store restart must recover (durable plan, attach,
#      history, GC semantics).
#   2. scripts/gate31-fusedev-smoke.sh when it exists — the non-VM fusedev
#      de-risk. Its SKIP (exit 2, missing /dev/fuse etc.) is recorded as a
#      SKIP, never as a pass; a smoke failure fails this gate.
#
# What this script does NOT cover and does NOT pretend to: the real
# sandbox/mixed cell (virtiofs + VM, child daemon forked from the
# integration head integrating back through the authority). Per the M1
# record, gate31's process evidence alone does not complete M1 — the VM
# cell must run in its own gate.
#
# Process hygiene mirrors the tests: nothing here pkills by name; a stray
# sweep greps /proc for the tests' unique temp-dir prefix
# (agentvfs-gate31-) only, so concurrently running authorities from other
# work are never touched. Logs land in $OUT.

set -u -o pipefail
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${OUT:-$REPO/out/gate31-process}"
mkdir -p "$OUT"
LOG="$OUT/gate31-process.log"
: > "$LOG"

say() { echo "[gate31-process $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
pass=0
fail=0

run_process_suite() {
  say "RUN authority_process: cargo test -p agentvfs --test authority_process"
  if (cd "$REPO" && cargo test -p agentvfs --test authority_process) \
      >"$OUT/authority_process.log" 2>&1; then
    pass=$((pass + 1))
    say "PASS authority_process"
    grep -E "^test result:" "$OUT/authority_process.log" | while read -r line; do
      say "  $line"
    done
  else
    fail=$((fail + 1))
    say "GATE31_PROCESS_FAIL authority_process (see $OUT/authority_process.log)"
    tail -20 "$OUT/authority_process.log" | while read -r line; do say "  | $line"; done
  fi
}

run_fusedev_smoke() {
  local smoke="$REPO/scripts/gate31-fusedev-smoke.sh"
  if [ ! -f "$smoke" ]; then
    say "SKIP fusedev smoke (scripts/gate31-fusedev-smoke.sh not present)"
    return 0
  fi
  say "RUN fusedev smoke (scripts/gate31-fusedev-smoke.sh)"
  local smoke_out="$OUT/fusedev-smoke"
  local rc=0
  OUT="$smoke_out" bash "$smoke" >"$OUT/fusedev-smoke.log" 2>&1 || rc=$?
  if [ "$rc" -eq 0 ]; then
    pass=$((pass + 1))
    say "PASS fusedev smoke"
  elif [ "$rc" -eq 2 ]; then
    say "SKIP fusedev smoke (environment lacks /dev/fuse, fixture, or fusermount3; exit 2)"
    grep -E "GATE31_FUSEDEV_SKIP" "$OUT/fusedev-smoke.log" | while read -r line; do
      say "  $line"
    done
  else
    fail=$((fail + 1))
    say "GATE31_PROCESS_FAIL fusedev smoke (rc=$rc, see $OUT/fusedev-smoke.log)"
    tail -20 "$OUT/fusedev-smoke.log" | while read -r line; do say "  | $line"; done
  fi
}

# Any of the tests' authorities still alive is a leak: their temp dirs all
# carry the unique prefix below, so other agents' authorities never match.
check_stray_authorities() {
  local found=0 pid cmd
  for proc in /proc/[0-9]*; do
    pid=${proc#/proc/}
    [ "$pid" = "$$" ] && continue
    cmd=$(tr '\0' ' ' <"$proc/cmdline" 2>/dev/null || true)
    case "$cmd" in
      *agentvfs-gate31-*)
        say "GATE31_PROCESS_FAIL stray authority pid $pid: $cmd"
        found=1
        ;;
    esac
  done
  if [ "$found" -eq 0 ]; then
    pass=$((pass + 1))
    say "PASS no stray test authorities"
  else
    fail=$((fail + 1))
  fi
}

run_process_suite
run_fusedev_smoke
check_stray_authorities

say "SCOPE: OS-process authority evidence (+ fusedev de-risk) only; the"
say "SCOPE: real sandbox/mixed cell (virtiofs + VM) is NOT exercised here and"
say "SCOPE: M1 is not complete on this script's PASS alone."

if (( fail > 0 )); then
  say "GATE31_PROCESS_FAIL ($fail checks)"
  exit 1
fi
say "GATE31_PROCESS_PASS ($pass checks)"
