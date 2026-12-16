#!/usr/bin/env bash
# P147: bounded lazy-page caching plus real 2/4/8-guest collaboration.
# This is an opt-in KVM certification gate, not a hosted-CI or 100-sandbox claim.

set -euo pipefail
ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-$ROOT/out/gate38-real-sandbox-scale}
BUILD_PROFILE=${BUILD_PROFILE:-debug}
case "$BUILD_PROFILE" in debug|release) ;; *) echo "BUILD_PROFILE must be debug or release" >&2; exit 2;; esac
CARGO_PROFILE_ARGS=()
if [[ $BUILD_PROFILE == release ]]; then CARGO_PROFILE_ARGS=(--release); fi
TARGET_ROOT=${CARGO_TARGET_DIR:-$ROOT/target}
REPO_BIN=$TARGET_ROOT/$BUILD_PROFILE/agentvfs-repo
NYDUSD=$TARGET_ROOT/$BUILD_PROFILE/nydusd
FC_DIR=$ROOT/thirdparty/firecracker
if [[ -n ${FC_BIN:-} ]]; then
  FC=$FC_BIN
elif [[ -n ${CARGO_TARGET_DIR:-} ]]; then
  FC=$TARGET_ROOT/$BUILD_PROFILE/firecracker
else
  FC=$FC_DIR/build/cargo_target/$BUILD_PROFILE/firecracker
fi
mkdir -p "$OUT"
LOG=$OUT/gate38.log
: >"$LOG"
say() { echo "[gate38 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }

[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] || {
  say "GATE38_SKIP reason=/dev/kvm-missing-or-not-rw"
  exit 2
}

say "RUN lazy_cache_tests"
cargo test -p agentvfs --locked --lib lazy_ "${CARGO_PROFILE_ARGS[@]}" >"$OUT/lazy-cache.log" 2>&1 || {
  tail -35 "$OUT/lazy-cache.log" | while read -r line; do say "  | $line"; done
  say "GATE38_FAIL lazy_cache_tests"
  exit 1
}
grep -E '^test result:' "$OUT/lazy-cache.log" | while read -r line; do say "  $line"; done

say "RUN build_current"
cargo build -p agentvfs --locked --bin agentvfs-repo "${CARGO_PROFILE_ARGS[@]}" >"$OUT/build-repo.log" 2>&1 || {
  tail -35 "$OUT/build-repo.log" | while read -r line; do say "  | $line"; done
  say "GATE38_FAIL build_agentvfs_repo"
  exit 1
}
cargo build -p nydusd --locked "${CARGO_PROFILE_ARGS[@]}" >"$OUT/build-nydusd.log" 2>&1 || {
  tail -35 "$OUT/build-nydusd.log" | while read -r line; do say "  | $line"; done
  say "GATE38_FAIL build_nydusd"
  exit 1
}
if [[ ! -x $FC ]]; then
  if [[ -n ${FC_BIN:-} ]]; then
    say "GATE38_FAIL build_firecracker (FC_BIN not executable: $FC)"
    exit 1
  fi
  if [[ ! -e $FC_DIR/build/seccomp-shim/libseccomp.so ]]; then
    mkdir -p "$FC_DIR/build/seccomp-shim"
    ln -sf /lib/x86_64-linux-gnu/libseccomp.so.2 "$FC_DIR/build/seccomp-shim/libseccomp.so"
  fi
  (cd "$FC_DIR" && LIBRARY_PATH="$FC_DIR/build/seccomp-shim${LIBRARY_PATH:+:$LIBRARY_PATH}" cargo build "${CARGO_PROFILE_ARGS[@]}") \
    >"$OUT/build-firecracker.log" 2>&1 || {
    tail -35 "$OUT/build-firecracker.log" | while read -r line; do say "  | $line"; done
    say "GATE38_FAIL build_firecracker"
    exit 1
  }
fi

say "RUN real_sandbox_scale counts=${AGENTVFS_SANDBOX_COUNTS:-2,4,8}"
rc=0
AGENTVFS_REPO_BIN=$REPO_BIN \
AGENTVFS_NYDUSD_BIN=$NYDUSD \
AGENTVFS_FC_BIN=$FC \
AGENTVFS_LAZY_PAGE_CACHE_PAGES=${AGENTVFS_LAZY_PAGE_CACHE_PAGES:-2} \
  python3 "$ROOT/scripts/gate38_real_sandbox_scale.py" \
    --out "$OUT" --counts "${AGENTVFS_SANDBOX_COUNTS:-2,4,8}" \
    >"$OUT/sandbox-scale.log" 2>&1 || rc=$?
while read -r line; do say "  $line"; done <"$OUT/sandbox-scale.log"
if [[ $rc -eq 2 ]]; then
  say "GATE38_SKIP real sandbox fixture unavailable"
  exit 2
fi
if [[ $rc -ne 0 ]]; then
  say "GATE38_FAIL real_sandbox_scale rc=$rc"
  exit "$rc"
fi

say "SCOPE: real concurrent Firecracker/KVM guests with independent stores;"
say "SCOPE: guest and authority SIGKILL recovery, conflict continue, host-side"
say "SCOPE: DAG checks, fresh-guest content checks, and sampled aggregate RSS."
say "SCOPE: no external LLM, memsnap/runtime transfer, hard RSS bound, or"
say "SCOPE: 100-sandbox claim. Measurements are local to this host."
say "GATE38_PASS (2 checks)"
