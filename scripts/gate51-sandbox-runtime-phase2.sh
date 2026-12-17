#!/usr/bin/env bash
# Gate 51 — Phase 2 sandbox-runtime acceptance runner (staged, reproducible).
#
# Phase 2 acceptance after M28: single-sandbox Firecracker live_deferred
# Runtime root -> Diff -> dual-UFFD restore -> rollback -> stop/recover.
# Runs preflight (KVM/userfaultfd/P0/fixtures/tools), immutable build,
# focused Rust suites (contract/process/capture/service/fc incl. real KVM),
# full package Rust + clean clippy, a real Runtime UDS driver over
# agentvfs-sandbox (root/Diff/in-place rollback/dual-UFFD restore/rollback
# mode=restore/exact guest RAM/FS/CAS/process cleanup/metrics), a real
# fault-matrix stage (runtime swap-guard production-observation pre/post
# rejection on an actually swapped guest_mem mapping, kill-during-capture
# post-proof discard, missing-UFFD restore failure cleanup, restore-abort
# retry) plus the injected fault-matrix Rust suites, Runtime-backed gate14
# (linear,reset via the opt-in Runtime adapter; no file baseline), applicable
# legacy regression-only gates (clearly labelled, never Runtime-path
# evidence), instrumentation off/on ABBA with compression labels, selftest
# and summary.
#
# All artifacts/build/TMPDIR live under /mnt/disk/pando-sandbox-runtime-phase2/accept2
# (override PHASE2_BASE) and the short SUN_LEN-safe /mnt/disk/p2t/<hash>
# (override PHASE2_SHORT_ROOT). No Phase 3 work or claim is made.
#
# Exit status: 0 when every requested stage ends PASS/PARTIAL/SKIPPED/BLOCKED;
# nonzero when any stage ends FAIL or an unknown stage is requested. main
# continues the remaining requested stages and generates the summary.
#
# Usage:
#   scripts/gate51-sandbox-runtime-phase2.sh [all|STAGE ...]
#   STAGES: preflight build focused rust clippy driver fault gate14 legacy
#           fs_only abba selftest summary
set -uo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
B=${PHASE2_BASE:-/mnt/disk/pando-sandbox-runtime-phase2/accept2}
SHORT_ROOT=${PHASE2_SHORT_ROOT:-/mnt/disk/p2t}
B_ID=$(printf '%s' "$B" | sha256sum | awk '{print substr($1,1,8)}')
TMP=${PHASE2_TMP:-$SHORT_ROOT/$B_ID}
SOCKETS=${AGENTVFS_GATE_SOCKET_ROOT:-$TMP/sock}
TARGET=${CARGO_TARGET_DIR:-$B/target}
PROFILE=${PHASE2_PROFILE:-debug}
case "$PROFILE" in debug|release) ;; *) echo "PHASE2_PROFILE must be debug or release" >&2; exit 2;; esac
CARGO_PROFILE_ARGS=()
if [[ $PROFILE == release ]]; then CARGO_PROFILE_ARGS=(--release); fi
LOGS=$B/logs
OUT=$B/out
EVIDENCE=$B/evidence
STATUS=$B/status
TOOLS=$B/tools
TOOLS_BIN=$TOOLS/bin
FIXTURE=$B/fixture
FC_TEST_ROOT=$B/fc-tests
FC_LIVE_ROOT=$B/fc-live
# Real-FC test roots must stay SUN_LEN-safe (new test names exceed 107 bytes
# under the long accept2 path); keep them under the short TMPDIR and expose
# them under $B by symlink for evidence access.
TMP_FC_TEST=$TMP/fc-tests
TMP_FC_LIVE=$TMP/fc-live
TMP_SERVICE_TEST=$TMP/service-tests
TMP_CAPTURE_TEST=$TMP/capture-tests
TMP_PROCESS_TEST=$TMP/process-tests
RUNTIME_FIXTURE=${PHASE2_RUNTIME_FIXTURE:-$FIXTURE/runtime}
FC_FIXTURE_SRC=${PHASE2_FC_FIXTURE_SRC:-/mnt/disk/agentstate/fc-fixture}
FROZEN=${PHASE2_FROZEN:-/mnt/disk/pando-sandbox-opt/p162-frozen}
GATE14_INSTANCE=${PHASE2_GATE14_INSTANCE:-p162__mem}
P0=${PHASE2_P0:-}
P0_SRC=${PHASE2_P0_SRC:-/mnt/disk/pando-sandbox-runtime-phase0/final0/p0}
FC_BIN=${FC_BIN:-}
FC_FALLBACK_REPO=${PHASE2_FALLBACK_REPO:-/home/zzh/agentvfs-public}
SAMPLER_DRIVER=$TOOLS/runtime_phase2_driver.py
FAULT_DRIVER=$TOOLS/runtime_fault_driver.py
SWAP_PROBE_SRC=$TOOLS/swap_proof_probe.rs
SWAP_PROBE_BIN=$TOOLS/bin/swap-proof-probe

mkdir -p "$LOGS" "$OUT" "$EVIDENCE" "$STATUS" "$TARGET" "$TMP" "$SOCKETS" "$TOOLS" "$TOOLS_BIN" "$FIXTURE" "$FC_TEST_ROOT" "$FC_LIVE_ROOT"
if [[ ${#TMP} -gt 31 ]]; then
  printf '[gate51] WARNING: TMPDIR %s is %d bytes (>31); tests that build UNIX sockets under it may hit SUN_LEN\n' \
    "$TMP" "${#TMP}" | tee -a "$LOGS/runner.log" >&2
fi

log() {
  printf '[gate51 %s] %s\n' "$(date -u +%H:%M:%S)" "$*" | tee -a "$LOGS/runner.log"
}

write_status() { # <stage> <STATUS> <rc> <note...>
  local stage=$1 state=$2 rc=$3; shift 3
  local note=${*:-}
  if [[ $state == FAIL && ( -z $rc || $rc == 0 ) ]]; then
    rc=1
  fi
  printf '%s\t%s\t%s\n' "$state" "$rc" "$note" > "$STATUS/$stage.status"
  log "STAGE $stage: $state (rc=$rc)${note:+ — $note}"
  case "$state" in
    FAIL)
      if [[ $rc =~ ^[1-9][0-9]*$ && $rc -le 125 ]]; then
        return "$rc"
      fi
      return 1 ;;
    *) return 0 ;;
  esac
}

kvm_ok() { [[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]]; }
uffd_ok() { [[ -r /dev/userfaultfd && -w /dev/userfaultfd ]]; }

p0_complete() { # <dir>
  local d=${1:-}
  [[ -n $d ]] || return 1
  [[ -f $d/vmlinuz && -f $d/boot.rafs && -f $d/boot-workbench.rafs && \
     -f $d/irfs2/bin/busybox && -f $d/irfs2/lib/modules/virtiofs.ko && \
     -f $d/rootfs/p0probe && -d $d/blobs && -n $(ls -A "$d/blobs" 2>/dev/null) ]] || return 1
}

resolve_p0() {
  if [[ -n ${PHASE2_P0:-} ]]; then
    P0=$PHASE2_P0
    p0_complete "$P0" && return 0
    return 1
  fi
  if p0_complete "$P0"; then return 0; fi
  if p0_complete "$B/fixture/p0"; then
    P0=$B/fixture/p0
    return 0
  fi
  if p0_complete "$P0_SRC"; then
    P0=$P0_SRC
    return 0
  fi
  return 1
}

resolve_fc() {
  if [[ -n $FC_BIN ]]; then [[ -x $FC_BIN ]] && return 0; return 1; fi
  local c
  for c in \
    "$FC_FALLBACK_REPO/thirdparty/firecracker/build/cargo_target/release/firecracker" \
    "$ROOT/thirdparty/firecracker/build/cargo_target/release/firecracker" \
    "$FC_FALLBACK_REPO/thirdparty/firecracker/build/cargo_target/debug/firecracker" \
    "$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker" \
    "$TARGET/debug/firecracker" "$TARGET/release/firecracker"; do
    if [[ -x $c ]]; then FC_BIN=$c; return 0; fi
  done
  return 1
}

built_bin_path() { echo "$TARGET/$PROFILE/$1"; }
sandbox_bin_path() { echo "$TOOLS_BIN/agentvfs-sandbox"; }
nydusd_bin_path() { echo "$TOOLS_BIN/nydusd"; }
repo_bin_path() { echo "$TOOLS_BIN/agentvfs-repo"; }
store_dump_bin_path() { echo "$TOOLS_BIN/store_dump"; }
memsnap_bin_path() { echo "$TOOLS_BIN/memsnap"; }
memsnap_driver_bin_path() { echo "$TOOLS_BIN/memsnap-driver"; }
firecracker_bin_path() { echo "$TOOLS_BIN/firecracker"; }
no_uffd_wrapper_path() { echo "$TOOLS_BIN/nydusd-no-uffd"; }
no_uffd_lib_path() { echo "$TOOLS_BIN/libno_uffd.so"; }

publish_immutable_binaries() {
  mkdir -p "$TOOLS_BIN" || return 1
  local name src dst
  for name in agentvfs-sandbox nydusd agentvfs-repo store_dump memsnap; do
    src=$(built_bin_path "$name")
    dst="$TOOLS_BIN/$name"
    if [[ ! -x $src ]]; then
      log "immutable binaries: missing built $src"
      return 1
    fi
    rm -f "$dst"
    install -m 0555 "$src" "$dst" || return 1
    if [[ $(stat -c %i "$src") == $(stat -c %i "$dst") || $(stat -c %h "$dst") != 1 ]]; then
      log "immutable binaries: $dst is not an independent copy of $src"
      return 1
    fi
  done
  src=${FC_BIN:-}
  dst=$(firecracker_bin_path)
  if [[ -z $src || ! -x $src ]]; then
    log "immutable binaries: missing firecracker source ${src:-<empty>}"
    return 1
  fi
  if [[ $src != "$dst" ]]; then
    rm -f "$dst"
    install -m 0555 "$src" "$dst" || return 1
    if [[ $(stat -c %i "$src") == $(stat -c %i "$dst") || $(stat -c %h "$dst") != 1 ]]; then
      log "immutable binaries: $dst is not an independent copy of $src"
      return 1
    fi
  fi
  return 0
}

write_binary_copies_manifest() {
  local out=$1 name src dst
  : > "$out" || return 1
  printf 'name\tsource_path\tsource_inode\tcopy_path\tcopy_inode\tlinks\tsha256\n' >> "$out"
  for name in agentvfs-sandbox nydusd agentvfs-repo store_dump memsnap; do
    src=$(built_bin_path "$name")
    dst="$TOOLS_BIN/$name"
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
      "$name" "$src" "$(stat -c %i "$src")" "$dst" "$(stat -c %i "$dst")" \
      "$(stat -c %h "$dst")" "$(sha256sum "$dst" | awk '{print $1}')" >> "$out" || return 1
  done
  src=${FC_BIN:-}
  dst=$(firecracker_bin_path)
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
    "firecracker" "$src" "$(stat -c %i "$src")" "$dst" "$(stat -c %i "$dst")" \
    "$(stat -c %h "$dst")" "$(sha256sum "$dst" | awk '{print $1}')" >> "$out" || return 1
}

record_exec_hashes() { # <outfile> [extra files...]
  local out=$1; shift
  : > "$out" || return 1
  local b
  for b in "$(sandbox_bin_path)" "$(nydusd_bin_path)" "$(firecracker_bin_path)" \
           "$(repo_bin_path)" "$(store_dump_bin_path)" "$(memsnap_bin_path)" \
           "$(memsnap_driver_bin_path)" "$@"; do
    [[ -n $b ]] || continue
    if [[ ! -f $b ]]; then
      log "record_exec_hashes: missing file $b"
      return 1
    fi
    printf '%s  %s\n' "$(sha256sum "$b" | awk '{print $1}')" "$b" >> "$out" || return 1
  done
}

prepare_tools() {
  local pair name src rc=0
  mkdir -p "$TOOLS"
  for pair in \
    "cas-digest:$FC_FALLBACK_REPO/build/cas-digest" \
    "nydus-image:$FC_FALLBACK_REPO/thirdparty/nydus/target/debug/nydus-image" \
    "upstream-nydusd:$FC_FALLBACK_REPO/thirdparty/nydus/target/debug/nydusd"; do
    name=${pair%%:*}
    src=${pair#*:}
    if [[ ! -x $TOOLS/$name && -x $src ]]; then
      ln -sfn "$src" "$TOOLS/$name" >>"$LOGS/preflight.log" 2>&1 || rc=1
    fi
  done
  return $rc
}

write_helper_sources() {
  mkdir -p "$TOOLS/src"
  cat > "$TOOLS/src/memsnap_driver.c" <<'EOF'
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    char exe[4096];
    ssize_t n = readlink("/proc/self/exe", exe, sizeof(exe) - 1);
    if (n <= 0 || n >= (ssize_t)sizeof(exe)) return 127;
    exe[n] = '\0';
    char *slash = strrchr(exe, '/');
    if (!slash) return 127;
    *slash = '\0';
    char real[4200];
    snprintf(real, sizeof(real), "%s/memsnap", exe);
    const char *log = getenv("PHASE2_SPLIT_TIMING_LOG");
    if (log && *log) setenv("AGENTVFS_SPLIT_TIMING_LOG", log, 1);
    argv[0] = real;
    execv(real, argv);
    perror("memsnap-driver execv");
    return 127;
}
EOF
  cat > "$TOOLS/src/libno_uffd.c" <<'EOF'
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <string.h>

static int blocked(const char *path) {
    return path && strstr(path, "/dev/userfaultfd") != NULL;
}

int open(const char *path, int flags, ...) {
    mode_t mode = 0;
    if (flags & (O_CREAT | O_TMPFILE)) {
        va_list ap; va_start(ap, flags); mode = (mode_t)va_arg(ap, int); va_end(ap);
    }
    if (blocked(path)) { errno = ENOENT; return -1; }
    static int (*real)(const char *, int, ...) = NULL;
    if (!real) real = dlsym(RTLD_NEXT, "open");
    return real(path, flags, mode);
}
int open64(const char *path, int flags, ...) {
    mode_t mode = 0;
    if (flags & (O_CREAT | O_TMPFILE)) {
        va_list ap; va_start(ap, flags); mode = (mode_t)va_arg(ap, int); va_end(ap);
    }
    if (blocked(path)) { errno = ENOENT; return -1; }
    static int (*real)(const char *, int, ...) = NULL;
    if (!real) real = dlsym(RTLD_NEXT, "open64");
    return real(path, flags, mode);
}
int openat(int dirfd, const char *path, int flags, ...) {
    mode_t mode = 0;
    if (flags & (O_CREAT | O_TMPFILE)) {
        va_list ap; va_start(ap, flags); mode = (mode_t)va_arg(ap, int); va_end(ap);
    }
    if (blocked(path)) { errno = ENOENT; return -1; }
    static int (*real)(int, const char *, int, ...) = NULL;
    if (!real) real = dlsym(RTLD_NEXT, "openat");
    return real(dirfd, path, flags, mode);
}
int openat64(int dirfd, const char *path, int flags, ...) {
    mode_t mode = 0;
    if (flags & (O_CREAT | O_TMPFILE)) {
        va_list ap; va_start(ap, flags); mode = (mode_t)va_arg(ap, int); va_end(ap);
    }
    if (blocked(path)) { errno = ENOENT; return -1; }
    static int (*real)(int, const char *, int, ...) = NULL;
    if (!real) real = dlsym(RTLD_NEXT, "openat64");
    return real(dirfd, path, flags, mode);
}
EOF
  cat > "$TOOLS/src/nydusd_no_uffd.c" <<'EOF'
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    char exe[4096];
    ssize_t n = readlink("/proc/self/exe", exe, sizeof(exe) - 1);
    if (n <= 0 || n >= (ssize_t)sizeof(exe)) return 127;
    exe[n] = '\0';
    char *slash = strrchr(exe, '/');
    if (!slash) return 127;
    *slash = '\0';
    char lib[4200];
    snprintf(lib, sizeof(lib), "%s/libno_uffd.so", exe);
    setenv("LD_PRELOAD", lib, 1);
    char real[4200];
    snprintf(real, sizeof(real), "%s/nydusd", exe);
    argv[0] = real;
    execv(real, argv);
    perror("nydusd-no-uffd execv");
    return 127;
}
EOF
}

prepare_helpers() {
  [[ -x $(memsnap_driver_bin_path) && -f $(no_uffd_lib_path) && -x $(no_uffd_wrapper_path) ]] && return 0
  if ! command -v gcc >/dev/null 2>&1; then
    log "helpers: gcc not installed"
    return 1
  fi
  write_helper_sources
  mkdir -p "$TOOLS_BIN"
  rm -f "$(memsnap_driver_bin_path)" "$(no_uffd_lib_path)" "$(no_uffd_wrapper_path)"
  gcc -O2 -Wall -o "$(memsnap_driver_bin_path)" "$TOOLS/src/memsnap_driver.c" >>"$LOGS/helpers.log" 2>&1 || return 1
  gcc -shared -fPIC -O2 -Wall -o "$(no_uffd_lib_path)" "$TOOLS/src/libno_uffd.c" -ldl >>"$LOGS/helpers.log" 2>&1 || return 1
  gcc -O2 -Wall -o "$(no_uffd_wrapper_path)" "$TOOLS/src/nydusd_no_uffd.c" >>"$LOGS/helpers.log" 2>&1 || return 1
  chmod 0555 "$(memsnap_driver_bin_path)" "$(no_uffd_wrapper_path)"
  chmod 0444 "$(no_uffd_lib_path)"
}

prepare_gate14_fixture() {
  local inst=$GATE14_INSTANCE
  local src_root="$FC_FIXTURE_SRC/p162__mem/rootfs"
  local out="$RUNTIME_FIXTURE/$inst"
  if [[ ! -f $src_root/opt/agentstate/guest-init.sh || ! -f $FC_FIXTURE_SRC/vmlinuz || \
        ! -f $FC_FIXTURE_SRC/irfs.cpio.gz ]]; then
    return 1
  fi
  if [[ -f $out/boot.rafs && -d $out/blobs && -n $(ls -A "$out/blobs" 2>/dev/null) && \
        -f $RUNTIME_FIXTURE/vmlinuz && -f $RUNTIME_FIXTURE/irfs.cpio.gz && \
        -f $out/.runtime-marker ]]; then
    return 0
  fi
  local nydus_image=$TOOLS/nydus-image
  [[ -x $nydus_image ]] || nydus_image=$FC_FALLBACK_REPO/thirdparty/nydus/target/debug/nydus-image
  [[ -x $nydus_image ]] || return 1
  log "fixture: building Runtime gate14 fixture $out (Runtime guest-ready marker only)"
  rm -rf "$out" "$RUNTIME_FIXTURE/vmlinuz" "$RUNTIME_FIXTURE/irfs.cpio.gz"
  mkdir -p "$RUNTIME_FIXTURE" "$out" "$out/blobs"
  cp -a "$FC_FIXTURE_SRC/vmlinuz" "$RUNTIME_FIXTURE/vmlinuz" || return 1
  cp -a "$FC_FIXTURE_SRC/irfs.cpio.gz" "$RUNTIME_FIXTURE/irfs.cpio.gz" || return 1
  cp -a --reflink=auto "$src_root" "$out/rootfs" || return 1
  python3 - "$out/rootfs/opt/agentstate/guest-init.sh" <<'PY' || return 1
import sys
from pathlib import Path
p = Path(sys.argv[1])
s = p.read_text()
if "FC1_GUEST_READY" not in s:
    if "echo ASRUN_BOOT\n" not in s:
        raise SystemExit("guest-init.sh missing echo ASRUN_BOOT")
    s = s.replace("echo ASRUN_BOOT\n", "echo ASRUN_BOOT\necho FC1_GUEST_READY\n", 1)
    p.write_text(s)
PY
  "$nydus_image" create -t dir-rafs -B "$out/boot.rafs" -D "$out/blobs" "$out/rootfs" \
    >"$LOGS/fixture-build.log" 2>&1 || return 1
  rm -rf "$out/rootfs"
  printf 'source=%s\ninst=%s\n' "$FC_FIXTURE_SRC/p162__mem/rootfs" "$inst" > "$out/.runtime-marker"
  return 0
}

export_common_env() {
  export CARGO_TARGET_DIR="$TARGET"
  export TMPDIR="$TMP"
  export PYTHONDONTWRITEBYTECODE=1
  export P0
  export FC_BIN
  export AGENTVFS_FC_P0="$P0"
  export AGENTVFS_FC_REQUIRE_REAL=1
  mkdir -p "$TMP_FC_TEST" "$TMP_FC_LIVE" "$TMP_SERVICE_TEST" "$TMP_CAPTURE_TEST" "$TMP_PROCESS_TEST"
  export AGENTVFS_FC_TEST_ROOT="$TMP_FC_TEST"
  export AGENTVFS_LIVE_TEST_ROOT="$TMP_FC_LIVE"
  export AGENTVFS_SERVICE_TEST_ROOT="$TMP_SERVICE_TEST"
  export AGENTVFS_CAPTURE_TEST_ROOT="$TMP_CAPTURE_TEST"
  export AGENTVFS_PROCESS_TEST_ROOT="$TMP_PROCESS_TEST"
  local fc_exec; fc_exec=$(firecracker_bin_path)
  [[ -x $fc_exec ]] || fc_exec="$FC_BIN"
  export AGENTVFS_FC_BIN="$fc_exec"
  export AGENTVFS_NYDUSD_BIN="$(nydusd_bin_path)"
  export AGENTVFS_MEMSNAP_BIN="$(memsnap_bin_path)"
  export AGENTVFS_SANDBOX_BIN="$(sandbox_bin_path)"
  export AGENTVFS_GATE_SOCKET_ROOT="$SOCKETS"
  if [[ -x $TOOLS/nydus-image ]]; then
    export NYDUS_IMAGE_BIN="$TOOLS/nydus-image"
    export NYDUS_IMAGE="$TOOLS/nydus-image"
  fi
  if [[ -x $TOOLS/cas-digest ]]; then
    export CAS_DIGEST_CPP="$TOOLS/cas-digest"
  fi
  if [[ -x $TOOLS/upstream-nydusd ]]; then
    export UPSTREAM_NYDUSD="$TOOLS/upstream-nydusd"
  fi
}

prereq_missing() {
  local missing=""
  kvm_ok || missing="$missing KVM"
  uffd_ok || missing="$missing userfaultfd"
  if [[ -z $P0 || ! -d $P0 ]]; then
    missing="$missing P0"
  else
    local f
    for f in "$P0/vmlinuz" "$P0/boot.rafs" "$P0/irfs2/bin/busybox" \
             "$P0/irfs2/lib/modules/virtiofs.ko" "$P0/rootfs/p0probe"; do
      [[ -e $f ]] || missing="$missing $f"
    done
    [[ -n $(ls -A "$P0/blobs" 2>/dev/null) ]] || missing="$missing $P0/blobs"
  fi
  [[ -n $FC_BIN && -x $FC_BIN ]] || missing="$missing firecracker-binary"
  [[ -x $TOOLS/nydus-image ]] || missing="$missing nydus-image"
  [[ -x $TOOLS/cas-digest ]] || missing="$missing cas-digest"
  [[ -x $TOOLS/upstream-nydusd ]] || missing="$missing upstream-nydusd"
  printf '%s' "${missing# }"
}

hash_files() { # <out> <file...>
  local out=$1; shift
  : > "$out"
  local f
  for f in "$@"; do
    if [[ -f $f ]]; then
      printf '%s  %s\n' "$(sha256sum "$f" | awk '{print $1}')" "$f" >> "$out"
    else
      printf 'MISSING  %s\n' "$f" >> "$out"
    fi
  done
}

hash_tree_summary() { # <root> <out>
  python3 - "$1" <<'PY' > "$2"
import hashlib, os, sys
root = sys.argv[1]
h = hashlib.sha256()
for dirpath, dirnames, filenames in os.walk(root):
    dirnames.sort()
    for name in sorted(filenames):
        p = os.path.join(dirpath, name)
        rel = os.path.relpath(p, root)
        h.update(rel.encode())
        h.update(b"\0")
        try:
            if os.path.islink(p):
                h.update(b"L" + os.readlink(p).encode())
            else:
                with open(p, "rb") as fh:
                    for chunk in iter(lambda: fh.read(1 << 20), b""):
                        h.update(chunk)
        except OSError:
            h.update(b"ERR")
        h.update(b"\n")
print(h.hexdigest(), root)
PY
}

stage_preflight() {
  local logf="$LOGS/preflight.log"
  : > "$logf"
  resolve_p0 || true
  resolve_fc || true
  prepare_tools || true
  prepare_helpers || true
  write_driver_script
  write_fault_driver_script
  local missing tools_missing t
  missing=$(prereq_missing)
  tools_missing=""
  for t in python3 cpio gzip curl strace sha256sum git cargo gcc; do
    command -v "$t" >/dev/null 2>&1 || tools_missing="$tools_missing $t"
  done
  local fixture_ok=0
  if prepare_gate14_fixture; then fixture_ok=1; fi
  local frozen_ok=0
  [[ -f $FROZEN/$GATE14_INSTANCE.steps.jsonl ]] && frozen_ok=1
  local src_base branch wt_dirty kvm=0 uffd=0
  src_base=$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)
  branch=$(git -C "$ROOT" rev-parse --abbrev-ref HEAD 2>/dev/null || echo unknown)
  wt_dirty=$(git -C "$ROOT" status --porcelain 2>/dev/null | wc -l | tr -d ' ')
  kvm_ok && kvm=1 || true
  uffd_ok && uffd=1 || true
  mkdir -p "$TOOLS" "$TOOLS_BIN" "$TMP" "$SOCKETS" "$FIXTURE" "$FC_TEST_ROOT" "$FC_LIVE_ROOT"
  {
    echo "base=$B"
    echo "short_root=$SHORT_ROOT"
    echo "tmp=$TMP"
    echo "sockets=$SOCKETS"
    echo "target=$TARGET"
    echo "tools_bin=$TOOLS_BIN"
    echo "profile=$PROFILE"
    echo "p0=$P0"
    echo "fc_source_bin=$FC_BIN"
    echo "fc_exec_bin=$(firecracker_bin_path)"
    echo "nydusd_bin=$(nydusd_bin_path)"
    echo "sandbox_bin=$(sandbox_bin_path)"
    echo "memsnap_bin=$(memsnap_bin_path)"
    echo "memsnap_driver_bin=$(memsnap_driver_bin_path)"
    echo "runtime_fixture=$RUNTIME_FIXTURE"
    echo "frozen=$FROZEN"
    echo "gate14_instance=$GATE14_INSTANCE"
    echo "source_base=$src_base"
    echo "branch=$branch"
    echo "worktree=$ROOT"
    echo "worktree_dirty_files=$wt_dirty"
    echo "kvm_ok=$kvm"
    echo "uffd_ok=$uffd"
    echo "gate14_fixture_ok=$fixture_ok"
    echo "frozen_ok=$frozen_ok"
    echo "path_bytes=$(printf '%s' "$B" | wc -c | tr -d ' ')"
  } > "$EVIDENCE/preflight.env"
  hash_files "$EVIDENCE/fixture-hashes.txt" \
    "$P0/vmlinuz" "$P0/boot.rafs" "$P0/boot-workbench.rafs" \
    "$P0/irfs2/bin/busybox" "$P0/irfs2/lib/modules/virtiofs.ko" "$P0/rootfs/p0probe" \
    "$FC_FIXTURE_SRC/vmlinuz" "$FC_FIXTURE_SRC/irfs.cpio.gz" \
    "$FC_FIXTURE_SRC/p162__mem/boot.rafs" "$FC_FIXTURE_SRC/p162__mem/rootfs/opt/agentstate/guest-init.sh" \
    "$FC_FIXTURE_SRC/p162__mem/rootfs/opt/agentstate/replay_driver.py" \
    "$FROZEN/$GATE14_INSTANCE.steps.jsonl" \
    "$RUNTIME_FIXTURE/vmlinuz" "$RUNTIME_FIXTURE/irfs.cpio.gz" \
    "$RUNTIME_FIXTURE/$GATE14_INSTANCE/boot.rafs"
  if [[ -d $RUNTIME_FIXTURE/$GATE14_INSTANCE/blobs ]]; then
    for b in "$RUNTIME_FIXTURE/$GATE14_INSTANCE/blobs"/*; do
      [[ -f $b ]] && printf '%s  %s\n' "$(sha256sum "$b" | awk '{print $1}')" "$b" >> "$EVIDENCE/fixture-hashes.txt"
    done
  fi
  hash_files "$EVIDENCE/runner-hashes.txt" \
    "$ROOT/scripts/gate51-sandbox-runtime-phase2.sh" \
    "$ROOT/benchmarks/agent-state/adapters_runtime.py" \
    "$ROOT/benchmarks/agent-state/harness.py"
  if [[ -x $(firecracker_bin_path) && -x $(nydusd_bin_path) && \
        -x $(sandbox_bin_path) && -x $(memsnap_bin_path) ]]; then
    hash_files "$EVIDENCE/binary-hashes.txt" \
      "$(firecracker_bin_path)" "$(nydusd_bin_path)" "$(sandbox_bin_path)" \
      "$(repo_bin_path)" "$(store_dump_bin_path)" "$(memsnap_bin_path)" \
      "$(memsnap_driver_bin_path)" "$(no_uffd_wrapper_path)" "$(no_uffd_lib_path)"
  else
    rm -f "$EVIDENCE/binary-hashes.txt"
  fi
  local all_missing="${missing}${tools_missing}"
  if [[ $fixture_ok != 1 ]]; then all_missing="$all_missing runtime-gate14-fixture"; fi
  if [[ $frozen_ok != 1 ]]; then all_missing="$all_missing frozen-p162"; fi
  if [[ -n $all_missing ]]; then
    write_status preflight BLOCKED 2 "missing:${all_missing}"
    return 0
  fi
  write_status preflight PASS 0 "kvm=1 uffd=1 p0=$P0 fc=$FC_BIN profile=$PROFILE fixture=ready source=$src_base"
}

ensure_binaries() {
  local need=0 name
  for name in agentvfs-sandbox nydusd agentvfs-repo store_dump memsnap; do
    [[ -x $(built_bin_path "$name") ]] || need=1
  done
  if [[ $need == 1 ]]; then
    log "build: auto-building $PROFILE runtime binaries"
    local rc=0
    (
      cd "$ROOT" || exit 1
      cargo build --locked ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"} -p agentvfs \
        --bin agentvfs-sandbox --bin agentvfs-repo --bin store_dump --bin memsnap &&
      cargo build --locked ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"} -p nydusd
    ) >>"$LOGS/build-auto.log" 2>&1 || rc=$?
    [[ $rc -eq 0 ]] || return "$rc"
  fi
  for name in agentvfs-sandbox nydusd agentvfs-repo store_dump memsnap; do
    [[ -x $(built_bin_path "$name") ]] || return 1
  done
  prepare_helpers || return 1
  if [[ ! -x $(nydusd_bin_path) || ! -x $(sandbox_bin_path) || \
        ! -x $(repo_bin_path) || ! -x $(store_dump_bin_path) || \
        ! -x $(memsnap_bin_path) || ! -x $(memsnap_driver_bin_path) || \
        ! -x $(firecracker_bin_path) ]]; then
    publish_immutable_binaries || return 1
  fi
  export AGENTVFS_NYDUSD_BIN="$(nydusd_bin_path)"
  export AGENTVFS_FC_BIN="$(firecracker_bin_path)"
  export AGENTVFS_SANDBOX_BIN="$(sandbox_bin_path)"
  export AGENTVFS_MEMSNAP_BIN="$(memsnap_bin_path)"
  [[ -x $(firecracker_bin_path) && -x $(nydusd_bin_path) && \
     -x $(sandbox_bin_path) && -x $(repo_bin_path) && \
     -x $(store_dump_bin_path) && -x $(memsnap_bin_path) && \
     -x $(memsnap_driver_bin_path) ]]
}

stage_build() {
  local logf="$LOGS/build.log"
  : > "$logf"
  if ! command -v cargo >/dev/null 2>&1; then
    write_status build BLOCKED 2 "cargo not installed"
    return 0
  fi
  log "build: $PROFILE worktree binaries (agentvfs-sandbox/agentvfs-repo/store_dump/memsnap + nydusd)"
  local rc=0
  (
    cd "$ROOT" || exit 1
    cargo build --locked ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"} -p agentvfs \
      --bin agentvfs-sandbox --bin agentvfs-repo --bin store_dump --bin memsnap &&
    cargo build --locked ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"} -p nydusd
  ) >>"$logf" 2>&1 || rc=$?
  local publish_rc=0
  prepare_helpers >>"$logf" 2>&1 || publish_rc=$?
  if [[ $rc -eq 0 && $publish_rc -eq 0 ]]; then
    publish_immutable_binaries >>"$logf" 2>&1 || publish_rc=$?
    if [[ $publish_rc -eq 0 ]]; then
      write_binary_copies_manifest "$EVIDENCE/binary-copies.tsv" >>"$logf" 2>&1 || publish_rc=$?
    fi
  fi
  hash_files "$EVIDENCE/binary-hashes.txt" \
    "$(firecracker_bin_path)" "$(nydusd_bin_path)" "$(sandbox_bin_path)" \
    "$(repo_bin_path)" "$(store_dump_bin_path)" "$(memsnap_bin_path)" \
    "$(memsnap_driver_bin_path)" "$(no_uffd_wrapper_path)" "$(no_uffd_lib_path)"
  hash_files "$EVIDENCE/runner-hashes.txt" \
    "$ROOT/scripts/gate51-sandbox-runtime-phase2.sh" \
    "$ROOT/benchmarks/agent-state/adapters_runtime.py" \
    "$ROOT/benchmarks/agent-state/harness.py"
  if [[ $rc -eq 0 && $publish_rc -eq 0 && \
        -x $(firecracker_bin_path) && -x $(sandbox_bin_path) && \
        -x $(nydusd_bin_path) && -x $(memsnap_bin_path) && \
        -x $(memsnap_driver_bin_path) && -x $(repo_bin_path) && -x $(store_dump_bin_path) ]]; then
    write_status build PASS 0 "profile=$PROFILE target=$TARGET immutable_copies=$TOOLS_BIN binaries=sandbox,nydusd,memsnap,repo,store_dump,firecracker helpers=memsnap-driver,nydusd-no-uffd"
  else
    local fail_rc=$rc
    if [[ $fail_rc -eq 0 && $publish_rc -ne 0 ]]; then fail_rc=$publish_rc; fi
    write_status build FAIL "$fail_rc" "profile=$PROFILE rc=$rc publish_rc=$publish_rc see $logf"
  fi
}

write_driver_script() {
  mkdir -p "$TOOLS"
  cat > "$SAMPLER_DRIVER" <<'PYDRIVER_EOF'
#!/usr/bin/env python3
"""Real Runtime (agentvfs-sandbox live_deferred) Phase 2 driver for gate51.

Drives the actual `agentvfs-sandbox serve --backend fc` UDS service with real
nydusd, memsnap and Firecracker + a real guest: fresh parentless live root ->
parented Diff (N writes + dirty union/prefault) -> drained in-place rollback
-> dual-UFFD restore of root -> rollback mode=restore of the sparse Diff with
exact guest RAM (tmpfs pattern md5), FS, CAS and process assertions -> stop /
recover / restart recovery / leak checks. Metrics mode records external 50 ms
PSS by role, strace openat store-open counts and per-capture split legs
(hash_walk etc.) via the memsnap instrumentation shim.
"""
import argparse
import collections
import hashlib
import json
import os
import pathlib
import re
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import threading
import time

PROTOCOL = 1

GUEST_INIT = r'''#!/bin/sh
mount -t proc none /proc
echo "1 4 1 7" > /proc/sys/kernel/printk 2>/dev/null || true
mount -t sysfs none /sys
mount -t devtmpfs none /dev 2>/dev/null || true
mkdir -p /tmp
mount -t tmpfs -o size=256m tmpfs /tmp 2>/dev/null || true
insmod /lib/modules/virtiofs.ko 2>/dev/null || true
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo FC1_GUEST_MOUNT_FAILED; reboot -f; exec /bin/sh; }
V=/mnt/vfs
exec 3< /dev/ttyS0
echo FC1_GUEST_READY
counter=0
while true; do
  line=""
  if ! IFS= read -r line <&3; then
    continue
  fi
  set -- $line
  cmd="${1:-}"
  case "$cmd" in
    PING)
      echo "GUEST_PONG"
      ;;
    WRITE)
      path="$2"; shift 2; value="$*"
      dir=$(dirname "$path")
      mkdir -p "$V$dir" 2>/dev/null || true
      printf '%s\n' "$value" > "$V$path"
      sync
      echo "WRITE_ACK $path"
      ;;
    READ)
      path="$2"
      echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true
      if [ -e "$V$path" ]; then
        content=$(cat "$V$path" 2>/dev/null)
        echo "READ_ACK $path $content"
      else
        echo "READ_ACK $path <missing>"
      fi
      ;;
    DRAIN)
      seq="$2"
      sync
      counter=$((counter+1))
      echo "RBDRAIN_SYNCED seq=$seq n=$counter"
      goline=""
      if IFS= read -r -t 30 goline <&3; then
        set -- $goline
        if [ "${1:-}" = "GO" ] && [ "${2:-}" = "$seq" ]; then
          echo "GO_ACK seq=$seq lin=${4:-}"
        else
          echo "GO_BAD seq=$seq line=$goline"
        fi
      else
        echo "RBDRAIN_WATCHDOG fired=1 seq=$seq"
      fi
      ;;
    RAMPAT)
      path="$2"; seed="$3"; bytes="$4"
      f="/tmp$path"
      mkdir -p "$(dirname "$f")" 2>/dev/null || true
      yes "$seed" 2>/dev/null | head -c "$bytes" > "$f"
      size=$(wc -c < "$f" | tr -d ' ')
      md5=$(md5sum "$f" | cut -d' ' -f1)
      echo "RAMPAT_ACK $path $size $md5"
      ;;
    RAMCHECK)
      path="$2"
      f="/tmp$path"
      if [ -e "$f" ]; then
        size=$(wc -c < "$f" | tr -d ' ')
        md5=$(md5sum "$f" | cut -d' ' -f1)
        echo "RAMCHECK_ACK $path $size $md5"
      else
        echo "RAMCHECK_ACK $path 0 <missing>"
      fi
      ;;
    EXIT)
      echo "GUEST_EXIT"
      sync
      reboot -f
      ;;
    *)
      echo "GUEST_UNKNOWN $cmd"
      ;;
  esac
done
'''


class CheckError(RuntimeError):
    pass


def now_us():
    return int(time.monotonic() * 1_000_000)


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def wait_for(pred, timeout, interval=0.02):
    deadline = time.monotonic() + timeout
    while True:
        value = pred()
        if value:
            return value
        if time.monotonic() >= deadline:
            return None
        time.sleep(interval)


def read_cmdline(pid):
    try:
        raw = pathlib.Path(f"/proc/{pid}/cmdline").read_bytes()
    except OSError:
        return None
    return [part.decode("utf-8", "replace") for part in raw.split(b"\0") if part]


def role_of(parts):
    if not parts:
        return None
    base = os.path.basename(parts[0])
    if base in ("agentvfs-sandbox", "agentvfs-sandbo"):
        return "runtime"
    if base == "firecracker":
        return "firecracker"
    if base == "nydusd":
        return "nydusd"
    if base in ("memsnap", "memsnap-driver"):
        return "memsnap"
    return None


def scan_role_processes(needles, include_runtime=True):
    if isinstance(needles, (str, pathlib.Path)):
        needles = [str(needles)]
    needles = [str(n) for n in needles if n]
    found = []
    try:
        entries = list(os.scandir("/proc"))
    except OSError:
        return found
    for entry in entries:
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid == os.getpid():
            continue
        parts = read_cmdline(pid)
        role = role_of(parts)
        if role is None:
            continue
        if role == "runtime" and not include_runtime:
            continue
        if any(needle in arg for needle in needles for arg in parts):
            found.append({"pid": pid, "role": role, "argv0": parts[0]})
    return sorted(found, key=lambda row: (row["role"], row["pid"]))


def read_fd_targets(pid):
    out = {}
    fd_dir = pathlib.Path(f"/proc/{pid}/fd")
    try:
        entries = list(fd_dir.iterdir())
    except OSError:
        return out
    for entry in entries:
        try:
            out[int(entry.name)] = os.readlink(entry)
        except (OSError, ValueError):
            pass
    return out


def read_pss(pid):
    try:
        text = pathlib.Path(f"/proc/{pid}/smaps_rollup").read_text()
    except OSError:
        return None
    for line in text.splitlines():
        if line.startswith("Pss:"):
            parts = line.split()
            if len(parts) >= 2:
                try:
                    return int(parts[1]) * 1024
                except ValueError:
                    return None
    return None


class Evidence:
    def __init__(self, base):
        self.base = base
        self.checks = []
        self.ops = base / "ops"
        self.ops.mkdir(parents=True, exist_ok=True)
        self.transcript = base / "transcript.log"
        self.transcript.write_text("")

    def log(self, line):
        with self.transcript.open("a") as handle:
            handle.write(line + "\n")
        print(line, flush=True)

    def check(self, name, ok, detail=""):
        detail = str(detail)
        self.checks.append({"name": name, "ok": bool(ok), "detail": detail[:2000]})
        if not ok:
            self.log(f"FAIL {name}" + (f" — {detail}" if detail else ""))
            raise CheckError(f"{name}: {detail}")
        self.log(f"PASS {name}" + (f" — {detail}" if detail else ""))

    def record_op(self, op_id, request, response):
        doc = {"request": request, "response": response}
        (self.ops / f"{op_id}.json").write_text(json.dumps(doc, indent=2, sort_keys=True) + "\n")


class LogScanner:
    def __init__(self, path, from_end=True):
        self.path = pathlib.Path(path)
        self.offset = self.path.stat().st_size if (from_end and self.path.exists()) else 0
        self.pending = b""

    def poll(self):
        lines = []
        try:
            file = open(self.path, "rb")
        except OSError:
            return lines
        try:
            size = self.path.stat().st_size
            if size < self.offset:
                self.offset = 0
                self.pending = b""
            file.seek(self.offset)
            data = file.read()
            self.offset += len(data)
        finally:
            file.close()
        if not data:
            return lines
        self.pending += data
        while b"\n" in self.pending:
            raw, self.pending = self.pending.split(b"\n", 1)
            if raw.endswith(b"\r"):
                raw = raw[:-1]
            lines.append(raw.decode("utf-8", "replace").strip())
        return lines

    def wait_prefix(self, prefix, timeout):
        deadline = time.monotonic() + timeout
        while True:
            for line in self.poll():
                if line.startswith(prefix):
                    return line
            if time.monotonic() >= deadline:
                return None
            time.sleep(0.01)


def guest_send(fifo, line):
    fd = os.open(str(fifo), os.O_WRONLY | os.O_NONBLOCK)
    try:
        payload = (line + "\n").encode()
        written = 0
        deadline = time.monotonic() + 10.0
        while written < len(payload):
            try:
                written += os.write(fd, payload[written:])
            except BlockingIOError:
                if time.monotonic() >= deadline:
                    raise CheckError(f"guest fifo blocked writing {line!r}")
                time.sleep(0.01)
    finally:
        os.close(fd)


def guest_write(ev, fifo, scanner, path, content, timeout=15):
    guest_send(fifo, f"WRITE {path} {content}")
    ack = scanner.wait_prefix(f"WRITE_ACK {path}", timeout)
    ev.check(f"guest_write:{path}", ack == f"WRITE_ACK {path}", ack)


def guest_read(ev, fifo, scanner, path, expected, timeout=15, check_name=None):
    guest_send(fifo, f"READ {path}")
    prefix = f"READ_ACK {path} "
    line = scanner.wait_prefix(prefix, timeout)
    actual = line[len(prefix):] if line is not None else None
    ev.check(check_name or f"guest_read:{path}", actual == expected,
             f"got={actual!r} expected={expected!r}")


def guest_ping(ev, fifo, scanner, timeout=10):
    guest_send(fifo, "PING")
    line = scanner.wait_prefix("GUEST_PONG", timeout)
    ev.check("guest_ping", line is not None, line)


def guest_rampat(ev, fifo, scanner, path, seed, nbytes, check_name, timeout=30):
    guest_send(fifo, f"RAMPAT {path} {seed} {nbytes}")
    line = scanner.wait_prefix(f"RAMPAT_ACK {path} ", timeout)
    ev.check(check_name, line is not None, line)
    bits = line.split()
    ev.check(check_name + "_size", len(bits) >= 4 and int(bits[2]) == nbytes, line)
    return bits[-1]


def guest_ramcheck(ev, fifo, scanner, path, expected_md5, nbytes, check_name, timeout=30):
    guest_send(fifo, f"RAMCHECK {path}")
    line = scanner.wait_prefix(f"RAMCHECK_ACK {path} ", timeout)
    ev.check(check_name, line is not None, line)
    bits = line.split()
    ev.check(check_name + "_content",
             len(bits) >= 4 and int(bits[2]) == nbytes and bits[3] == expected_md5,
             f"got={line!r} expected_size={nbytes} expected_md5={expected_md5}")


def unix_http_json(path, method, request_path, timeout=10):
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(timeout)
    try:
        sock.connect(str(path))
        req = (f"{method} {request_path} HTTP/1.1\r\n"
               "Host: localhost\r\nConnection: close\r\n\r\n").encode()
        sock.sendall(req)
        raw = b""
        while True:
            chunk = sock.recv(65536)
            if not chunk:
                break
            raw += chunk
            header_end = raw.find(b"\r\n\r\n")
            if header_end < 0:
                continue
            header_text = raw[:header_end].decode("utf-8", "replace")
            lines = header_text.split("\r\n")
            status_parts = lines[0].split()
            if len(status_parts) < 2:
                continue
            content_length = None
            for line in lines[1:]:
                if ":" in line:
                    name, value = line.split(":", 1)
                    if name.strip().lower() == "content-length":
                        try:
                            content_length = int(value.strip())
                        except ValueError:
                            content_length = None
            if content_length is not None and len(raw) >= header_end + 4 + content_length:
                break
            if content_length is None and status_parts[1] in ("204", "304"):
                break
    finally:
        sock.close()
    head, sep, payload = raw.partition(b"\r\n\r\n")
    if not sep:
        raise CheckError(f"nydusd HTTP response malformed on {request_path}: {raw[:200]!r}")
    status_line = head.split(b"\r\n")[0].decode("utf-8", "replace")
    parts = status_line.split()
    if len(parts) < 2 or parts[1] != "200":
        raise CheckError(f"nydusd HTTP {request_path} failed: {status_line} {payload[:200]!r}")
    return json.loads(payload.decode())


def runtime_request(sock_path, op_id, sandbox_id, generation, body, timeout=300):
    request = {
        "protocol_version": PROTOCOL,
        "op_id": op_id,
        "sandbox": {"sandbox_id": sandbox_id, "generation": generation},
        "body": body,
    }
    line = (json.dumps(request, separators=(",", ":")) + "\n").encode()
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(timeout)
    try:
        sock.connect(str(sock_path))
        sock.sendall(line)
        chunks = []
        while True:
            chunk = sock.recv(65536)
            if not chunk:
                break
            chunks.append(chunk)
            if b"\n" in chunk:
                break
    finally:
        sock.close()
    raw = b"".join(chunks).decode("utf-8", "replace").strip()
    if not raw:
        raise CheckError(f"runtime returned empty response for {op_id}")
    response = json.loads(raw.splitlines()[0])
    return request, response


class ServerHandle:
    def __init__(self, proc, server_pid, stderr_path, stderr_handle, metrics, strace_log):
        self.proc = proc
        self.server_pid = server_pid
        self.stderr_path = stderr_path
        self.stderr_handle = stderr_handle
        self.metrics = metrics
        self.strace_log = strace_log

    def stderr_tail(self):
        try:
            return self.stderr_path.read_text()[-2000:]
        except OSError:
            return ""


def start_server(base, sandbox_bin, memsnap_bin, rt_sock, state_dir, metrics, label):
    stderr_path = base / f"serve-{label}.stderr.log"
    stderr_handle = open(stderr_path, "wb")
    env = dict(os.environ)
    env["AGENTVFS_MEMSNAP_BIN"] = str(memsnap_bin)
    serve = [
        str(sandbox_bin), "serve",
        "--socket", str(rt_sock),
        "--state-dir", str(state_dir),
        "--workers", "4",
        "--backend", "fc",
    ]
    strace_log = base / f"strace-{label}.log"
    if metrics:
        cmd = ["strace", "-f", "-e", "trace=openat,openat2,open,execve",
               "-o", str(strace_log)] + serve
    else:
        cmd = serve
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=stderr_handle,
                            env=env, start_new_session=True)
    if metrics:
        def find_child():
            for entry in os.scandir("/proc"):
                if not entry.name.isdigit():
                    continue
                pid = int(entry.name)
                parts = read_cmdline(pid)
                if not parts or os.path.basename(parts[0]) != "agentvfs-sandbox":
                    continue
                if str(rt_sock) in parts:
                    try:
                        stat = pathlib.Path(f"/proc/{pid}/stat").read_text()
                        ppid = int(stat.rsplit(")", 1)[1].split()[1])
                    except (OSError, ValueError, IndexError):
                        continue
                    if ppid == proc.pid:
                        return pid
            return None
        server_pid = wait_for(find_child, 8.0, 0.01)
        if server_pid is None:
            detail = stderr_path.read_text()[-2000:] if stderr_path.exists() else ""
            raise CheckError(f"server child not found under strace: rc={proc.poll()} stderr={detail}")
    else:
        server_pid = proc.pid

    def sock_ready():
        if proc.poll() is not None:
            return "exited"
        try:
            st = os.stat(rt_sock)
        except OSError:
            return None
        if (st.st_mode & 0o170000) != 0o140000:
            return None
        probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        probe.settimeout(0.2)
        try:
            probe.connect(str(rt_sock))
            probe.close()
            return True
        except OSError:
            try:
                probe.close()
            except OSError:
                pass
            return None

    ok = wait_for(sock_ready, 10.0, 0.01)
    if ok == "exited" or not ok:
        rc = proc.poll()
        detail = stderr_path.read_text()[-2000:] if stderr_path.exists() else ""
        raise CheckError(f"server failed to bind {rt_sock}: rc={rc} stderr={detail}")
    return ServerHandle(proc, server_pid, stderr_path, stderr_handle, metrics, strace_log)


def stop_server(handle, timeout=10):
    server_pid = handle.server_pid
    if os.path.exists(f"/proc/{server_pid}"):
        try:
            os.kill(server_pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
    if not handle.metrics:
        try:
            rc = handle.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            handle.proc.kill()
            rc = handle.proc.wait(timeout=5)
    else:
        wait_for(lambda: not os.path.exists(f"/proc/{server_pid}"), timeout, 0.02)
        if os.path.exists(f"/proc/{server_pid}"):
            try:
                os.kill(server_pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        try:
            rc = handle.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            handle.proc.kill()
            rc = handle.proc.wait(timeout=5)
    try:
        handle.stderr_handle.close()
    except OSError:
        pass
    return rc


def read_process_records(state_dir, socket_dir):
    records = {}
    try:
        slots = list(pathlib.Path(state_dir).iterdir())
    except OSError:
        return records
    for slot in slots:
        path = slot / "process-state.json"
        if not path.is_file():
            continue
        try:
            doc = json.loads(path.read_text())
        except (OSError, ValueError):
            continue
        for proc in doc.get("processes", []):
            sock = proc.get("socket")
            if not sock or not str(sock).startswith(str(socket_dir) + "/"):
                continue
            ident = proc.get("identity") or {}
            records[proc.get("role", proc.get("key", "?"))] = {
                "pid": ident.get("pid"),
                "start_time_ticks": ident.get("start_time_ticks"),
                "status": proc.get("status"),
                "socket": sock,
                "slot": slot.name,
            }
    return records


def build_initrd(base, p0):
    irfs = base / "irfs"
    if irfs.exists():
        shutil.rmtree(irfs)
    subprocess.run(["cp", "-a", str(p0 / "irfs2"), str(irfs)], check=True)
    init = irfs / "init"
    init.write_text(GUEST_INIT)
    os.chmod(init, 0o755)
    (irfs / "tmp").mkdir(parents=True, exist_ok=True)
    initrd = base / "initramfs.cpio.gz"
    script = f"cd '{irfs}' && find . | cpio -o -H newc --quiet | gzip > '{initrd}'"
    subprocess.run(["bash", "-c", script], check=True)
    if not initrd.is_file():
        raise CheckError("initramfs build failed")
    return initrd


def make_config(base, short, nydusd, firecracker, p0, initrd, store=None, cache=None,
                boot=None, sockdir=None, sandbox_dir=None, mem_mib=512,
                nydusd_binary=None):
    sb = pathlib.Path(sandbox_dir) if sandbox_dir is not None else base / "sb"
    sdir = pathlib.Path(sockdir) if sockdir is not None else short / "s"
    st = pathlib.Path(store) if store is not None else base / "store"
    ca = pathlib.Path(cache) if cache is not None else base / "cache"
    bt = pathlib.Path(boot) if boot is not None else base / "boot.rafs"
    return {
        "sandbox_dir": str(sb),
        "store": str(st),
        "branch": "main",
        "bootstrap": str(bt),
        "nydusd": {
            "binary": str(nydusd_binary or nydusd),
            "request_queues": 1,
            "entry_timeout_ms": 1000,
            "attr_timeout_ms": 1000,
            "blobs_dir": str(p0 / "blobs"),
            "cache_dir": str(ca),
        },
        "vmm": "firecracker",
        "firecracker": {
            "binary": str(firecracker),
            "kernel_image": str(p0 / "vmlinuz"),
            "initrd": str(initrd),
            "vcpu_count": 2,
            "mem_size_mib": mem_mib,
        },
        "mem": {
            "capture": "live_deferred",
            "land": "deferred",
            "dirty": "union",
            "prefault": "required",
            "root_guard": "swap_clean",
            "sparse": True,
            "flatten_every": 16,
        },
        "socket_dir": str(sdir),
        "pool": {"fc_warm": 0},
        "timeouts": {
            "ready_ms": 30000,
            "quiesce_ms": 30000,
            "land_ms": 180000,
            "operation_ms": 240000,
        },
        "kill_escalation": {"term_grace_ms": 3000, "kill_grace_ms": 3000},
    }


class Sampler(threading.Thread):
    def __init__(self, needles, server_pid, samples_path):
        super().__init__(daemon=True)
        self.needles = [str(n) for n in needles]
        self.server_pid = server_pid
        self.samples_path = pathlib.Path(samples_path)
        self.stop_event = threading.Event()
        self.samples = []
        self.tick_totals = []
        self.tid_roles = {}
        self.pid_roles = {}
        self.started = time.monotonic()
        self.handle = open(self.samples_path, "w")

    def run(self):
        while not self.stop_event.is_set():
            t_ms = int((time.monotonic() - self.started) * 1000)
            rows = []
            total = 0
            try:
                entries = list(os.scandir("/proc"))
            except OSError:
                entries = []
            for entry in entries:
                if not entry.name.isdigit():
                    continue
                pid = int(entry.name)
                if pid == os.getpid():
                    continue
                parts = read_cmdline(pid)
                role = role_of(parts)
                if role is None:
                    continue
                if role == "runtime":
                    if pid != self.server_pid:
                        continue
                elif not any(self.needles and needle in arg
                             for needle in self.needles for arg in parts):
                    continue
                self.pid_roles[pid] = role
                try:
                    for task in os.scandir(f"/proc/{pid}/task"):
                        if task.name.isdigit():
                            self.tid_roles[int(task.name)] = role
                except OSError:
                    pass
                pss = read_pss(pid)
                if pss is None:
                    continue
                rows.append((pid, role, pss))
                total += pss
            for pid, role, pss in rows:
                rec = {"t_ms": t_ms, "pid": pid, "role": role, "pss_bytes": pss}
                self.samples.append(rec)
                self.handle.write(json.dumps(rec, sort_keys=True) + "\n")
            if rows:
                self.tick_totals.append(total)
            self.handle.flush()
            self.stop_event.wait(0.05)

    def finish(self):
        self.stop_event.set()
        self.join(timeout=3)
        try:
            self.handle.close()
        except OSError:
            pass
        role_stats = {}
        roles = sorted({row["role"] for row in self.samples} | {"runtime", "nydusd", "firecracker", "memsnap"})
        for role in roles:
            vals = [row["pss_bytes"] for row in self.samples if row["role"] == role]
            pids = sorted({row["pid"] for row in self.samples if row["role"] == role})
            if vals:
                role_stats[role] = {
                    "samples": len(vals),
                    "pids": pids,
                    "pss_peak_bytes": max(vals),
                    "pss_median_bytes": int(statistics.median(vals)),
                    "pss_last_bytes": vals[-1],
                }
            else:
                role_stats[role] = {
                    "samples": 0, "pids": [], "pss_peak_bytes": 0,
                    "pss_median_bytes": 0, "pss_last_bytes": 0,
                }
        total_peak = max(self.tick_totals) if self.tick_totals else 0
        total_median = int(statistics.median(self.tick_totals)) if self.tick_totals else 0
        return {
            "available": bool(self.samples),
            "samples_file": str(self.samples_path),
            "sample_count": len(self.samples),
            "tick_count": len(self.tick_totals),
            "role_stats": role_stats,
            "total_peak_bytes": total_peak,
            "total_median_bytes": total_median,
        }


def parse_strace_opens(trace_path, store, pid_roles):
    by_role = collections.Counter()
    by_path = collections.Counter()
    attempted_failed = 0
    total = 0
    lines = 0
    roles = dict(pid_roles)
    if not trace_path.is_file():
        return {"available": False, "reason": "trace file missing",
                "total_store_opens": 0, "by_role": {}, "by_path": {},
                "pid_roles": {str(k): v for k, v in sorted(roles.items())}}
    store_s = str(store)
    for line in trace_path.read_text(errors="replace").splitlines():
        lines += 1
        match = re.match(r"^(?:\[pid\s+)?(\d+)\]?\s+(.*)$", line)
        if not match:
            continue
        pid = int(match.group(1))
        rest = match.group(2)
        if rest.startswith("execve("):
            ex = re.search(r'execve\("((?:[^"\\]|\\.)*)"', rest)
            if ex:
                base = os.path.basename(ex.group(1))
                if base in ("agentvfs-sandbox", "firecracker", "nydusd",
                            "memsnap", "memsnap-driver"):
                    roles[pid] = {"agentvfs-sandbox": "runtime",
                                  "memsnap-driver": "memsnap"}.get(base, base)
            continue
        if not re.match(r"^(openat|openat2|open)\(", rest):
            continue
        path_match = re.search(r'"((?:[^"\\]|\\.)*)"', rest)
        if not path_match:
            continue
        opened = path_match.group(1).replace('\\"', '"').replace("\\\\", "\\")
        if opened != store_s and not opened.startswith(store_s + "/"):
            continue
        if not re.search(r"=\s*\d+\s*$", rest):
            attempted_failed += 1
            continue
        role = roles.get(pid, "other")
        total += 1
        by_role[role] += 1
        rel = os.path.relpath(opened, store_s)
        by_path[rel] += 1
    return {
        "available": total > 0,
        "trace_file": str(trace_path),
        "trace_lines": lines,
        "total_store_opens": total,
        "failed_store_opens": attempted_failed,
        "by_role": dict(sorted(by_role.items())),
        "by_path": dict(sorted(by_path.items())),
        "pid_roles": {str(k): v for k, v in sorted(roles.items())},
    }


def parse_split_legs(path):
    if not path or not pathlib.Path(path).is_file():
        return None
    legs = []
    current = None
    for line in pathlib.Path(path).read_text(errors="replace").splitlines():
        bits = line.split()
        if len(bits) < 2:
            continue
        tag, value = bits[0], " ".join(bits[1:])
        if tag == "map_guest_mem" or (tag == "parent_head" and current is not None
                                      and ("parent_head" in current or "hash_walk" in current)):
            if current is not None:
                legs.append(current)
            current = {}
        if current is None:
            current = {}
        try:
            current[tag] = float(value)
        except ValueError:
            current[tag] = value
    if current is not None:
        legs.append(current)
    return legs


def write_summary(base, doc):
    (base / "summary.json").write_text(json.dumps(doc, indent=2, sort_keys=True) + "\n")


def check_manifest_head(ev, memsnap, manifest, store, label, expected_depth,
                        expected_parent, expected_fs_root):
    r = subprocess.run([str(memsnap), "manifest-head", manifest, str(store)],
                       capture_output=True, text=True, timeout=30)
    ok = r.returncode == 0 and r.stdout.strip()
    ev.check(f"manifest_head_{label}_ok", bool(ok),
             f"rc={r.returncode} out={r.stdout.strip()} err={r.stderr.strip()[:300]}")
    try:
        head = json.loads(r.stdout.strip())
    except ValueError as exc:
        raise CheckError(f"manifest-head {label} malformed: {exc}: {r.stdout!r}")
    ev.check(f"manifest_head_{label}_depth", head.get("depth") == expected_depth, head)
    ev.check(f"manifest_head_{label}_parent", head.get("parent") == expected_parent, head)
    ev.check(f"manifest_head_{label}_fs_root", head.get("fs_root") == expected_fs_root, head)
    ev.check(f"manifest_head_{label}_pages",
             head.get("blocks") == 1 and head.get("pages", 0) > 0, head)
    return head


def store_branch_head(store_dump, store):
    r = subprocess.run([str(store_dump), str(store), "--branch", "main", "--list"],
                       capture_output=True, text=True, timeout=30)
    if r.returncode != 0 or not r.stdout.strip():
        return None
    m = re.match(r"^branch=\S+ root=([0-9a-f]{64})", r.stdout.strip().splitlines()[0])
    return m.group(1) if m else None


def compression_labels(store):
    def read(name):
        try:
            return (pathlib.Path(store) / name).read_text(errors="replace").strip()
        except OSError:
            return None
    ver = read("version")
    fmt = read("format")
    compressed = None
    try:
        compressed = int(ver or "0") >= 3
    except ValueError:
        compressed = None
    return {
        "store_version": ver,
        "format": fmt,
        "compressed": compressed,
        "label": f"runtime-live-deferred-store-v{ver or '?'}-format{fmt or '?'}-{'compressed' if compressed else 'uncompressed-or-unknown'}",
        "p162_caveat": "p162 uncompressed RefCache dedup result is not extrapolated to compressed stores; ABBA is instrumentation off/on, not a performance claim",
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", required=True)
    parser.add_argument("--short-root", required=True)
    parser.add_argument("--p0", required=True)
    parser.add_argument("--nydusd", required=True)
    parser.add_argument("--firecracker", required=True)
    parser.add_argument("--sandbox", required=True)
    parser.add_argument("--memsnap", required=True)
    parser.add_argument("--memsnap-driver", required=True)
    parser.add_argument("--store-dump", required=True)
    parser.add_argument("--metrics", type=int, default=1)
    parser.add_argument("--mem-mib", type=int, default=512)
    args = parser.parse_args()

    base = pathlib.Path(args.base).resolve()
    if base.exists():
        shutil.rmtree(base)
    base.mkdir(parents=True)
    short_root = pathlib.Path(args.short_root).resolve()
    short_root.mkdir(parents=True, exist_ok=True)
    short = short_root / f"d{os.getpid()}"
    if short.exists():
        shutil.rmtree(short)
    short.mkdir(parents=True)
    p0 = pathlib.Path(args.p0).resolve()
    nydusd = pathlib.Path(args.nydusd).resolve()
    firecracker = pathlib.Path(args.firecracker).resolve()
    sandbox = pathlib.Path(args.sandbox).resolve()
    memsnap = pathlib.Path(args.memsnap).resolve()
    memsnap_driver = pathlib.Path(args.memsnap_driver).resolve()
    store_dump = pathlib.Path(args.store_dump).resolve()
    metrics_enabled = bool(args.metrics)
    split_log = os.environ.get("PHASE2_SPLIT_TIMING_LOG")

    ev = Evidence(base)
    binary_paths = {
        "agentvfs-sandbox": sandbox,
        "nydusd": nydusd,
        "firecracker": firecracker,
        "memsnap": memsnap,
        "memsnap_driver": memsnap_driver,
        "store_dump": store_dump,
    }
    summary = {
        "schema_version": "phase2-runtime-driver-v1",
        "result": "fail",
        "runtime_path": True,
        "driver": "agentvfs-sandbox serve --backend fc live_deferred over UDS + real Firecracker/nydusd/memsnap + real guest",
        "base": str(base),
        "short_root": str(short),
        "p0": str(p0),
        "instrumentation": metrics_enabled,
        "binary_hashes": {},
        "checks": [],
    }
    server = None
    server2 = None
    sampler = None
    pid_roles = {}
    try:
        ev.log(f"driver: base={base} short={short} p0={p0} nydusd={nydusd} firecracker={firecracker} "
               f"sandbox={sandbox} memsnap={memsnap} memsnap_driver={memsnap_driver} metrics={metrics_enabled}")
        for label, path in list(binary_paths.items()):
            ev.check(f"binary_exists:{label}", path.is_file() and os.access(path, os.X_OK), str(path))
        binary_hashes = {}
        for label, path in sorted(binary_paths.items()):
            binary_hashes[label] = {"path": str(path), "sha256": sha256_file(path)}
        summary["binary_hashes"] = binary_hashes
        ev.log("binary hashes: " + json.dumps(binary_hashes, sort_keys=True))

        initrd = build_initrd(base, p0)
        shutil.copyfile(p0 / "boot.rafs", base / "boot.rafs")
        state_dir = base / "state"
        state_dir.mkdir(parents=True, exist_ok=True)
        rt_sock = short / "rt.sock"
        ev.check("socket_paths_fit_sun_len",
                 len(str(short / "s" / "fc.sock")) <= 107,
                 f"path={short / 's' / 'fc.sock'} bytes={len(str(short / 's' / 'fc.sock'))}")
        config = make_config(base, short, nydusd, firecracker, p0, initrd, mem_mib=args.mem_mib)
        (base / "config.json").write_text(json.dumps(config, indent=2, sort_keys=True) + "\n")

        # ---- start Runtime server + lease checks ---------------------------
        server = start_server(base, sandbox, memsnap_driver, rt_sock, state_dir,
                              metrics_enabled, "primary")
        pid_roles[server.server_pid] = "runtime"
        ev.check("server_socket_mode_0600",
                 (os.stat(rt_sock).st_mode & 0o777) == 0o600,
                 oct(os.stat(rt_sock).st_mode & 0o777))
        baseline_fds = read_fd_targets(server.server_pid)
        if metrics_enabled:
            sampler = Sampler([str(base), str(short)], server.server_pid,
                              base / "pss-samples.jsonl")
            sampler.start()
        sec_sock = short / "rt-second.sock"
        second = subprocess.run(
            [str(sandbox), "serve", "--socket", str(sec_sock),
             "--state-dir", str(state_dir), "--workers", "2", "--backend", "fc"],
            capture_output=True, text=True, timeout=15)
        second_text = second.stdout + second.stderr
        ev.check("runtime_lease_refuses_second_server",
                 second.returncode != 0 and "writer_lease_held" in second_text,
                 f"rc={second.returncode} out={second_text[-400:]}")
        ev.check("second_server_no_live_socket", not os.path.exists(sec_sock), str(sec_sock))

        # ---- create / start ------------------------------------------------
        _, resp = runtime_request(rt_sock, "driver-create", "sb-driver", 1,
                                  {"kind": "create", "config": config})
        ev.record_op("driver-create", {"kind": "create"}, resp)
        ev.check("create_ok", resp.get("status") == "ok", resp)
        rec = resp.get("receipt", {})
        ev.check("create_receipt",
                 rec.get("kind") == "lifecycle" and rec.get("operation") == "create"
                 and rec.get("state") == "preparing", rec)
        records = read_process_records(state_dir, short / "s")
        ev.check("nydusd_alive_after_create",
                 records.get("nydusd", {}).get("status") == "running"
                 and records.get("nydusd", {}).get("pid")
                 and os.path.exists(f"/proc/{records['nydusd']['pid']}"), records)
        cfg_path = base / "sb" / "nydusd-cfg.json"
        cfg_text = cfg_path.read_text() if cfg_path.exists() else ""
        ev.check("nydusd_config_mode_0600",
                 cfg_path.is_file() and (os.stat(cfg_path).st_mode & 0o777) == 0o600,
                 oct(os.stat(cfg_path).st_mode & 0o777) if cfg_path.exists() else "missing")
        try:
            cfg_doc = json.loads(cfg_text)
        except ValueError:
            cfg_doc = {}
        ev.check("nydusd_config_live_deferred_fields",
                 cfg_doc.get("agentvfs", {}).get("fc_api_sock") == str(short / "s" / "fc.sock")
                 and '"memserve"' not in cfg_text and '"block"' not in cfg_text
                 and '"dax": true' not in cfg_text, cfg_text[:400])

        _, resp = runtime_request(rt_sock, "driver-start", "sb-driver", 1, {"kind": "start"})
        ev.record_op("driver-start", {"kind": "start"}, resp)
        ev.check("start_ok", resp.get("status") == "ok", resp)
        rec = resp.get("receipt", {})
        ev.check("start_receipt",
                 rec.get("kind") == "lifecycle" and rec.get("operation") == "start"
                 and rec.get("state") == "running", rec)
        guest_log = base / "sb" / "guest.log"
        ev.check("guest_ready_marker",
                 guest_log.exists() and "FC1_GUEST_READY" in guest_log.read_text(errors="replace"),
                 str(guest_log))
        records = read_process_records(state_dir, short / "s")
        ev.check("start_process_records",
                 records.get("firecracker", {}).get("status") == "running"
                 and records.get("nydusd", {}).get("status") == "running", records)
        fifo = base / "sb" / "fifo"
        ev.check("fifo_and_fc_socket",
                 fifo.exists() and (os.stat(fifo).st_mode & 0o777) == 0o600
                 and os.path.exists(short / "s" / "fc.sock"),
                 f"fifo={fifo} mode={oct(os.stat(fifo).st_mode & 0o777) if fifo.exists() else 'missing'}")
        scanner = LogScanner(guest_log, from_end=True)
        guest_ping(ev, fifo, scanner)

        # double-writer: second sandbox on same store refused while nydusd owns writer.lock
        second_cfg = make_config(
            base, short, nydusd, firecracker, p0, initrd,
            store=base / "store", cache=base / "cache2",
            sockdir=short / "s2", sandbox_dir=base / "sb2")
        _, resp = runtime_request(rt_sock, "driver-create-second", "sb-second", 1,
                                  {"kind": "create", "config": second_cfg})
        ev.record_op("driver-create-second", {"kind": "create"}, resp)
        ev.check("double_writer_second_sandbox_refused",
                 resp.get("status") == "error"
                 and resp.get("error", {}).get("kind") == "writer_lease_held", resp)

        # initial FS + RAM state
        guest_write(ev, fifo, scanner, "/root-a.txt", "ROOT_A")
        guest_write(ev, fifo, scanner, "/shared.txt", "V1")
        guest_read(ev, fifo, scanner, "/root-a.txt", "ROOT_A")
        guest_read(ev, fifo, scanner, "/shared.txt", "V1")
        ram_bytes = 64 * 1024 * 1024
        root_ram_md5 = guest_rampat(ev, fifo, scanner, "/ram.bin", "ROOTRAM", ram_bytes,
                                    "ram_root_pattern_write")

        # ---- root checkpoint ----------------------------------------------
        ckpt_t0 = now_us()
        _, resp = runtime_request(rt_sock, "driver-ckpt-root", "sb-driver", 1,
                                  {"kind": "checkpoint"})
        root_req_us = now_us() - ckpt_t0
        ev.record_op("driver-ckpt-root", {"kind": "checkpoint"}, resp)
        ev.check("checkpoint_root_ok", resp.get("status") == "ok", resp)
        root = resp.get("receipt", {})
        ev.check("checkpoint_root_receipt",
                 root.get("kind") == "checkpoint" and root.get("state") == "captured_landed"
                 and root.get("watermark") == "published"
                 and root.get("manifest_depth") == 0
                 and root.get("runtime_snapshot_ref") == root.get("manifest")
                 and root.get("runtime_compat") is not None
                 and root.get("lineage_advanced") is True, root)
        root_commit = root.get("commit")
        root_manifest = root.get("manifest")
        root_tree = root.get("tree_root")
        ev.check("checkpoint_root_hash_shape",
                 all(isinstance(x, str) and len(x) == 64 for x in
                     (root_commit, root_manifest, root_tree))
                 and len(set([root_commit, root_manifest, root_tree])) == 3,
                 f"commit={root_commit} manifest={root_manifest} tree={root_tree}")
        compat = root.get("runtime_compat") or {}
        ev.check("checkpoint_root_runtime_compat",
                 compat.get("vmm") == "firecracker"
                 and compat.get("mem_bytes") == args.mem_mib * 1024 * 1024
                 and compat.get("vcpus") == 2
                 and isinstance(compat.get("vmm_version"), str)
                 and compat.get("vmm_version", "").startswith("Firecracker")
                 and "machine" in compat, compat)
        rtm = root.get("timings", {})
        ev.check("checkpoint_root_timings",
                 all(isinstance(rtm.get(f), (int, float)) and rtm[f] > 0 for f in
                     ("quiesce_us", "pause_us", "prepare_fs_us", "dirty_fetch_us",
                      "capture_us", "resume_us", "land_us", "publish_us", "total_us"))
                 and rtm.get("prefault_us", -1) >= 0,
                 rtm)
        glog_ckpt = guest_log.read_text(errors="replace")
        q_syncs = re.findall(r"RBDRAIN_SYNCED seq=(\d+)", glog_ckpt)
        q_acks = re.findall(r"GO_ACK seq=(\d+)", glog_ckpt)
        ev.check("checkpoint_root_quiesce_protocol",
                 any(s != "1" for s in q_syncs)
                 and all(s in q_acks for s in q_syncs)
                 and "RBDRAIN_WATCHDOG" not in glog_ckpt,
                 f"syncs={q_syncs} acks={q_acks}")
        _, sresp = runtime_request(rt_sock, "driver-status-root", "sb-driver", 1,
                                   {"kind": "status"})
        srec = sresp.get("receipt", {})
        ev.check("checkpoint_root_runtime_status",
                 sresp.get("status") == "ok" and srec.get("state") == "running"
                 and srec.get("last_published", {}).get("commit") == root_commit
                 and srec.get("last_published", {}).get("manifest") == root_manifest
                 and srec.get("pending") is None, sresp)
        nstatus = unix_http_json(short / "s" / "api.sock", "GET", "/api/v2/agentvfs/status")
        ev.check("checkpoint_root_nydusd_status",
                 nstatus.get("branch") == "main" and nstatus.get("commit") == root_commit
                 and nstatus.get("head") == root_tree
                 and nstatus.get("runtime_snapshot_ref") == root_manifest
                 and nstatus.get("runtime_compat") == compat, nstatus)
        root_head = check_manifest_head(ev, memsnap, root_manifest, base / "store",
                                        "root", 0, None, root_tree)
        ev.check("checkpoint_root_manifest_dense",
                 root_head.get("version") == 3 and root_head.get("pages") ==
                 (args.mem_mib * 1024 * 1024) // 4096, root_head)
        root_vmstate = base / "sb" / f"vmstate-{root_manifest}.bin"
        ev.check("checkpoint_root_vmstate_file",
                 root_vmstate.is_file() and root_vmstate.stat().st_size > 0, str(root_vmstate))
        ev.check("store_branch_head_root",
                 store_branch_head(store_dump, base / "store") == root_tree,
                 store_branch_head(store_dump, base / "store"))
        labels = compression_labels(base / "store")
        ev.check("compression_label_recorded",
                 bool(labels.get("store_version")) and bool(labels.get("label")), labels)
        ev.log(f"root checkpoint commit={root_commit[:12]} tree={root_tree[:12]} "
               f"manifest={root_manifest[:12]} timings={rtm} labels={labels['label']}")

        # ---- N writes + Diff checkpoint -----------------------------------
        guest_write(ev, fifo, scanner, "/shared.txt", "V2")
        guest_write(ev, fifo, scanner, "/root-a.txt", "ROOT_A_DIRTY")
        for i in range(8):
            guest_write(ev, fifo, scanner, f"/diff-w/w{i}.txt", f"DIFF_W{i}_V1")
        guest_read(ev, fifo, scanner, "/diff-w/w7.txt", "DIFF_W7_V1")
        diff_ram_md5 = guest_rampat(ev, fifo, scanner, "/ram.bin", "DIFFRAM", ram_bytes,
                                    "ram_diff_pattern_write")
        ev.check("ram_patterns_distinct", root_ram_md5 != diff_ram_md5,
                 f"root={root_ram_md5} diff={diff_ram_md5}")
        _, resp = runtime_request(rt_sock, "driver-ckpt-diff", "sb-driver", 1,
                                  {"kind": "checkpoint"})
        ev.record_op("driver-ckpt-diff", {"kind": "checkpoint"}, resp)
        ev.check("checkpoint_diff_ok", resp.get("status") == "ok", resp)
        diff = resp.get("receipt", {})
        ev.check("checkpoint_diff_receipt",
                 diff.get("kind") == "checkpoint" and diff.get("state") == "captured_landed"
                 and diff.get("watermark") == "published"
                 and diff.get("manifest_depth") == 1
                 and diff.get("runtime_snapshot_ref") == diff.get("manifest")
                 and diff.get("lineage_advanced") is True, diff)
        diff_commit = diff.get("commit")
        diff_manifest = diff.get("manifest")
        diff_tree = diff.get("tree_root")
        ev.check("checkpoint_diff_hash_shape",
                 all(isinstance(x, str) and len(x) == 64 for x in
                     (diff_commit, diff_manifest, diff_tree))
                 and diff_commit != root_commit and diff_manifest != root_manifest
                 and diff_tree != root_tree,
                 f"commit={diff_commit} manifest={diff_manifest} tree={diff_tree}")
        dtm = diff.get("timings", {})
        ev.check("checkpoint_diff_timings",
                 all(isinstance(dtm.get(f), (int, float)) and dtm[f] > 0 for f in
                     ("quiesce_us", "pause_us", "prepare_fs_us", "dirty_fetch_us",
                      "prefault_us", "capture_us", "resume_us", "land_us",
                      "publish_us", "total_us")),
                 dtm)
        glog_ckpt = guest_log.read_text(errors="replace")
        d_syncs = re.findall(r"RBDRAIN_SYNCED seq=(\d+)", glog_ckpt)
        d_acks = re.findall(r"GO_ACK seq=(\d+)", glog_ckpt)
        ev.check("checkpoint_diff_quiesce_protocol",
                 len([s for s in d_syncs if s != "1"]) >= 2
                 and all(s in d_acks for s in d_syncs)
                 and "RBDRAIN_WATCHDOG" not in glog_ckpt,
                 f"syncs={d_syncs} acks={d_acks}")
        nstatus = unix_http_json(short / "s" / "api.sock", "GET", "/api/v2/agentvfs/status")
        ev.check("checkpoint_diff_nydusd_status",
                 nstatus.get("branch") == "main" and nstatus.get("commit") == diff_commit
                 and nstatus.get("head") == diff_tree
                 and nstatus.get("runtime_snapshot_ref") == diff_manifest
                 and nstatus.get("runtime_compat") == compat, nstatus)
        diff_head = check_manifest_head(ev, memsnap, diff_manifest, base / "store",
                                        "diff", 1, root_manifest, diff_tree)
        ev.check("checkpoint_diff_sparse_parent",
                 diff_head.get("version") == 4, diff_head)
        ev.check("store_branch_head_diff",
                 store_branch_head(store_dump, base / "store") == diff_tree,
                 store_branch_head(store_dump, base / "store"))

        # ---- drained in-place rollback to Diff ----------------------------
        guest_write(ev, fifo, scanner, "/shared.txt", "V3")
        guest_write(ev, fifo, scanner, "/pre-rb.txt", "PRE_RB")
        records_before_rb = read_process_records(state_dir, short / "s")
        _, resp = runtime_request(rt_sock, "driver-rb-inplace", "sb-driver", 1, {
            "kind": "rollback",
            "target": {"commit": diff_commit, "manifest": diff_manifest, "generation": 1},
            "mode": "inplace",
        })
        ev.record_op("driver-rb-inplace", {"kind": "rollback", "mode": "inplace"}, resp)
        ev.check("rollback_inplace_ok", resp.get("status") == "ok", resp)
        rb = resp.get("receipt", {})
        ev.check("rollback_inplace_receipt",
                 rb.get("kind") == "rollback" and rb.get("state") == "running"
                 and rb.get("mode") == "inplace" and rb.get("target_commit") == diff_commit
                 and rb.get("target_manifest") == diff_manifest
                 and rb.get("generation") == 1
                 and isinstance(rb.get("resume_token"), str) and rb.get("resume_token"),
                 rb)
        rbt = rb.get("timings", {})
        ev.check("rollback_inplace_timings",
                 all(isinstance(rbt.get(f), (int, float)) and rbt[f] > 0 for f in
                     ("drain_us", "fs_us", "resume_us", "total_us")), rbt)
        glog_text = guest_log.read_text(errors="replace")
        ev.check("rollback_inplace_drain_protocol",
                 "RBDRAIN_SYNCED seq=1" in glog_text and "GO_ACK seq=1" in glog_text
                 and "RBDRAIN_WATCHDOG" not in glog_text,
                 glog_text[-500:])
        records_after_rb = read_process_records(state_dir, short / "s")
        ev.check("rollback_inplace_same_processes",
                 records_after_rb.get("firecracker", {}).get("pid")
                 == records_before_rb.get("firecracker", {}).get("pid")
                 and records_after_rb.get("nydusd", {}).get("pid")
                 == records_before_rb.get("nydusd", {}).get("pid"),
                 f"before={records_before_rb} after={records_after_rb}")
        nstatus = unix_http_json(short / "s" / "api.sock", "GET", "/api/v2/agentvfs/status")
        ev.check("rollback_inplace_nydusd_status",
                 nstatus.get("branch") == "main" and nstatus.get("commit") == diff_commit
                 and nstatus.get("head") == diff_tree, nstatus)
        guest_read(ev, fifo, scanner, "/shared.txt", "V2")
        guest_read(ev, fifo, scanner, "/root-a.txt", "ROOT_A_DIRTY")
        guest_read(ev, fifo, scanner, "/diff-w/w0.txt", "DIFF_W0_V1")
        guest_read(ev, fifo, scanner, "/pre-rb.txt", "<missing>")

        # ---- dual-UFFD restore of the root checkpoint ---------------------
        guest_write(ev, fifo, scanner, "/pre-restore.txt", "PRE_RESTORE")
        guest_rampat(ev, fifo, scanner, "/ram.bin", "RESTORERAM", ram_bytes,
                     "ram_pre_restore_pattern_write")
        rec_before_restore = read_process_records(state_dir, short / "s")
        old_fc = rec_before_restore.get("firecracker", {}).get("pid")
        old_ny = rec_before_restore.get("nydusd", {}).get("pid")
        _, resp = runtime_request(rt_sock, "driver-restore-root", "sb-driver", 1, {
            "kind": "restore",
            "target": {"commit": root_commit, "manifest": root_manifest, "generation": 1},
        })
        ev.record_op("driver-restore-root", {"kind": "restore"}, resp)
        ev.check("restore_root_ok", resp.get("status") == "ok", resp)
        rr = resp.get("receipt", {})
        ev.check("restore_root_receipt",
                 rr.get("kind") == "restore" and rr.get("state") == "running"
                 and rr.get("mode") == "restore" and rr.get("target_commit") == root_commit
                 and rr.get("target_manifest") == root_manifest
                 and rr.get("generation") == 1
                 and isinstance(rr.get("resume_token"), str) and rr.get("resume_token"), rr)
        rrt = rr.get("timings", {})
        ev.check("restore_root_timings",
                 all(isinstance(rrt.get(f), (int, float)) and rrt[f] > 0 for f in
                     ("stop_us", "serve_us", "fs_us", "load_us", "resume_us",
                      "total_us")), rrt)
        serve_log = base / "sb" / "serve.log"
        stext = serve_log.read_text(errors="replace") if serve_log.exists() else ""
        ev.check("restore_root_dual_uffd_handshakes",
                 stext.count("firecracker handshake") == 1
                 and stext.count("backend handshake") == 1
                 and stext.find("firecracker handshake") < stext.find("backend handshake"),
                 stext[:800])
        ev.check("restore_root_old_processes_gone",
                 bool(wait_for(lambda: old_fc and old_ny
                               and not os.path.exists(f"/proc/{old_fc}")
                               and not os.path.exists(f"/proc/{old_ny}"), 5.0)),
                 f"old_fc={old_fc} old_ny={old_ny}")
        rec_after_restore = read_process_records(state_dir, short / "s")
        new_fc = rec_after_restore.get("firecracker", {}).get("pid")
        new_ny = rec_after_restore.get("nydusd", {}).get("pid")
        new_serve = rec_after_restore.get("serve", {}).get("pid")
        ev.check("restore_root_new_process_records",
                 rec_after_restore.get("firecracker", {}).get("status") == "running"
                 and rec_after_restore.get("nydusd", {}).get("status") == "running"
                 and rec_after_restore.get("serve", {}).get("status") == "running"
                 and new_fc and new_ny and new_serve
                 and new_fc != old_fc and new_ny != old_ny
                 and all(os.path.exists(f"/proc/{p}") for p in (new_fc, new_ny, new_serve)),
                 rec_after_restore)
        nstatus = unix_http_json(short / "s" / "api.sock", "GET", "/api/v2/agentvfs/status")
        ev.check("restore_root_nydusd_status",
                 nstatus.get("branch") == "main" and nstatus.get("commit") == root_commit
                 and nstatus.get("head") == root_tree
                 and nstatus.get("runtime_snapshot_ref") == root_manifest
                 and nstatus.get("runtime_compat") == compat, nstatus)
        ev.check("restore_root_branch_head",
                 store_branch_head(store_dump, base / "store") == root_tree,
                 store_branch_head(store_dump, base / "store"))
        scanner = LogScanner(guest_log, from_end=True)
        guest_ping(ev, fifo, scanner)
        guest_read(ev, fifo, scanner, "/shared.txt", "V1")
        guest_read(ev, fifo, scanner, "/root-a.txt", "ROOT_A")
        guest_read(ev, fifo, scanner, "/diff-w/w0.txt", "<missing>")
        guest_read(ev, fifo, scanner, "/pre-restore.txt", "<missing>")
        guest_ramcheck(ev, fifo, scanner, "/ram.bin", root_ram_md5, ram_bytes,
                       "restore_root_guest_ram_exact")

        # ---- rollback mode=restore to the sparse Diff ---------------------
        guest_write(ev, fifo, scanner, "/post-restore.txt", "POST_RESTORE")
        guest_rampat(ev, fifo, scanner, "/ram.bin", "POSTRESTORERAM", ram_bytes,
                     "ram_post_restore_pattern_write")
        rec_before_rb2 = rec_after_restore
        old_fc2 = new_fc
        old_ny2 = new_ny
        old_serve2 = new_serve
        _, resp = runtime_request(rt_sock, "driver-rb-restore-diff", "sb-driver", 1, {
            "kind": "rollback",
            "target": {"commit": diff_commit, "manifest": diff_manifest, "generation": 1},
            "mode": "restore",
        })
        ev.record_op("driver-rb-restore-diff", {"kind": "rollback", "mode": "restore"}, resp)
        ev.check("rollback_restore_diff_ok", resp.get("status") == "ok", resp)
        rb2 = resp.get("receipt", {})
        ev.check("rollback_restore_diff_receipt",
                 rb2.get("kind") == "rollback" and rb2.get("state") == "running"
                 and rb2.get("mode") == "restore"
                 and rb2.get("target_commit") == diff_commit
                 and rb2.get("target_manifest") == diff_manifest
                 and rb2.get("generation") == 1
                 and isinstance(rb2.get("resume_token"), str) and rb2.get("resume_token"), rb2)
        rb2t = rb2.get("timings", {})
        ev.check("rollback_restore_diff_timings",
                 all(isinstance(rb2t.get(f), (int, float)) and rb2t[f] > 0 for f in
                     ("stop_us", "serve_us", "fs_us", "load_us", "resume_us",
                      "total_us")), rb2t)
        stext2 = serve_log.read_text(errors="replace") if serve_log.exists() else ""
        ev.check("rollback_restore_diff_dual_uffd_handshakes",
                 stext2.count("firecracker handshake") == 2
                 and stext2.count("backend handshake") == 2
                 and stext2.rfind("firecracker handshake") < stext2.rfind("backend handshake"),
                 stext2[-800:])
        ev.check("rollback_restore_diff_old_processes_gone",
                 bool(wait_for(lambda: all(not os.path.exists(f"/proc/{p}")
                                           for p in (old_fc2, old_ny2, old_serve2)
                                           if p), 5.0)),
                 f"old={old_fc2},{old_ny2},{old_serve2}")
        rec_after_rb2 = read_process_records(state_dir, short / "s")
        ev.check("rollback_restore_diff_process_records",
                 rec_after_rb2.get("firecracker", {}).get("status") == "running"
                 and rec_after_rb2.get("nydusd", {}).get("status") == "running"
                 and rec_after_rb2.get("serve", {}).get("status") == "running"
                 and rec_after_rb2.get("firecracker", {}).get("pid") != old_fc2
                 and rec_after_rb2.get("nydusd", {}).get("pid") != old_ny2,
                 rec_after_rb2)
        nstatus = unix_http_json(short / "s" / "api.sock", "GET", "/api/v2/agentvfs/status")
        ev.check("rollback_restore_diff_nydusd_status",
                 nstatus.get("branch") == "main" and nstatus.get("commit") == diff_commit
                 and nstatus.get("head") == diff_tree
                 and nstatus.get("runtime_snapshot_ref") == diff_manifest
                 and nstatus.get("runtime_compat") == compat, nstatus)
        scanner = LogScanner(guest_log, from_end=True)
        guest_ping(ev, fifo, scanner)
        guest_read(ev, fifo, scanner, "/shared.txt", "V2")
        guest_read(ev, fifo, scanner, "/root-a.txt", "ROOT_A_DIRTY")
        guest_read(ev, fifo, scanner, "/diff-w/w7.txt", "DIFF_W7_V1")
        guest_read(ev, fifo, scanner, "/post-restore.txt", "<missing>")
        guest_read(ev, fifo, scanner, "/root-a.txt", "ROOT_A_DIRTY")
        guest_ramcheck(ev, fifo, scanner, "/ram.bin", diff_ram_md5, ram_bytes,
                       "rollback_restore_diff_guest_ram_exact")

        # ---- stop / cleanup ----------------------------------------------
        run_records = read_process_records(state_dir, short / "s")
        run_fc = run_records.get("firecracker", {}).get("pid")
        run_ny = run_records.get("nydusd", {}).get("pid")
        run_serve = run_records.get("serve", {}).get("pid")
        _, resp = runtime_request(rt_sock, "driver-stop", "sb-driver", 1, {"kind": "stop"})
        ev.record_op("driver-stop", {"kind": "stop"}, resp)
        ev.check("stop_ok",
                 resp.get("status") == "ok"
                 and resp.get("receipt", {}).get("state") == "stopped", resp)
        ev.check("stop_processes_gone",
                 bool(wait_for(lambda: all(not os.path.exists(f"/proc/{p}")
                                           for p in (run_fc, run_ny, run_serve) if p), 5.0)),
                 f"fc={run_fc} nydusd={run_ny} serve={run_serve}")
        leaked = wait_for(lambda: scan_role_processes([str(base), str(short)],
                                                      include_runtime=False) == [], 3.0)
        sandbox_procs = scan_role_processes([str(base), str(short)], include_runtime=False)
        ev.check("stop_no_sandbox_process_leaks", bool(leaked) and not sandbox_procs, sandbox_procs)
        sockets_after_stop = {
            "vhost": os.path.lexists(short / "s" / "vhost.sock"),
            "nydusd_api": os.path.lexists(short / "s" / "api.sock"),
            "fc_api": os.path.lexists(short / "s" / "fc.sock"),
            "serve_front": os.path.lexists(short / "s" / "srv.sock"),
            "serve_backend": os.path.lexists(short / "s" / "srvb.sock"),
            "fifo": os.path.lexists(base / "sb" / "fifo"),
        }
        ev.check("stop_sockets_and_fifo_removed", not any(sockets_after_stop.values()),
                 sockets_after_stop)
        lock_path = base / "store" / "writer.lock"
        lock_free = False
        if lock_path.is_file():
            import fcntl as _fcntl
            with open(lock_path, "r+b") as lock_file:
                try:
                    _fcntl.flock(lock_file.fileno(), _fcntl.LOCK_EX | _fcntl.LOCK_NB)
                    _fcntl.flock(lock_file.fileno(), _fcntl.LOCK_UN)
                    lock_free = True
                except OSError:
                    lock_free = False
        ev.check("stop_writer_lock_free", lock_free, str(lock_path))
        records_stopped = read_process_records(state_dir, short / "s")
        ev.check("stop_process_records_stopped",
                 records_stopped.get("firecracker", {}).get("status") == "stopped"
                 and records_stopped.get("nydusd", {}).get("status") == "stopped", records_stopped)
        fds_after_stop = read_fd_targets(server.server_pid)
        stale_fds = [target for target in fds_after_stop.values()
                     if (target.startswith(str(base)) or target.startswith(str(short)))
                     and not os.path.exists(target)]
        ev.check("stop_no_stale_server_fds", not stale_fds, stale_fds)

        # ---- recover + status burst --------------------------------------
        _, resp = runtime_request(rt_sock, "driver-recover", "sb-driver", 1, {"kind": "recover"})
        ev.record_op("driver-recover", {"kind": "recover"}, resp)
        ev.check("recover_ok", resp.get("status") == "ok", resp)
        recovery = resp.get("receipt", {})
        rec_cps = recovery.get("checkpoints", [])
        rec_by_commit = {cp.get("commit"): cp for cp in rec_cps}
        rec_runtime_ok = (
            rec_by_commit.get(root_commit, {}).get("tree") == root_tree
            and rec_by_commit.get(root_commit, {}).get("manifest") == root_manifest
            and rec_by_commit.get(root_commit, {}).get("manifest_depth") == 0
            and rec_by_commit.get(diff_commit, {}).get("tree") == diff_tree
            and rec_by_commit.get(diff_commit, {}).get("manifest") == diff_manifest
            and rec_by_commit.get(diff_commit, {}).get("manifest_depth") == 1)
        rec_shape_ok = len(rec_cps) >= 2 and all(
            isinstance(cp.get("commit"), str) and len(cp.get("commit")) == 64
            and isinstance(cp.get("tree"), str) and len(cp.get("tree")) == 64
            and (cp.get("runtime_snapshot_ref") is None
                 or cp.get("runtime_snapshot_ref") == cp.get("manifest"))
            for cp in rec_cps)
        ev.check("recover_receipt",
                 recovery.get("kind") == "recovery"
                 and recovery.get("committed_truth") == "cas"
                 and recovery.get("head") == diff_commit
                 and recovery.get("lineage_advanced") is False
                 and recovery.get("fabricated_publication") is False
                 and recovery.get("pending", {}).get("kind") == "none"
                 and recovery.get("orphaned_commits") == []
                 and rec_shape_ok and rec_runtime_ok,
                 recovery)
        _, sresp = runtime_request(rt_sock, "driver-status-recovered", "sb-driver", 1,
                                   {"kind": "status"})
        ev.check("recover_status_stopped",
                 sresp.get("status") == "ok"
                 and sresp.get("receipt", {}).get("state") == "stopped"
                 and sresp.get("receipt", {}).get("last_published", {}).get("commit")
                 == diff_commit, sresp)
        fds_before_burst = read_fd_targets(server.server_pid)
        burst_t0 = now_us()
        for index in range(20):
            _, sresp = runtime_request(rt_sock, f"driver-burst-{index}", "sb-driver", 1,
                                       {"kind": "status"})
            if sresp.get("status") != "ok":
                raise CheckError(f"status burst {index} failed: {sresp}")
        burst_us = now_us() - burst_t0
        fds_after_burst = read_fd_targets(server.server_pid)
        stale_after_burst = [target for target in fds_after_burst.values()
                             if (target.startswith(str(base)) or target.startswith(str(short)))
                             and not os.path.exists(target)]
        ev.check("status_burst_no_fd_growth",
                 len(fds_after_burst) == len(fds_before_burst)
                 and len(fds_after_burst) == len(fds_after_stop),
                 f"before={len(fds_before_burst)} after={len(fds_after_burst)} stop={len(fds_after_stop)}")
        ev.check("status_burst_no_stale_fds", not stale_after_burst, stale_after_burst)

        # ---- graceful shutdown + stale socket takeover/recover ------------
        sampler_tid_roles = {}
        sampler_pid_roles = {}
        if sampler is not None:
            sampler_tid_roles = dict(sampler.tid_roles)
            sampler_pid_roles = dict(sampler.pid_roles)
            sampler_result = sampler.finish()
            sampler = None
        else:
            sampler_result = None
        primary_pid = server.server_pid
        rc1 = stop_server(server)
        ev.check("server_graceful_shutdown", rc1 == 0 and not os.path.exists(rt_sock),
                 f"rc={rc1} socket_exists={os.path.exists(rt_sock)}")
        after_shutdown = wait_for(
            lambda: scan_role_processes([str(base), str(short)], include_runtime=True) == [], 3.0)
        leaked_shutdown = scan_role_processes([str(base), str(short)], include_runtime=True)
        ev.check("shutdown_no_process_leaks", bool(after_shutdown), leaked_shutdown)
        server = None

        stale = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        stale.bind(str(rt_sock))
        stale.close()
        ev.check("stale_socket_file_present", os.path.lexists(rt_sock), str(rt_sock))
        server2 = start_server(base, sandbox, memsnap_driver, rt_sock, state_dir,
                               False, "restart")
        ev.check("stale_socket_takeover", server2.server_pid > 0, f"pid={server2.server_pid}")
        _, sresp = runtime_request(rt_sock, "driver-status-after-restart", "sb-driver", 1,
                                   {"kind": "status"})
        ev.check("restart_status_stopped",
                 sresp.get("status") == "ok"
                 and sresp.get("receipt", {}).get("state") == "stopped"
                 and sresp.get("receipt", {}).get("last_published", {}).get("commit")
                 == diff_commit, sresp)
        _, resp = runtime_request(rt_sock, "driver-recover-after-restart", "sb-driver", 1,
                                  {"kind": "recover"})
        ev.check("restart_recover_ok", resp.get("status") == "ok", resp)
        rr2 = resp.get("receipt", {})
        rr2_cps = rr2.get("checkpoints", [])
        rr2_by_commit = {cp.get("commit"): cp for cp in rr2_cps}
        rr2_runtime_ok = (
            rr2_by_commit.get(root_commit, {}).get("manifest") == root_manifest
            and rr2_by_commit.get(root_commit, {}).get("tree") == root_tree
            and rr2_by_commit.get(diff_commit, {}).get("manifest") == diff_manifest
            and rr2_by_commit.get(diff_commit, {}).get("tree") == diff_tree)
        ev.check("restart_recover_cas_truth",
                 rr2.get("committed_truth") == "cas" and rr2.get("head") == diff_commit
                 and rr2.get("orphaned_commits") == []
                 and len(rr2_cps) >= 2 and rr2_runtime_ok
                 and rr2.get("fabricated_publication") is False, rr2)
        rc2 = stop_server(server2)
        ev.check("restart_server_graceful_shutdown",
                 rc2 == 0 and not os.path.exists(rt_sock),
                 f"rc={rc2} socket_exists={os.path.exists(rt_sock)}")
        server2 = None
        post_procs = scan_role_processes([str(base), str(short)], include_runtime=True)
        ev.check("final_no_process_leaks", not post_procs, post_procs)

        # ---- metrics ------------------------------------------------------
        pss = sampler_result
        store_opens = None
        split_legs = parse_split_legs(split_log) if metrics_enabled else None
        if metrics_enabled:
            trace_roles = dict(sampler_tid_roles)
            trace_roles.update(sampler_pid_roles)
            trace_roles.update(pid_roles)
            store_opens = parse_strace_opens(base / "strace-primary.log",
                                             base / "store", trace_roles)
        ev.check("metrics_pss_available",
                 (not metrics_enabled) or (pss and pss.get("sample_count", 0) > 0),
                 pss if metrics_enabled else "instrumentation off")
        if metrics_enabled:
            roles = (pss or {}).get("role_stats", {})
            ev.check("metrics_pss_roles",
                     all(roles.get(role, {}).get("samples", 0) > 0
                         and roles.get(role, {}).get("pss_peak_bytes", 0) > 0
                         for role in ("runtime", "nydusd", "firecracker", "memsnap")), roles)
            ev.check("metrics_store_opens",
                     store_opens and store_opens.get("total_store_opens", 0) > 0, store_opens)
            has_hash = bool(split_legs) and len(split_legs) >= 2 and all(
                isinstance(leg.get("hash_walk"), (int, float)) and leg["hash_walk"] > 0
                for leg in split_legs[:2])
            ev.check("metrics_split_legs_hash_walk", has_hash,
                     {"split_log": split_log, "legs": split_legs})
        else:
            ev.check("metrics_absent_when_off",
                     pss is None and store_opens is None and split_legs is None,
                     {"pss": pss, "store_opens": store_opens, "split_legs": split_legs})

        summary.update({
            "result": "pass",
            "checks": ev.checks,
            "evidence_dir": str(base),
            "commits": {
                "root_commit": root_commit, "root_manifest": root_manifest,
                "root_tree": root_tree, "diff_commit": diff_commit,
                "diff_manifest": diff_manifest, "diff_tree": diff_tree,
            },
            "timings": {
                "root_checkpoint": rtm, "diff_checkpoint": dtm,
                "rollback_inplace": rbt, "restore_root": rrt,
                "rollback_restore_diff": rb2t,
                "root_wall_us": root_req_us,
                "status_burst_20_us": burst_us,
            },
            "guest": {
                "ram_bytes": ram_bytes,
                "root_ram_md5": root_ram_md5,
                "diff_ram_md5": diff_ram_md5,
                "n_writes": 8,
            },
            "pids": {
                "runtime": primary_pid,
                "root_restore_old": {"firecracker": old_fc, "nydusd": old_ny},
                "root_restore_new": {"firecracker": new_fc, "nydusd": new_ny, "serve": new_serve},
            },
            "compression_labels": labels,
            "manifest_heads": {"root": root_head, "diff": diff_head},
            "leaks": {
                "sandbox_processes_after_stop": sandbox_procs,
                "processes_after_shutdown": leaked_shutdown,
                "processes_after_restart_shutdown": post_procs,
                "sockets_after_stop": sockets_after_stop,
                "runtime_socket_after_shutdown": os.path.exists(rt_sock),
                "stale_server_fds_after_stop": stale_fds,
                "stale_server_fds_after_status_burst": stale_after_burst,
                "server_fd_baseline": len(baseline_fds),
                "server_fd_after_stop": len(fds_after_stop),
                "server_fd_after_status_burst": len(fds_after_burst),
            },
            "metrics": {
                "instrumentation": metrics_enabled,
                "pss": pss if metrics_enabled else None,
                "store_opens": store_opens if metrics_enabled else None,
                "split_legs": split_legs if metrics_enabled else None,
                "compression_labels": labels,
            },
        })
        write_summary(base, summary)
        ev.log("RESULT: PASS")
        return 0
    except Exception as error:  # noqa: BLE001
        ev.log(f"FAIL: {error}")
        summary["result"] = "fail"
        summary["error"] = str(error)
        summary["checks"] = ev.checks
        summary["evidence_dir"] = str(base)
        write_summary(base, summary)
        return 1
    finally:
        if sampler is not None:
            try:
                sampler.finish()
            except Exception:
                pass
        for handle in (server2, server):
            if handle is not None:
                try:
                    stop_server(handle, timeout=5)
                except Exception:
                    try:
                        handle.proc.kill()
                    except Exception:
                        pass
        for proc in scan_role_processes([str(base), str(short)], include_runtime=True):
            try:
                os.kill(proc["pid"], signal.SIGKILL)
            except OSError:
                pass


if __name__ == "__main__":
    sys.exit(main())
PYDRIVER_EOF
  chmod +x "$SAMPLER_DRIVER"
}

write_fault_driver_script() {
  mkdir -p "$TOOLS"
  cat > "$FAULT_DRIVER" <<'PYFAULT_EOF'
#!/usr/bin/env python3
"""Real Runtime Phase 2 fault-matrix driver for gate51.

Covers, over the real agentvfs-sandbox UDS service + real FC/nydusd/memsnap:
  * swap-proof: a real child process with an actually swapped /memfd:guest_mem
    mapping (MADV_PAGEOUT) observed through production
    observe_guest_smaps_swap_proof: clean pre proof, actual nonzero smaps
    Swap, post rejection (NotClean), pre rejection after swap, identity
    mismatch and zero pause_seq rejection. Host-global swap is recorded for
    context only and is never used as a proof.
  * crash-during-capture: SIGKILL Firecracker while the deferred root capture
    child exists -> post-capture SwapProofUnavailable, no root publish, clean
    stop/cleanup.
  * missing-UFFD: nydusd wrapper with LD_PRELOAD blocking /dev/userfaultfd ->
    restore fails loud (UffdRegistrationFailed), no lineage advance, cleanup.
  * restore-abort: hidden vmstate -> pre-stop abort keeps the running
    generation/published truth; retry restores; cleanup.
"""
import argparse
import ctypes
import json
import os
import pathlib
import re
import shutil
import signal
import subprocess
import sys
import threading
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import runtime_phase2_driver as rd


def read_guest_swap(pid):
    total = 0
    blocks = []
    in_guest = False
    had_swap = False
    try:
        text = pathlib.Path(f"/proc/{pid}/smaps").read_text(errors="replace")
    except OSError as exc:
        return None, [f"ERR:{exc}"]
    for line in text.splitlines():
        cols = line.split()
        if len(cols) >= 5 and "-" in cols[0] and cols[0].split("-")[0]:
            if in_guest and not had_swap:
                pass
            in_guest = len(cols) >= 6 and " ".join(cols[5:]) == "/memfd:guest_mem (deleted)"
            if in_guest:
                blocks.append(line)
                had_swap = False
            continue
        if in_guest and cols and cols[0] == "Swap:":
            total += int(cols[1])
            blocks.append(line.strip())
            had_swap = True
    return total, blocks


def global_swap_used_kib():
    try:
        text = pathlib.Path("/proc/meminfo").read_text()
    except OSError:
        return None
    vals = {}
    for line in text.splitlines():
        if line.startswith(("SwapTotal:", "SwapFree:")):
            k, v = line.split(":", 1)
            vals[k] = int(v.split()[0])
    if "SwapTotal" not in vals or "SwapFree" not in vals:
        return None
    return vals["SwapTotal"] - vals["SwapFree"]


def swap_helper(mem_size):
    libc = ctypes.CDLL("libc.so.6", use_errno=True)
    libc.mmap.restype = ctypes.c_void_p
    fd = libc.memfd_create(b"guest_mem", 0)
    if fd < 0:
        raise OSError(ctypes.get_errno(), "memfd_create")
    os.ftruncate(fd, mem_size)
    addr = libc.mmap(None, mem_size, 3, 1, fd, 0)
    if not addr or addr == ctypes.c_void_p(-1).value:
        raise OSError(ctypes.get_errno(), "mmap")
    ctypes.memset(addr, 0x41, mem_size)
    stat = pathlib.Path(f"/proc/{os.getpid()}/stat").read_text().rsplit(")", 1)[1].split()
    start_ticks = int(stat[19])
    print(json.dumps({"pid": os.getpid(), "start_time_ticks": start_ticks,
                      "mem_size": mem_size}), flush=True)
    for raw in sys.stdin:
        cmd = raw.strip()
        if cmd == "swap":
            rc = libc.madvise(ctypes.c_void_p(addr), ctypes.c_size_t(mem_size), 21)
            print(json.dumps({"swapped": True, "rc": rc, "errno": ctypes.get_errno()}),
                  flush=True)
        elif cmd == "exit":
            break


def run_probe(probe, phase, pid, start, mem, seq):
    r = subprocess.run(
        [str(probe), phase, str(pid), str(start), str(mem), str(seq)],
        capture_output=True, text=True, timeout=30)
    out = (r.stdout or "").strip()
    return {"rc": r.returncode, "stdout": out, "stderr": (r.stderr or "").strip()}


def probe_is_ok_clean(res):
    out = res["stdout"]
    return (res["rc"] == 0 and out.startswith("RESULT ok ")
            and "source=GuestSmaps" in out and "used_kib=0" in out
            and "vmas=Some(" in out)


def probe_used_kib(res):
    m = re.search(r"used_kib[=:]\s*(\d+)", res["stdout"])
    return int(m.group(1)) if m else None


def probe_is_rejected(res, phase, not_clean=True):
    out = res["stdout"]
    if res["rc"] not in (0, 1) or not out.startswith("RESULT err "):
        return False
    if "SwapProofUnavailable" not in out or phase not in out:
        return False
    if not_clean:
        return "NotClean" in out and "GuestSmaps" in out and (probe_used_kib(res) or 0) > 0
    return True


def scenario_swapproof(base, probe, ev):
    mem = 64 * 1024 * 1024
    proc = subprocess.Popen(
        [sys.executable, str(pathlib.Path(__file__).resolve()),
         "--scenario", "swap-helper", "--mem-size", str(mem)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    checks = []
    data = {}
    try:
        info = json.loads(proc.stdout.readline())
        pid, start = info["pid"], info["start_time_ticks"]
        before, before_blocks = read_guest_swap(pid)
        ev.check("swap_proof_helper_guest_mapping_present",
                 before is not None and any("/memfd:guest_mem (deleted)" in b for b in before_blocks),
                 before_blocks[:3])
        ev.check("swap_proof_initial_guest_swap_zero", before == 0,
                 {"guest_swap_kib": before})
        pre_clean = run_probe(probe, "PreCapture", pid, start, mem, 1)
        post_clean = run_probe(probe, "PostCapture", pid, start, mem, 1)
        ev.check("swap_proof_pre_clean", probe_is_ok_clean(pre_clean), pre_clean)
        ev.check("swap_proof_post_clean_control", probe_is_ok_clean(post_clean), post_clean)
        proc.stdin.write("swap\n")
        proc.stdin.flush()
        swap_reply = json.loads(proc.stdout.readline())
        ev.check("swap_proof_madvise_pageout_ok",
                 swap_reply.get("rc") == 0, swap_reply)
        after, after_blocks = None, []
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            after, after_blocks = read_guest_swap(pid)
            if after and after > 0:
                break
            time.sleep(0.05)
        ev.check("swap_proof_actual_swap_observed",
                 after is not None and after > 0,
                 {"guest_swap_kib": after, "smaps": after_blocks[:4]})
        post_bad = run_probe(probe, "PostCapture", pid, start, mem, 1)
        ev.check("swap_proof_post_rejected", probe_is_rejected(post_bad, "PostCapture"), post_bad)
        pre_bad = run_probe(probe, "PreCapture", pid, start, mem, 1)
        ev.check("swap_proof_pre_rejected_after_swap",
                 probe_is_rejected(pre_bad, "PreCapture"), pre_bad)
        ident_bad = run_probe(probe, "PreCapture", pid, start + 1, mem, 1)
        ev.check("swap_proof_identity_mismatch_rejected",
                 ident_bad["rc"] == 0 and ident_bad["stdout"].startswith("RESULT err ")
                 and "StartTimeMismatch" in ident_bad["stdout"], ident_bad)
        seq_bad = run_probe(probe, "PreCapture", pid, start, mem, 0)
        ev.check("swap_proof_zero_pause_seq_rejected",
                 seq_bad["rc"] == 0 and seq_bad["stdout"].startswith("RESULT err ")
                 and "InvalidProof" in seq_bad["stdout"], seq_bad)
        data = {
            "checks": checks,
            "pid": pid,
            "start_time_ticks": start,
            "mem_size": mem,
            "guest_swap_kib_before": before,
            "guest_swap_kib_after": after,
            "smaps_after": after_blocks[:8],
            "global_swap_used_kib_context_only": global_swap_used_kib(),
            "proof_source": "guest_smaps",
            "note": "actual swappable /memfd:guest_mem mapping + real kernel MADV_PAGEOUT; production observe_guest_smaps_swap_proof; global swap never used as proof",
        }
        proc.stdin.write("exit\n")
        proc.stdin.flush()
        return data
    finally:
        try:
            proc.stdin.write("exit\n")
            proc.stdin.flush()
        except Exception:
            pass
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()


def find_memsnap_capture(store_needle):
    for entry in os.scandir("/proc"):
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        parts = rd.read_cmdline(pid)
        if not parts:
            continue
        base = os.path.basename(parts[0])
        if base not in ("memsnap", "memsnap-driver"):
            continue
        if (store_needle in parts and "--live" in parts and "--defer-land" in parts):
            return pid
    return None


def scenario_crash_capture(base, args, ev):
    base = base / "crash-capture"
    if base.exists():
        shutil.rmtree(base)
    base.mkdir(parents=True)
    short = pathlib.Path(args.short_root).resolve() / f"crash-{os.getpid()}"
    if short.exists():
        shutil.rmtree(short)
    short.mkdir(parents=True)
    p0 = pathlib.Path(args.p0).resolve()
    initrd = rd.build_initrd(base, p0)
    shutil.copyfile(p0 / "boot.rafs", base / "boot.rafs")
    state_dir = base / "state"
    state_dir.mkdir(parents=True)
    rt_sock = short / "rt.sock"
    config = rd.make_config(base, short, pathlib.Path(args.nydusd),
                            pathlib.Path(args.firecracker), p0, initrd, mem_mib=512)
    (base / "config.json").write_text(json.dumps(config, indent=2, sort_keys=True) + "\n")
    server = None
    try:
        server = rd.start_server(base, pathlib.Path(args.sandbox),
                                 pathlib.Path(args.memsnap_driver),
                                 rt_sock, state_dir, False, "crash")
        _, resp = rd.runtime_request(rt_sock, "f-create", "sb-crash", 1,
                                     {"kind": "create", "config": config})
        ev.check("crash_capture_create_ok", resp.get("status") == "ok", resp)
        _, resp = rd.runtime_request(rt_sock, "f-start", "sb-crash", 1, {"kind": "start"})
        ev.check("crash_capture_start_ok", resp.get("status") == "ok", resp)
        fifo = base / "sb" / "fifo"
        scanner = rd.LogScanner(base / "sb" / "guest.log", from_end=True)
        rd.guest_write(ev, fifo, scanner, "/guard.txt", "GUARD_CONTENT")
        records = rd.read_process_records(state_dir, short / "s")
        fc_pid = records.get("firecracker", {}).get("pid")
        ev.check("crash_capture_fc_pid", bool(fc_pid), records)
        initial_head = rd.store_branch_head(pathlib.Path(args.store_dump), base / "store")
        store_needle = str(base / "store")
        result = {}

        def do_ckpt():
            try:
                _, r = rd.runtime_request(rt_sock, "f-ckpt-crash", "sb-crash", 1,
                                          {"kind": "checkpoint"}, timeout=120)
                result["resp"] = r
            except Exception as exc:  # noqa: BLE001
                result["error"] = f"{type(exc).__name__}: {exc}"

        th = threading.Thread(target=do_ckpt)
        th.start()
        seen = None
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            seen = find_memsnap_capture(store_needle)
            if seen:
                break
            time.sleep(0.002)
        ev.check("crash_capture_memsnap_child_seen", bool(seen), seen)
        try:
            os.kill(fc_pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        th.join(timeout=60)
        ev.check("crash_capture_request_completed", not th.is_alive(), result)
        resp = result.get("resp", {})
        err = resp.get("error", {})
        ev.check("crash_capture_post_proof_rejected",
                 resp.get("status") == "error"
                 and err.get("kind") == "swap_proof_unavailable"
                 and err.get("phase") == "post_capture", resp)
        _, sresp = rd.runtime_request(rt_sock, "f-status-crash", "sb-crash", 1,
                                      {"kind": "status"})
        srec = sresp.get("receipt", {})
        ev.check("crash_capture_status_failed_no_publish",
                 sresp.get("status") == "ok" and srec.get("state") == "failed"
                 and srec.get("last_published") is None
                 and srec.get("pending") is None, sresp)
        vmstates = list((base / "sb").glob("vmstate-*.bin"))
        ev.check("crash_capture_no_vmstate", not vmstates, [str(p) for p in vmstates])
        after_head = rd.store_branch_head(pathlib.Path(args.store_dump), base / "store")
        mem_pack = base / "store" / "mem.pack"
        mem_pack_size = mem_pack.stat().st_size if mem_pack.is_file() else 0
        ev.check("crash_capture_no_root_commit",
                 mem_pack_size <= 8 and not vmstates,
                 f"initial={initial_head} after={after_head} mem_pack_bytes={mem_pack_size}")
        _, stop = rd.runtime_request(rt_sock, "f-stop-crash", "sb-crash", 1, {"kind": "stop"})
        ev.check("crash_capture_stop_ok",
                 stop.get("status") == "ok"
                 and stop.get("receipt", {}).get("state") == "stopped", stop)
        leaked = rd.scan_role_processes([str(base), str(short)], include_runtime=False)
        ev.check("crash_capture_cleanup", not leaked, leaked)
        ev.check("crash_capture_fifo_gone", not (base / "sb" / "fifo").exists())
        return {"base": str(base)}
    finally:
        for proc in rd.scan_role_processes([str(base), str(short)], include_runtime=False):
            try:
                os.kill(proc["pid"], signal.SIGKILL)
            except OSError:
                pass
        if server is not None:
            try:
                rd.stop_server(server, timeout=5)
            except Exception:
                pass


def scenario_missing_uffd(base, args, ev):
    base = base / "missing-uffd"
    if base.exists():
        shutil.rmtree(base)
    base.mkdir(parents=True)
    short = pathlib.Path(args.short_root).resolve() / f"uffd-{os.getpid()}"
    if short.exists():
        shutil.rmtree(short)
    short.mkdir(parents=True)
    p0 = pathlib.Path(args.p0).resolve()
    initrd = rd.build_initrd(base, p0)
    shutil.copyfile(p0 / "boot.rafs", base / "boot.rafs")
    state_dir = base / "state"
    state_dir.mkdir(parents=True)
    rt_sock = short / "rt.sock"
    config = rd.make_config(
        base, short, pathlib.Path(args.nydusd), pathlib.Path(args.firecracker), p0, initrd,
        mem_mib=512, nydusd_binary=pathlib.Path(args.no_uffd_wrapper))
    (base / "config.json").write_text(json.dumps(config, indent=2, sort_keys=True) + "\n")
    server = None
    try:
        server = rd.start_server(base, pathlib.Path(args.sandbox),
                                 pathlib.Path(args.memsnap_driver),
                                 rt_sock, state_dir, False, "uffd")
        _, resp = rd.runtime_request(rt_sock, "u-create", "sb-uffd", 1,
                                     {"kind": "create", "config": config})
        ev.check("missing_uffd_create_ok", resp.get("status") == "ok", resp)
        _, resp = rd.runtime_request(rt_sock, "u-start", "sb-uffd", 1, {"kind": "start"})
        ev.check("missing_uffd_start_ok", resp.get("status") == "ok", resp)
        fifo = base / "sb" / "fifo"
        scanner = rd.LogScanner(base / "sb" / "guest.log", from_end=True)
        rd.guest_write(ev, fifo, scanner, "/keep.txt", "KEEP_UFFD")
        _, resp = rd.runtime_request(rt_sock, "u-ckpt", "sb-uffd", 1, {"kind": "checkpoint"})
        ev.check("missing_uffd_root_checkpoint_ok", resp.get("status") == "ok", resp)
        root = resp.get("receipt", {})
        root_commit = root.get("commit")
        root_manifest = root.get("manifest")
        ev.check("missing_uffd_root_identity",
                 isinstance(root_commit, str) and isinstance(root_manifest, str), root)
        _, resp = rd.runtime_request(rt_sock, "u-restore", "sb-uffd", 1, {
            "kind": "restore",
            "target": {"commit": root_commit, "manifest": root_manifest, "generation": 1},
        }, timeout=120)
        err = resp.get("error", {})
        ev.check("missing_uffd_restore_rejected",
                 resp.get("status") == "error"
                 and err.get("kind") == "uffd_registration_failed", resp)
        _, sresp = rd.runtime_request(rt_sock, "u-status", "sb-uffd", 1, {"kind": "status"})
        srec = sresp.get("receipt", {})
        ev.check("missing_uffd_no_lineage_advance",
                 sresp.get("status") == "ok" and srec.get("state") == "failed"
                 and srec.get("last_published", {}).get("commit") == root_commit
                 and srec.get("pending") is None, sresp)
        leaked = wait_for_cleanup = rd.wait_for(
            lambda: rd.scan_role_processes([str(base), str(short)], include_runtime=False) == [],
            8.0)
        remaining = rd.scan_role_processes([str(base), str(short)], include_runtime=False)
        ev.check("missing_uffd_cleanup", bool(leaked) and not remaining, remaining)
        lock_path = base / "store" / "writer.lock"
        lock_free = False
        if lock_path.is_file():
            import fcntl
            with open(lock_path, "r+b") as fh:
                try:
                    fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                    fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
                    lock_free = True
                except OSError:
                    lock_free = False
        ev.check("missing_uffd_writer_lock_free", lock_free, str(lock_path))
        return {"base": str(base)}
    finally:
        for proc in rd.scan_role_processes([str(base), str(short)], include_runtime=False):
            try:
                os.kill(proc["pid"], signal.SIGKILL)
            except OSError:
                pass
        if server is not None:
            try:
                rd.stop_server(server, timeout=5)
            except Exception:
                pass


def scenario_abort_restore(base, args, ev):
    base = base / "abort-restore"
    if base.exists():
        shutil.rmtree(base)
    base.mkdir(parents=True)
    short = pathlib.Path(args.short_root).resolve() / f"abort-{os.getpid()}"
    if short.exists():
        shutil.rmtree(short)
    short.mkdir(parents=True)
    p0 = pathlib.Path(args.p0).resolve()
    initrd = rd.build_initrd(base, p0)
    shutil.copyfile(p0 / "boot.rafs", base / "boot.rafs")
    state_dir = base / "state"
    state_dir.mkdir(parents=True)
    rt_sock = short / "rt.sock"
    config = rd.make_config(base, short, pathlib.Path(args.nydusd),
                            pathlib.Path(args.firecracker), p0, initrd, mem_mib=512)
    (base / "config.json").write_text(json.dumps(config, indent=2, sort_keys=True) + "\n")
    server = None
    try:
        server = rd.start_server(base, pathlib.Path(args.sandbox),
                                 pathlib.Path(args.memsnap_driver),
                                 rt_sock, state_dir, False, "abort")
        _, resp = rd.runtime_request(rt_sock, "a-create", "sb-abort", 1,
                                     {"kind": "create", "config": config})
        ev.check("abort_restore_create_ok", resp.get("status") == "ok", resp)
        _, resp = rd.runtime_request(rt_sock, "a-start", "sb-abort", 1, {"kind": "start"})
        ev.check("abort_restore_start_ok", resp.get("status") == "ok", resp)
        fifo = base / "sb" / "fifo"
        scanner = rd.LogScanner(base / "sb" / "guest.log", from_end=True)
        rd.guest_write(ev, fifo, scanner, "/keep.txt", "KEEP_V1")
        _, resp = rd.runtime_request(rt_sock, "a-ckpt", "sb-abort", 1, {"kind": "checkpoint"})
        ev.check("abort_restore_root_checkpoint_ok", resp.get("status") == "ok", resp)
        root = resp.get("receipt", {})
        root_commit, root_manifest = root.get("commit"), root.get("manifest")
        rec_before = rd.read_process_records(state_dir, short / "s")
        old_fc = rec_before.get("firecracker", {}).get("pid")
        old_ny = rec_before.get("nydusd", {}).get("pid")
        vmstate = base / "sb" / f"vmstate-{root_manifest}.bin"
        ev.check("abort_restore_vmstate_exists", vmstate.is_file(), str(vmstate))
        backup = vmstate.with_suffix(".bin.hidden")
        vmstate.rename(backup)
        _, resp = rd.runtime_request(rt_sock, "a-restore-abort", "sb-abort", 1, {
            "kind": "restore",
            "target": {"commit": root_commit, "manifest": root_manifest, "generation": 1},
        }, timeout=60)
        err = resp.get("error", {})
        ev.check("abort_restore_prestop_rejected",
                 resp.get("status") == "error" and err.get("kind") == "invalid_request", resp)
        _, sresp = rd.runtime_request(rt_sock, "a-status", "sb-abort", 1, {"kind": "status"})
        srec = sresp.get("receipt", {})
        ev.check("abort_restore_keeps_running",
                 sresp.get("status") == "ok" and srec.get("state") == "running"
                 and srec.get("last_published", {}).get("commit") == root_commit
                 and srec.get("pending") is None, sresp)
        rec_after = rd.read_process_records(state_dir, short / "s")
        ev.check("abort_restore_same_processes",
                 rec_after.get("firecracker", {}).get("pid") == old_fc
                 and rec_after.get("nydusd", {}).get("pid") == old_ny
                 and os.path.exists(f"/proc/{old_fc}") and os.path.exists(f"/proc/{old_ny}"),
                 rec_after)
        rd.guest_ping(ev, fifo, scanner)
        rd.guest_read(ev, fifo, scanner, "/keep.txt", "KEEP_V1")
        vmstate = base / "sb" / f"vmstate-{root_manifest}.bin"
        backup.rename(vmstate)
        _, resp = rd.runtime_request(rt_sock, "a-restore-retry", "sb-abort", 1, {
            "kind": "restore",
            "target": {"commit": root_commit, "manifest": root_manifest, "generation": 1},
        }, timeout=120)
        ev.check("abort_restore_retry_ok", resp.get("status") == "ok", resp)
        rr = resp.get("receipt", {})
        ev.check("abort_restore_retry_receipt",
                 rr.get("kind") == "restore" and rr.get("target_commit") == root_commit, rr)
        scanner = rd.LogScanner(base / "sb" / "guest.log", from_end=True)
        rd.guest_ping(ev, fifo, scanner)
        rd.guest_read(ev, fifo, scanner, "/keep.txt", "KEEP_V1")
        _, stop = rd.runtime_request(rt_sock, "a-stop", "sb-abort", 1, {"kind": "stop"})
        ev.check("abort_restore_stop_ok",
                 stop.get("status") == "ok"
                 and stop.get("receipt", {}).get("state") == "stopped", stop)
        leaked = rd.scan_role_processes([str(base), str(short)], include_runtime=False)
        ev.check("abort_restore_cleanup", not leaked, leaked)
        return {"base": str(base)}
    finally:
        for proc in rd.scan_role_processes([str(base), str(short)], include_runtime=False):
            try:
                os.kill(proc["pid"], signal.SIGKILL)
            except OSError:
                pass
        if server is not None:
            try:
                rd.stop_server(server, timeout=5)
            except Exception:
                pass


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", default="")
    parser.add_argument("--short-root", default="")
    parser.add_argument("--p0", default="")
    parser.add_argument("--nydusd", default="")
    parser.add_argument("--firecracker", default="")
    parser.add_argument("--sandbox", default="")
    parser.add_argument("--memsnap", default="")
    parser.add_argument("--memsnap-driver", default="")
    parser.add_argument("--store-dump", default="")
    parser.add_argument("--probe", default="")
    parser.add_argument("--no-uffd-wrapper", default="")
    parser.add_argument("--no-uffd-lib", default="")
    parser.add_argument("--scenario", default="fault")
    parser.add_argument("--mem-size", type=int, default=64 * 1024 * 1024)
    args = parser.parse_args()

    if args.scenario == "swap-helper":
        swap_helper(args.mem_size)
        return 0
    if not args.base or not args.short_root:
        parser.error("--base and --short-root are required for fault scenarios")

    base = pathlib.Path(args.base).resolve()
    if base.exists():
        shutil.rmtree(base)
    base.mkdir(parents=True)
    pathlib.Path(args.short_root).mkdir(parents=True, exist_ok=True)
    ev = rd.Evidence(base)
    summary = {
        "schema_version": "phase2-runtime-fault-driver-v1",
        "result": "fail",
        "runtime_path": True,
        "base": str(base),
        "checks": [],
    }
    try:
        ev.log("fault: swap-proof actual swapped guest mapping + production observation")
        swap_data = scenario_swapproof(base, pathlib.Path(args.probe).resolve(), ev)
        summary["swap_proof"] = swap_data
        ev.log("fault: crash-during-capture")
        summary["crash_capture"] = scenario_crash_capture(base, args, ev)
        ev.log("fault: missing-UFFD restore")
        summary["missing_uffd"] = scenario_missing_uffd(base, args, ev)
        ev.log("fault: restore-abort keeps running and retry")
        summary["abort_restore"] = scenario_abort_restore(base, args, ev)
        summary["result"] = "pass"
        summary["checks"] = ev.checks
        rd.write_summary(base, summary)
        ev.log("RESULT: PASS")
        return 0
    except Exception as error:  # noqa: BLE001
        ev.log(f"FAIL: {error}")
        summary["result"] = "fail"
        summary["error"] = str(error)
        summary["checks"] = ev.checks
        rd.write_summary(base, summary)
        return 1


if __name__ == "__main__":
    sys.exit(main())
PYFAULT_EOF
  chmod +x "$FAULT_DRIVER"
  write_swap_probe_script
}

write_swap_probe_script() {
  mkdir -p "$TOOLS"
  cat > "$SWAP_PROBE_SRC" <<'RSPROBE_EOF'
use agentvfs::sandbox_runtime::FcProcessIdentity;
use agentvfs::sandbox_runtime::RootProofPhase;
use agentvfs::sandbox_runtime_capture::observe_guest_smaps_swap_proof;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 6 {
        eprintln!("usage: swap-proof-probe <pre|post> <pid> <start_time_ticks> <mem_size> <pause_seq>");
        std::process::exit(2);
    }
    let phase = match args[1].as_str() {
        "pre" | "PreCapture" => RootProofPhase::PreCapture,
        "post" | "PostCapture" => RootProofPhase::PostCapture,
        other => {
            eprintln!("bad phase {other}");
            std::process::exit(2);
        }
    };
    let pid: u32 = args[2].parse().expect("pid");
    let start_time_ticks: u64 = args[3].parse().expect("start");
    let mem_size: u64 = args[4].parse().expect("mem_size");
    let pause_seq: u64 = args[5].parse().expect("pause_seq");
    let identity = FcProcessIdentity {
        pid,
        start_time_ticks,
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos() as u64;
    match observe_guest_smaps_swap_proof(phase, &identity, mem_size, pause_seq, now) {
        Ok(proof) => println!(
            "RESULT ok source={:?} used_kib={} vmas={:?}",
            proof.source, proof.used_kib, proof.vmas
        ),
        Err(error) => println!("RESULT err {error:?}"),
    }
}
RSPROBE_EOF
}

parse_test_counts() { # <log> -> "passed failed ignored"
  awk '
    /^test result: / {
      for (i = 1; i <= NF; i++) {
        if ($i ~ /^[0-9]+$/) {
          if ($(i+1) ~ /^passed/) p += $i;
          if ($(i+1) ~ /^failed/) f += $i;
          if ($(i+1) ~ /^ignored/) ig += $i;
        }
      }
    }
    END { printf "%d %d %d\n", p+0, f+0, ig+0 }
  ' "$1"
}

run_cargo_target_test() { # <stage> <target>
  local stage=$1 target=$2
  local logf="$LOGS/$stage.log"
  log "$stage: cargo test -p agentvfs --test $target --locked"
  local rc=0
  (cd "$ROOT" && cargo test -p agentvfs --test "$target" --locked) >"$logf" 2>&1 || rc=$?
  TEST_RC=$rc
  local counts
  counts=$(parse_test_counts "$logf")
  TEST_PASSED=$(printf '%s\n' "$counts" | awk '{print $1}')
  TEST_FAILED=$(printf '%s\n' "$counts" | awk '{print $2}')
  TEST_IGNORED=$(printf '%s\n' "$counts" | awk '{print $3}')
  sed -n 's/^test \(.*\) \.\.\. ok$/\1/p' "$logf" | sort > "$EVIDENCE/$stage-tests.tsv"
  {
    echo "command=cargo test -p agentvfs --test $target --locked"
    echo "rc=$rc"
    echo "passed=$TEST_PASSED failed=$TEST_FAILED ignored=$TEST_IGNORED"
    grep -E '^test result:|^error: ' "$logf" || true
  } > "$EVIDENCE/$stage-summary.txt"
}

stage_focused() {
  if ! command -v cargo >/dev/null 2>&1; then
    write_status focused BLOCKED 2 "cargo not installed"
    return 0
  fi
  local missing
  missing=$(prereq_missing)
  if [[ -n $missing ]]; then
    write_status focused BLOCKED 2 "missing prerequisite: $missing"
    return 0
  fi
  export_common_env
  rm -rf "$TMP_FC_LIVE" "$TMP_FC_TEST" "$TMP_SERVICE_TEST" "$TMP_CAPTURE_TEST" "$TMP_PROCESS_TEST"
  mkdir -p "$TMP_FC_LIVE" "$TMP_FC_TEST" "$TMP_SERVICE_TEST" "$TMP_CAPTURE_TEST" "$TMP_PROCESS_TEST"
  rm -rf "$FC_LIVE_ROOT" "$FC_TEST_ROOT"
  ln -s "$TMP_FC_LIVE" "$FC_LIVE_ROOT"
  ln -s "$TMP_FC_TEST" "$FC_TEST_ROOT"
  local overall=0 fail_note="" stage target min rc
  local targets=(sandbox_runtime sandbox_runtime_process sandbox_runtime_capture sandbox_runtime_service sandbox_runtime_fc)
  local mins=(40 30 20 48 35)
  : > "$EVIDENCE/focused-tests.tsv"
  table_row() { printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" "$5" "$6" >> "$EVIDENCE/focused-tests.tsv"; }
  for idx in "${!targets[@]}"; do
    target=${targets[$idx]}
    min=${mins[$idx]}
    stage="focused-$target"
    run_cargo_target_test "$stage" "$target"
    rc=$TEST_RC
    table_row "$target" "cargo test -p agentvfs --test $target --locked" "$rc" "$TEST_PASSED" "$TEST_FAILED" "$TEST_IGNORED"
    if [[ $rc -ne 0 || $TEST_FAILED -ne 0 || $TEST_PASSED -lt $min ]]; then
      overall=1
      fail_note="$fail_note $target(rc=$rc,p=$TEST_PASSED,f=$TEST_FAILED,min=$min)"
    fi
  done
  local real_count=0 check_rc=0
  real_count=$(grep -cE '^(real::real_kvm_|live::real_kvm_)' "$EVIDENCE/focused-sandbox_runtime_fc-tests.tsv" 2>/dev/null || true)
  {
    echo "focused_overall_rc=$overall"
    echo "real_kvm_tests=$real_count"
    cat "$EVIDENCE/focused-tests.tsv"
  } > "$EVIDENCE/focused-summary.txt"
  FOCUSED_RC=$overall
  FOCUSED_REAL=$real_count
  FOCUSED_FAIL_NOTE=$fail_note
  if [[ $overall -eq 0 && $real_count -ge 8 ]]; then
    write_status focused PASS 0 "targets=5 real_kvm=$real_count $fail_note"
  else
    write_status focused FAIL 1 "real_kvm=$real_count failures:$fail_note see $LOGS/focused-*.log"
  fi
}

stage_rust() {
  if ! command -v cargo >/dev/null 2>&1; then
    write_status rust BLOCKED 2 "cargo not installed"
    return 0
  fi
  export_common_env
  local logf="$LOGS/rust.log"
  log "rust: cargo test -p agentvfs --locked"
  local rc=0
  (cd "$ROOT" && cargo test -p agentvfs --locked) >"$logf" 2>&1 || rc=$?
  local counts passed failed ignored
  counts=$(parse_test_counts "$logf")
  passed=$(printf '%s\n' "$counts" | awk '{print $1}')
  failed=$(printf '%s\n' "$counts" | awk '{print $2}')
  ignored=$(printf '%s\n' "$counts" | awk '{print $3}')
  local note="passed=$passed failed=$failed ignored=$ignored"
  if [[ $rc -ne 0 ]]; then
    local nf_log="$LOGS/rust-nofailfast.log"
    local nrc=0
    (cd "$ROOT" && cargo test -p agentvfs --locked --no-fail-fast) >"$nf_log" 2>&1 || nrc=$?
    local ncounts npassed nfailed nignored
    ncounts=$(parse_test_counts "$nf_log")
    npassed=$(printf '%s\n' "$ncounts" | awk '{print $1}')
    nfailed=$(printf '%s\n' "$ncounts" | awk '{print $2}')
    nignored=$(printf '%s\n' "$ncounts" | awk '{print $3}')
    note="$note; no-fail-fast: passed=$npassed failed=$nfailed ignored=$nignored rc=$nrc"
    local failed_tests
    failed_tests=$(grep -E '^test .* FAILED$' "$nf_log" | sed 's/^test //;s/ \.\.\. FAILED$//' | paste -sd, -)
    note="$note; failed-tests=${failed_tests:-none}"
  fi
  {
    echo "command=cargo test -p agentvfs --locked"
    echo "rc=$rc"
    echo "$note"
    grep -E '^test result:|^error: ' "$logf" || true
  } > "$EVIDENCE/rust-summary.txt"
  sed -n 's/^test \(.*\) \.\.\. ok$/\1/p' "$logf" | sort > "$EVIDENCE/rust-tests.tsv"
  if [[ $rc -eq 0 && $failed -eq 0 && $passed -ge 1400 ]]; then
    write_status rust PASS 0 "$note"
  else
    write_status rust FAIL "$rc" "$note (see $logf)"
  fi
}

stage_clippy() {
  if ! command -v cargo >/dev/null 2>&1; then
    write_status clippy BLOCKED 2 "cargo not installed"
    return 0
  fi
  local logf="$LOGS/clippy.log"
  local clippy_target=${PHASE2_CLIPPY_TARGET:-$B/target-clippy}
  log "clippy: cargo clippy --workspace --locked -- -D warnings (target=$clippy_target)"
  if [[ ${PHASE2_CLIPPY_CLEAN:-1} == 1 ]]; then
    rm -rf "$clippy_target"
  fi
  local rc=0
  (cd "$ROOT" && CARGO_TARGET_DIR="$clippy_target" \
    cargo clippy --workspace --locked -- -D warnings) >"$logf" 2>&1 || rc=$?
  local warnings diag_warnings errors
  warnings=$(grep -cE '^warning:' "$logf" || true)
  diag_warnings=$(grep -E '^warning: ' "$logf" | grep -vcE '^warning: `' || true)
  errors=$(grep -cE '^error:' "$logf" || true)
  {
    echo "command=CARGO_TARGET_DIR=$clippy_target cargo clippy --workspace --locked -- -D warnings"
    echo "target_dir=$clippy_target"
    echo "clean_target=$([[ ${PHASE2_CLIPPY_CLEAN:-1} == 1 ]] && echo yes || echo no)"
    echo "rc=$rc"
    echo "warning_diagnostics=$diag_warnings"
    echo "warning_lines=$warnings"
    echo "error_lines=$errors"
    grep -E '^warning:|^error:|generated .* warning' "$logf" || true
  } > "$EVIDENCE/clippy-summary.txt"
  if [[ $rc -eq 0 ]]; then
    write_status clippy PASS 0 "warnings=$diag_warnings errors=$errors (clean=$([[ ${PHASE2_CLIPPY_CLEAN:-1} == 1 ]] && echo yes || echo no))"
  else
    write_status clippy FAIL "$rc" "warnings=$diag_warnings errors=$errors (see $logf)"
  fi
}

compile_swap_probe() {
  write_swap_probe_script
  local rlib
  rlib=$(ls -t "$TARGET/$PROFILE/deps"/libagentvfs-*.rlib 2>/dev/null | head -1 || true)
  if [[ -z $rlib || ! -f $rlib ]]; then
    log "swap probe: building agentvfs lib rlib"
    (cd "$ROOT" && cargo build --locked ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"} -p agentvfs --lib) \
      >>"$LOGS/swap-probe-build.log" 2>&1 || return 1
    rlib=$(ls -t "$TARGET/$PROFILE/deps"/libagentvfs-*.rlib 2>/dev/null | head -1 || true)
  fi
  [[ -n $rlib && -f $rlib ]] || return 1
  rm -f "$SWAP_PROBE_BIN"
  if ! rustc --edition=2021 "$SWAP_PROBE_SRC" --extern agentvfs="$rlib" \
       -L dependency="$TARGET/$PROFILE/deps" -o "$SWAP_PROBE_BIN" \
       >>"$LOGS/swap-probe-build.log" 2>&1; then
    return 1
  fi
  chmod 0555 "$SWAP_PROBE_BIN"
  return 0
}

driver_args() { # <base> <short_root> <metrics>
  local base=$1 short_root=$2 metrics=$3
  printf '%s\n' \
    --base "$base" \
    --short-root "$short_root" \
    --p0 "$P0" \
    --nydusd "$(nydusd_bin_path)" \
    --firecracker "$(firecracker_bin_path)" \
    --sandbox "$(sandbox_bin_path)" \
    --memsnap "$(memsnap_bin_path)" \
    --memsnap-driver "$(memsnap_driver_bin_path)" \
    --store-dump "$(store_dump_bin_path)" \
    --metrics "$metrics"
}

verify_driver_summary() { # <summary> <check_out> <metrics_out> <exec_hashes> <bin_dir> <expect_metrics>
  DRIVER_SUMMARY=$1 DRIVER_CHECK=$2 METRICS_OUT=$3 DRIVER_EXEC_HASHES=$4 \
    BIN_DIR=$5 EXPECT_METRICS=$6 python3 - <<'PY'
import hashlib, json, os, pathlib
summary_path = pathlib.Path(os.environ["DRIVER_SUMMARY"])
check_path = pathlib.Path(os.environ["DRIVER_CHECK"])
metrics_path = pathlib.Path(os.environ["METRICS_OUT"])
expect_metrics = os.environ.get("EXPECT_METRICS", "1") == "1"
errors = []
doc = {}
if not summary_path.is_file():
    errors.append("driver summary missing")
else:
    try:
        doc = json.loads(summary_path.read_text())
    except Exception as exc:
        errors.append(f"driver summary unreadable: {exc}")
if doc:
    if doc.get("result") != "pass":
        errors.append(f"driver result={doc.get('result')} error={doc.get('error')}")
    checks = doc.get("checks", [])
    if not checks or not all(c.get("ok") is True for c in checks):
        bad = [c for c in checks if c.get("ok") is not True]
        errors.append(f"driver checks failed/missing: {bad[:5]}")
    checks_by_name = {c.get("name"): c.get("ok") for c in checks}
    required_checks = [
        "socket_paths_fit_sun_len", "server_socket_mode_0600",
        "runtime_lease_refuses_second_server", "second_server_no_live_socket",
        "create_ok", "create_receipt", "nydusd_alive_after_create",
        "nydusd_config_mode_0600", "nydusd_config_live_deferred_fields",
        "start_ok", "start_receipt", "guest_ready_marker", "start_process_records",
        "fifo_and_fc_socket", "guest_ping", "double_writer_second_sandbox_refused",
        "ram_root_pattern_write", "ram_diff_pattern_write", "ram_patterns_distinct",
        "compression_label_recorded",
        "checkpoint_root_ok", "checkpoint_root_receipt", "checkpoint_root_hash_shape",
        "checkpoint_root_runtime_compat", "checkpoint_root_timings",
        "checkpoint_root_quiesce_protocol",
        "checkpoint_root_runtime_status", "checkpoint_root_nydusd_status",
        "manifest_head_root_ok", "manifest_head_root_depth", "manifest_head_root_parent",
        "manifest_head_root_fs_root", "manifest_head_root_pages",
        "checkpoint_root_manifest_dense", "checkpoint_root_vmstate_file",
        "store_branch_head_root",
        "checkpoint_diff_ok", "checkpoint_diff_receipt", "checkpoint_diff_hash_shape",
        "checkpoint_diff_timings", "checkpoint_diff_quiesce_protocol",
        "checkpoint_diff_nydusd_status",
        "manifest_head_diff_ok", "manifest_head_diff_depth", "manifest_head_diff_parent",
        "manifest_head_diff_fs_root", "manifest_head_diff_pages",
        "checkpoint_diff_sparse_parent", "store_branch_head_diff",
        "rollback_inplace_ok", "rollback_inplace_receipt", "rollback_inplace_timings",
        "rollback_inplace_drain_protocol", "rollback_inplace_same_processes",
        "rollback_inplace_nydusd_status",
        "restore_root_ok", "restore_root_receipt", "restore_root_timings",
        "restore_root_dual_uffd_handshakes", "restore_root_old_processes_gone",
        "restore_root_new_process_records", "restore_root_nydusd_status",
        "restore_root_branch_head", "restore_root_guest_ram_exact",
        "rollback_restore_diff_ok", "rollback_restore_diff_receipt",
        "rollback_restore_diff_timings", "rollback_restore_diff_dual_uffd_handshakes",
        "rollback_restore_diff_old_processes_gone", "rollback_restore_diff_process_records",
        "rollback_restore_diff_nydusd_status", "rollback_restore_diff_guest_ram_exact",
        "stop_ok", "stop_processes_gone", "stop_no_sandbox_process_leaks",
        "stop_sockets_and_fifo_removed", "stop_writer_lock_free",
        "stop_process_records_stopped", "stop_no_stale_server_fds",
        "recover_ok", "recover_receipt", "recover_status_stopped",
        "status_burst_no_fd_growth", "status_burst_no_stale_fds",
        "server_graceful_shutdown", "shutdown_no_process_leaks",
        "stale_socket_takeover", "restart_status_stopped", "restart_recover_ok",
        "restart_recover_cas_truth", "restart_server_graceful_shutdown",
        "final_no_process_leaks",
        "metrics_pss_available",
    ]
    if expect_metrics:
        required_checks += ["metrics_pss_roles", "metrics_store_opens",
                            "metrics_split_legs_hash_walk"]
    else:
        required_checks += ["metrics_absent_when_off"]
    missing_checks = [name for name in required_checks if checks_by_name.get(name) is not True]
    if missing_checks:
        errors.append(f"driver missing required checks: {missing_checks}")
    timings = doc.get("timings", {})
    for name in ("root_checkpoint", "diff_checkpoint", "rollback_inplace",
                 "restore_root", "rollback_restore_diff"):
        tm = timings.get(name, {})
        if not isinstance(tm, dict) or not tm:
            errors.append(f"timing block {name} missing")
            continue
        for f in ("total_us",):
            if not isinstance(tm.get(f), (int, float)) or tm.get(f, 0) <= 0:
                errors.append(f"{name}.{f} missing/non-positive: {tm.get(f)}")
    leaks = doc.get("leaks", {})
    if leaks.get("sandbox_processes_after_stop") or leaks.get("processes_after_shutdown") \
       or leaks.get("processes_after_restart_shutdown"):
        errors.append(f"driver leaked processes: {leaks}")
    if any(leaks.get("sockets_after_stop", {}).values()) or leaks.get("runtime_socket_after_shutdown"):
        errors.append(f"driver leaked sockets: {leaks}")
    if leaks.get("stale_server_fds_after_stop") or leaks.get("stale_server_fds_after_status_burst"):
        errors.append(f"driver stale server fds: {leaks}")
    guest = doc.get("guest", {})
    if guest.get("n_writes") != 8 or not guest.get("root_ram_md5") \
       or guest.get("root_ram_md5") == guest.get("diff_ram_md5"):
        errors.append(f"guest RAM/N-write identity missing: {guest}")
    labels = doc.get("compression_labels", {})
    if not labels.get("store_version") or not labels.get("label") or not labels.get("p162_caveat"):
        errors.append(f"compression labels/caveat missing: {labels}")
    metrics = doc.get("metrics", {})
    if metrics.get("instrumentation") is not expect_metrics:
        errors.append(f"instrumentation {metrics.get('instrumentation')} != {expect_metrics}")
    pss = metrics.get("pss")
    store_opens = metrics.get("store_opens")
    split_legs = metrics.get("split_legs")
    if expect_metrics:
        if not pss or pss.get("sample_count", 0) <= 0:
            errors.append(f"PSS metrics missing: {pss}")
        if pss:
            roles = pss.get("role_stats", {})
            for role in ("runtime", "nydusd", "firecracker", "memsnap"):
                if roles.get(role, {}).get("samples", 0) <= 0 or \
                        roles.get(role, {}).get("pss_peak_bytes", 0) <= 0:
                    errors.append(f"PSS role {role} not observed: {roles.get(role)}")
        if not store_opens or store_opens.get("total_store_opens", 0) <= 0:
            errors.append(f"store-open metrics missing: {store_opens}")
        if not split_legs or len(split_legs) < 2:
            errors.append(f"split-leg hash_walk legs missing (<2): {split_legs}")
        else:
            for leg in split_legs[:2]:
                if not isinstance(leg.get("hash_walk"), (int, float)) or leg.get("hash_walk") <= 0:
                    errors.append(f"split-leg hash_walk non-positive: {leg}")
    else:
        if pss is not None or store_opens is not None or split_legs is not None:
            errors.append("instrumentation-off run emitted pss/store_opens/split_legs")
    def sha256_file(path):
        h = hashlib.sha256()
        with open(path, "rb") as handle:
            for chunk in iter(lambda: handle.read(1 << 20), b""):
                h.update(chunk)
        return h.hexdigest()
    bin_dir = pathlib.Path(os.environ.get("BIN_DIR", "")).resolve()
    exec_hashes = {}
    exec_path = pathlib.Path(os.environ.get("DRIVER_EXEC_HASHES", ""))
    if not exec_path.is_file():
        errors.append(f"driver exec hash file missing: {exec_path}")
    else:
        for line in exec_path.read_text().splitlines():
            parts = line.strip().split(None, 1)
            if len(parts) == 2:
                exec_hashes[parts[1].strip()] = parts[0]
    binary_hashes = doc.get("binary_hashes")
    if not isinstance(binary_hashes, dict) or not binary_hashes:
        errors.append("driver summary binary_hashes missing")
    else:
        for label, info in sorted(binary_hashes.items()):
            if not isinstance(info, dict) or not info.get("path") or not info.get("sha256"):
                errors.append(f"driver binary hash entry malformed: {label}: {info}")
                continue
            bpath = pathlib.Path(info["path"]).resolve()
            digest = info["sha256"]
            if not str(bpath).startswith(str(bin_dir) + "/"):
                errors.append(f"driver binary {label} not under immutable bin dir: {bpath}")
            if not bpath.is_file():
                errors.append(f"driver binary {label} missing: {bpath}")
                continue
            current = sha256_file(bpath)
            if current != digest:
                errors.append(f"driver binary {label} hash mismatch: recorded={digest[:12]} current={current[:12]}")
            if exec_hashes.get(str(pathlib.Path(info["path"]))) != digest:
                errors.append(f"driver binary {label} not matched by exec hash file: {info['path']}")
    hashes = [leg.get("hash_walk") for leg in (split_legs or []) if isinstance(leg.get("hash_walk"), (int, float))]
    # split leg chronological grouping: capture 1 root, capture 2 diff
    root_hash = hashes[0] if len(hashes) >= 1 else None
    diff_hash = hashes[1] if len(hashes) >= 2 else None
    metrics_doc = {
        "schema_version": "phase2-runtime-metrics-v1",
        "runtime_path_evidence": True,
        "source": "evidence/runtime-phase2-driver.json",
        "timings": timings,
        "split_legs": split_legs,
        "split_legs_unit": "ms",
        "hash_walk_ms": {"root": root_hash, "diff": diff_hash},
        "pss": pss,
        "store_opens": store_opens,
        "compression_labels": labels,
        "leak_counts": {
            "processes_after_stop": len(leaks.get("sandbox_processes_after_stop", [])),
            "processes_after_shutdown": len(leaks.get("processes_after_shutdown", [])),
            "processes_after_restart_shutdown": len(leaks.get("processes_after_restart_shutdown", [])),
            "sockets_after_stop": sum(1 for v in leaks.get("sockets_after_stop", {}).values() if v),
            "runtime_socket_after_shutdown": bool(leaks.get("runtime_socket_after_shutdown")),
            "stale_server_fds_after_stop": len(leaks.get("stale_server_fds_after_stop", [])),
            "stale_server_fds_after_status_burst": len(leaks.get("stale_server_fds_after_status_burst", [])),
            "server_fd_baseline": leaks.get("server_fd_baseline"),
            "server_fd_after_stop": leaks.get("server_fd_after_stop"),
            "server_fd_after_status_burst": leaks.get("server_fd_after_status_burst"),
        },
        "no_improvement_claim": True,
        "notes": [
            "Timings are Runtime receipts and wall from the real live_deferred driver (debug profile default).",
            "PSS is sampled externally at 50 ms by role; store opens are counted from strace openat/openat2/open/execve.",
            "Split legs (map_guest_mem/present_set/hash_walk/assemble/commit) come from the immutable memsnap instrumentation shim via PHASE2_SPLIT_TIMING_LOG; it only injects AGENTVFS_SPLIT_TIMING_LOG when the wrapper env is set. Leg values and hash_walk_ms are milliseconds (the producer logs elapsed * 1e3).",
            "Compression labels are recorded; the p162 uncompressed RefCache dedup result is not extrapolated to compressed stores.",
            "Measurements only; no performance improvement is claimed.",
        ],
    }
    metrics_path.write_text(json.dumps(metrics_doc, indent=2, sort_keys=True) + "\n")
check_doc = {
    "ok": not errors,
    "errors": errors,
    "summary": str(summary_path),
    "metrics": str(metrics_path),
    "state": "pass" if not errors else "fail",
}
check_path.write_text(json.dumps(check_doc, indent=2, sort_keys=True) + "\n")
print(json.dumps({"driver_ok": not errors, "errors": errors}, indent=2))
raise SystemExit(0 if not errors else 1)
PY
}

stage_driver() {
  local missing
  missing=$(prereq_missing)
  if [[ -n $missing ]]; then
    write_status driver BLOCKED 2 "missing prerequisite: $missing"
    return 0
  fi
  if ! ensure_binaries; then
    write_status driver FAIL 1 "runtime binary auto-build failed; see $LOGS/build-auto.log"
    return 1
  fi
  write_driver_script
  local base="$OUT/driver"
  rm -rf "$base" "$TMP/drv-short"
  mkdir -p "$base" "$TMP/drv-short"
  log "driver: real Runtime live_deferred root/Diff/restore/rollback driver with metrics"
  if ! record_exec_hashes "$EVIDENCE/driver-exec-hashes.txt"; then
    write_status driver FAIL 1 "exec hash recording failed"
    return 1
  fi
  local rc=0 split_log="$base/split-legs.log"
  local -a dargs
  mapfile -t dargs < <(driver_args "$base" "$TMP/drv-short" 1)
  (cd "$ROOT" && PHASE2_SPLIT_TIMING_LOG="$split_log" python3 "$SAMPLER_DRIVER" "${dargs[@]}") \
    >"$LOGS/driver.log" 2>&1 || rc=$?
  if [[ -f $base/summary.json ]]; then
    cp "$base/summary.json" "$EVIDENCE/runtime-phase2-driver.json"
  fi
  local vrc=0
  verify_driver_summary "$EVIDENCE/runtime-phase2-driver.json" \
    "$EVIDENCE/driver-check.json" "$EVIDENCE/phase2-metrics.json" \
    "$EVIDENCE/driver-exec-hashes.txt" "$TOOLS_BIN" 1 >"$LOGS/driver-verify.log" 2>&1 || vrc=$?
  if [[ $rc -eq 0 && $vrc -eq 0 ]]; then
    write_status driver PASS 0 "result=pass metrics=$EVIDENCE/phase2-metrics.json exec_hashes=$EVIDENCE/driver-exec-hashes.txt evidence=$EVIDENCE/runtime-phase2-driver.json"
  else
    local fail_rc=$rc
    if [[ $fail_rc -eq 0 && $vrc -ne 0 ]]; then fail_rc=$vrc; fi
    write_status driver FAIL "$fail_rc" "driver_rc=$rc verify_rc=$vrc see $LOGS/driver.log $LOGS/driver-verify.log"
  fi
}

stage_fault() {
  local missing
  missing=$(prereq_missing)
  if [[ -n $missing ]]; then
    write_status fault BLOCKED 2 "missing prerequisite: $missing"
    return 0
  fi
  if ! ensure_binaries; then
    write_status fault FAIL 1 "runtime binary auto-build failed; see $LOGS/build-auto.log"
    return 1
  fi
  if ! compile_swap_probe; then
    write_status fault FAIL 1 "swap-proof production probe compile failed; see $LOGS/swap-probe-build.log"
    return 1
  fi
  write_fault_driver_script
  local base="$OUT/fault"
  rm -rf "$base" "$TMP/fault-short"
  mkdir -p "$base" "$TMP/fault-short"
  log "fault: real swap proof + crash-during-capture + missing-UFFD + restore-abort matrix"
  if ! record_exec_hashes "$EVIDENCE/fault-exec-hashes.txt" \
      "$SWAP_PROBE_BIN" "$(no_uffd_wrapper_path)" "$(no_uffd_lib_path)"; then
    write_status fault FAIL 1 "fault exec hash recording failed"
    return 1
  fi
  local rc=0
  (cd "$ROOT" && python3 "$FAULT_DRIVER" \
    --base "$base" --short-root "$TMP/fault-short" \
    --p0 "$P0" --nydusd "$(nydusd_bin_path)" \
    --firecracker "$(firecracker_bin_path)" --sandbox "$(sandbox_bin_path)" \
    --memsnap "$(memsnap_bin_path)" --memsnap-driver "$(memsnap_driver_bin_path)" \
    --store-dump "$(store_dump_bin_path)" --probe "$SWAP_PROBE_BIN" \
    --no-uffd-wrapper "$(no_uffd_wrapper_path)" --no-uffd-lib "$(no_uffd_lib_path)" \
    --scenario fault) >"$LOGS/fault.log" 2>&1 || rc=$?
  if [[ -f $base/summary.json ]]; then
    cp "$base/summary.json" "$EVIDENCE/runtime-phase2-fault.json"
  fi
  local vrc=0
  FAULT_SUMMARY="$EVIDENCE/runtime-phase2-fault.json" \
    FAULT_CHECK="$EVIDENCE/fault-check.json" \
    FAULT_SWAP="$EVIDENCE/swapproof.json" python3 - <<'PY' || vrc=$?
import json, os, pathlib
p = pathlib.Path(os.environ["FAULT_SUMMARY"])
out = pathlib.Path(os.environ["FAULT_CHECK"])
errors = []
doc = {}
if not p.is_file():
    errors.append("fault summary missing")
else:
    try:
        doc = json.loads(p.read_text())
    except Exception as exc:
        errors.append(f"fault summary unreadable: {exc}")
if doc:
    if doc.get("result") != "pass":
        errors.append(f"fault result={doc.get('result')} error={doc.get('error')}")
    checks = doc.get("checks", [])
    if not checks or not all(c.get("ok") is True for c in checks):
        bad = [c for c in checks if c.get("ok") is not True]
        errors.append(f"fault checks failed/missing: {bad[:5]}")
    by = {c.get("name"): c.get("ok") for c in checks}
    required = [
        "swap_proof_helper_guest_mapping_present",
        "swap_proof_initial_guest_swap_zero",
        "swap_proof_pre_clean",
        "swap_proof_post_clean_control",
        "swap_proof_madvise_pageout_ok",
        "swap_proof_actual_swap_observed",
        "swap_proof_post_rejected",
        "swap_proof_pre_rejected_after_swap",
        "swap_proof_identity_mismatch_rejected",
        "swap_proof_zero_pause_seq_rejected",
        "crash_capture_create_ok", "crash_capture_start_ok",
        "crash_capture_memsnap_child_seen", "crash_capture_request_completed",
        "crash_capture_post_proof_rejected",
        "crash_capture_status_failed_no_publish", "crash_capture_no_vmstate",
        "crash_capture_no_root_commit", "crash_capture_stop_ok",
        "crash_capture_cleanup", "crash_capture_fifo_gone",
        "missing_uffd_create_ok", "missing_uffd_start_ok",
        "missing_uffd_root_checkpoint_ok", "missing_uffd_root_identity",
        "missing_uffd_restore_rejected", "missing_uffd_no_lineage_advance",
        "missing_uffd_cleanup", "missing_uffd_writer_lock_free",
        "abort_restore_create_ok", "abort_restore_start_ok",
        "abort_restore_root_checkpoint_ok", "abort_restore_vmstate_exists",
        "abort_restore_prestop_rejected", "abort_restore_keeps_running",
        "abort_restore_same_processes", "abort_restore_retry_ok",
        "abort_restore_retry_receipt", "abort_restore_stop_ok",
        "abort_restore_cleanup",
    ]
    missing = [name for name in required if by.get(name) is not True]
    if missing:
        errors.append(f"fault missing required checks: {missing}")
    sp = doc.get("swap_proof", {})
    if not isinstance(sp.get("guest_swap_kib_after"), int) or sp.get("guest_swap_kib_after", 0) <= 0:
        errors.append(f"swap_proof actual guest swap not observed: {sp}")
    if sp.get("guest_swap_kib_before") != 0:
        errors.append(f"swap_proof initial guest swap not zero: {sp}")
    if sp.get("proof_source") != "guest_smaps":
        errors.append(f"swap_proof source invalid: {sp}")
    if sp:
        swap_out = pathlib.Path(os.environ["FAULT_SWAP"])
        swap_out.write_text(json.dumps(sp, indent=2, sort_keys=True) + "\n")
result = {"ok": not errors, "errors": errors, "state": "pass" if not errors else "fail"}
out.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
print(json.dumps(result, indent=2))
raise SystemExit(0 if not errors else 1)
PY
  if [[ $rc -eq 0 && $vrc -eq 0 ]]; then
    write_status fault PASS 0 "result=pass swap_proof=actual_guest_smaps crash_capture=post_proof_rejected missing_uffd=uffd_registration_failed abort_restore=retry_ok evidence=$EVIDENCE/runtime-phase2-fault.json"
  else
    local fail_rc=$rc
    if [[ $fail_rc -eq 0 && $vrc -ne 0 ]]; then fail_rc=$vrc; fi
    write_status fault FAIL "$fail_rc" "fault_rc=$rc verify_rc=$vrc see $LOGS/fault.log"
  fi
}

stage_gate14() {
  local missing
  missing=$(prereq_missing)
  if [[ -n $missing ]]; then
    write_status gate14 BLOCKED 2 "missing prerequisite: $missing"
    return 0
  fi
  if ! ensure_binaries; then
    write_status gate14 FAIL 1 "runtime binary auto-build failed; see $LOGS/build-auto.log"
    return 1
  fi
  if ! prepare_gate14_fixture; then
    write_status gate14 BLOCKED 2 "missing runtime gate14 fixture source ($FC_FIXTURE_SRC/p162__mem/rootfs)"
    return 0
  fi
  if [[ ! -f $FROZEN/$GATE14_INSTANCE.steps.jsonl ]]; then
    write_status gate14 BLOCKED 2 "missing frozen trajectory $FROZEN/$GATE14_INSTANCE.steps.jsonl"
    return 0
  fi
  local logf="$LOGS/gate14.log"
  local gdir="$OUT/gate14"
  rm -rf "$gdir" "$TMP/rt"
  mkdir -p "$gdir" "$TMP/rt"
  if ! record_exec_hashes "$EVIDENCE/gate14-exec-hashes.txt"; then
    write_status gate14 FAIL 1 "gate14 exec hash recording failed"
    return 1
  fi
  local g14_root="$ROOT"
  local g14_script="$ROOT/scripts/gate14-agent-state-matrix.sh"
  local shadow="$gdir/shadow-repo"
  rm -rf "$shadow"
  mkdir -p "$shadow/scripts" "$shadow/benchmarks/agent-state" \
           "$shadow/benchmarks/trajectory-gen/frozen"
  cp "$ROOT/scripts/gate14-agent-state-matrix.sh" "$shadow/scripts/gate14-agent-state-matrix.sh"
  local entry base
  for entry in "$ROOT/benchmarks/agent-state"/*; do
    base=$(basename "$entry")
    [[ $base == "__pycache__" || $base == harness.py ]] && continue
    ln -s "$entry" "$shadow/benchmarks/agent-state/$base"
  done
  cp "$ROOT/benchmarks/agent-state/harness.py" "$shadow/benchmarks/agent-state/harness.py"
  for entry in "$ROOT/benchmarks/trajectory-gen/frozen"/*; do
    base=$(basename "$entry")
    ln -s "$entry" "$shadow/benchmarks/trajectory-gen/frozen/$base"
  done
  ln -s "$FROZEN/$GATE14_INSTANCE.steps.jsonl" \
    "$shadow/benchmarks/trajectory-gen/frozen/$GATE14_INSTANCE.steps.jsonl"
  g14_root="$shadow"
  g14_script="$shadow/scripts/gate14-agent-state-matrix.sh"
  log "gate14: Runtime adapter (AGENTSTATE_RUNTIME_ADAPTER=1) $GATE14_INSTANCE linear,reset runs=${PHASE2_GATE14_RUNS:-1}"
  local rc=0
  (
    cd "$g14_root" || exit 1
    export AGENTSTATE_RUNTIME_ADAPTER=1
    export AGENTVFS_RUNTIME_SANDBOX_BIN="$(sandbox_bin_path)"
    export AGENTVFS_RUNTIME_NYDUSD_BIN="$(nydusd_bin_path)"
    export AGENTVFS_RUNTIME_MEMSNAP_BIN="$(memsnap_bin_path)"
    export AGENTVFS_RUNTIME_FC_BIN="$(firecracker_bin_path)"
    export AGENTVFS_RUNTIME_FC_FIXTURE="$RUNTIME_FIXTURE"
    export AGENTVFS_RUNTIME_FC_KERNEL="$RUNTIME_FIXTURE/vmlinuz"
    export AGENTVFS_RUNTIME_FC_INITRD="$RUNTIME_FIXTURE/irfs.cpio.gz"
    export AGENTVFS_RUNTIME_SANDBOX_BASE="$TMP/rt"
    export AGENTVFS_FC_DAX=0
    export AGENTVFS_FC_DAX_SHARED_CACHE=0
    export CARGO_TARGET_DIR="$TARGET" TMPDIR="$TMP"
    export PYTHONDONTWRITEBYTECODE=1
    OUT="$gdir" GATE14_SKIP_REGRESSION=1 GATE14_RUNS="${PHASE2_GATE14_RUNS:-1}" \
      GATE14_VERIF=0 GATE14_INSTANCES="$GATE14_INSTANCE" \
      GATE14_ARMS=agentvfs-fc GATE14_SHAPES=linear,reset \
      bash "$g14_script"
  ) >"$logf" 2>&1 || rc=$?
  local vrc=0
  G14_DIR="$gdir" G14_INSTANCE="$GATE14_INSTANCE" \
    G14_CHECK="$EVIDENCE/gate14-check.json" \
    G14_RUNS="${PHASE2_GATE14_RUNS:-1}" python3 - <<'PY' || vrc=$?
import csv, json, os, pathlib, re
gdir = pathlib.Path(os.environ["G14_DIR"])
inst = os.environ["G14_INSTANCE"]
runs = int(os.environ.get("G14_RUNS", "1"))
errors = []
cells = {}
for run in range(1, runs + 1):
    tag = f"run{run}"
    for shape in ("linear", "reset"):
        cell = gdir / tag / f"{inst}.agentvfs-fc.{shape}"
        if not cell.is_dir():
            errors.append(f"missing cell {tag}/{shape}: {cell}")
            continue
        perop = cell / "perop.csv"
        if not perop.is_file():
            errors.append(f"{tag}/{shape}: perop.csv missing")
            continue
        raw = perop.read_text().splitlines()
        expected_header = "baseline,instance,shape,seq,verb,latency_us,store_bytes_delta,rss_bytes_delta,status"
        if not raw or raw[0] != expected_header:
            errors.append(f"{tag}/{shape}: perop.csv header mismatch: {raw[:1]}")
        rows = list(csv.DictReader(open(perop)))
        bad = [r for r in rows if r.get("status") != "ok"]
        if bad:
            errors.append(f"{tag}/{shape}: {len(bad)} non-ok perop rows: {bad[:2]}")
        if any(r.get("baseline") != "agentvfs-fc" for r in rows):
            errors.append(f"{tag}/{shape}: baseline column mismatch")
        for r in rows:
            try:
                if int(r["latency_us"]) <= 0:
                    errors.append(f"{tag}/{shape}: non-positive latency row {r}")
            except Exception:
                errors.append(f"{tag}/{shape}: malformed latency row {r}")
        verbs = [r.get("verb") for r in rows]
        n_ckpt = verbs.count("checkpoint")
        n_rb = verbs.count("rollback")
        if shape == "linear" and n_ckpt < 4:
            errors.append(f"{tag}/{shape}: expected >=4 checkpoints, got {n_ckpt}")
        if shape == "reset" and (n_ckpt < 3 or n_rb < 3):
            errors.append(f"{tag}/{shape}: expected >=3 checkpoint/rollback each, got ckpt={n_ckpt} rb={n_rb}")
        rcv = cell / "run" / "rc-validation.json"
        if not rcv.is_file():
            errors.append(f"{tag}/{shape}: rc-validation.json missing")
        else:
            doc = json.loads(rcv.read_text())
            if doc.get("unexpected"):
                errors.append(f"{tag}/{shape}: rc-validation unexpected={len(doc['unexpected'])}")
            comp = doc.get("completeness", {})
            if not comp.get("ok") or not comp.get("done") or comp.get("executed") != comp.get("expected"):
                errors.append(f"{tag}/{shape}: completeness failed: {comp}")
        probes = cell / "run" / "coverage-probes.json"
        if not probes.is_file():
            errors.append(f"{tag}/{shape}: coverage-probes.json missing")
            probe_rows = []
        else:
            probe_rows = json.loads(probes.read_text())
            badp = [p for p in probe_rows if p.get("ok") is not True]
            if badp:
                errors.append(f"{tag}/{shape}: coverage probes not ok: {badp[:3]}")
            if shape == "reset":
                tv = [p for p in probe_rows if p.get("name") == "ticker-verify"]
                if not tv or not all(p.get("ok") is True for p in tv):
                    errors.append(f"{tag}/{shape}: ticker probes failed/missing: {tv}")
        rc_path = cell / "run" / "runtime-config.json"
        if not rc_path.is_file():
            errors.append(f"{tag}/{shape}: runtime-config.json missing")
            cfg = {}
        else:
            cfg = json.loads(rc_path.read_text())
            mem = cfg.get("mem", {})
            if (mem.get("capture") != "live_deferred" or mem.get("land") != "deferred"
                    or mem.get("dirty") != "union" or mem.get("prefault") != "required"
                    or mem.get("root_guard") != "swap_clean"):
                errors.append(f"{tag}/{shape}: runtime mem policy mismatch: {mem}")
            if (cfg.get("vmm") != "firecracker" or not cfg.get("firecracker")
                    or cfg.get("pool", {}).get("fc_warm") != 0):
                errors.append(f"{tag}/{shape}: runtime config vmm/pool mismatch")
        if (cell / "run" / "prepare-baseline.json").exists():
            errors.append(f"{tag}/{shape}: legacy prepare-baseline.json present")
        reqs = cell / "run" / "runtime-requests.jsonl"
        if not reqs.is_file():
            errors.append(f"{tag}/{shape}: runtime-requests.jsonl missing")
            req_rows = []
        else:
            req_rows = [json.loads(l) for l in reqs.read_text().splitlines() if l.strip()]
        body_kinds = [r.get("request", {}).get("body", {}).get("kind") for r in req_rows]
        if "create" not in body_kinds or "start" not in body_kinds or "checkpoint" not in body_kinds:
            errors.append(f"{tag}/{shape}: runtime request transcript missing create/start/checkpoint: {body_kinds}")
        if shape == "reset" and "restore" not in body_kinds:
            errors.append(f"{tag}/{shape}: reset cell missing runtime restore request: {body_kinds}")
        if any("mem_file_path" in json.dumps(r) or "--mem-file" in json.dumps(r)
               or "_baseline_full" in json.dumps(r) for r in req_rows):
            errors.append(f"{tag}/{shape}: legacy file memory call present in Runtime transcript")
        if "stop" not in body_kinds:
            errors.append(f"{tag}/{shape}: runtime stop request missing: {body_kinds}")
        teardown = cell / "run" / "runtime-teardown.json"
        if not teardown.is_file():
            errors.append(f"{tag}/{shape}: runtime-teardown.json missing")
        else:
            td = json.loads(teardown.read_text())
            if td.get("leaked_processes"):
                errors.append(f"{tag}/{shape}: teardown leaked processes: {td['leaked_processes']}")
        cells[f"{tag}/{shape}"] = {
            "cell": str(cell), "verbs": verbs, "probe_rows": len(probe_rows),
            "requests": len(req_rows), "runtime_path": True,
        }
if not errors and not cells:
    errors.append("no gate14 cells found")
result = {"ok": not errors, "errors": errors, "cells": cells,
          "runtime_adapter": True, "legacy_file_baseline": False,
          "gate14_file_unchanged": True}
pathlib.Path(os.environ["G14_CHECK"]).write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
print(json.dumps(result, indent=2))
raise SystemExit(0 if not errors else 1)
PY
  if [[ $rc -eq 0 ]] && grep -q 'GATE14_PASS' "$logf" && [[ $vrc -eq 0 ]]; then
    write_status gate14 PASS 0 "adapter=Runtime live_deferred shapes=linear,reset runs=${PHASE2_GATE14_RUNS:-1} $(grep 'GATE14_PASS' "$logf" | tail -1) check=$EVIDENCE/gate14-check.json"
  else
    local fail_rc=$rc
    if [[ $fail_rc -eq 0 && $vrc -ne 0 ]]; then fail_rc=$vrc; fi
    write_status gate14 FAIL "$fail_rc" "gate14_rc=$rc verify_rc=$vrc see $logf"
  fi
}

legacy_one() { # <name> <script> <pass_pat> <skip_pat> <outname> [env extras...]
  local name=$1 script=$2 pass_pat=$3 skip_pat=$4 outname=$5; shift 5
  local logf="$LOGS/legacy-$name.log"
  local gdir="$OUT/legacy/$outname"
  rm -rf "$gdir"
  mkdir -p "$gdir"
  local gate_fc
  gate_fc=$(firecracker_bin_path)
  [[ -x $gate_fc ]] || gate_fc=$FC_BIN
  local rc=0
  log "legacy/$name: regression-only (NOT Runtime-path evidence) OUT=$gdir bash scripts/$script"
  (
    cd "$ROOT" || exit 1
    export OUT="$gdir" P0="$P0" FC_BIN="$gate_fc" BUILD_PROFILE=debug \
      CARGO_TARGET_DIR="$TARGET" TMPDIR="$TMP" PYTHONDONTWRITEBYTECODE=1 \
      AGENTVFS_GATE_SOCKET_ROOT="$SOCKETS" AGENTVFS_FC_BIN="$gate_fc"
    export AGENTVFS_NYDUSD_BIN="$(nydusd_bin_path)"
    export AGENTVFS_MEMSNAP_BIN="$(memsnap_bin_path)"
    export AGENTVFS_STORE_DUMP_BIN="$(store_dump_bin_path)"
    export AGENTVFS_SANDBOX_COUNTS="${PHASE2_GATE38_COUNTS:-2,4,8}"
    for kv in "$@"; do export "$kv"; done
    bash "$ROOT/scripts/$script"
  ) >"$logf" 2>&1 || rc=$?
  local pass_line
  pass_line=$(grep -E "$pass_pat" "$logf" | tail -1 || true)
  local state=PASS
  if [[ $rc -eq 0 ]] && grep -qE "$pass_pat" "$logf"; then
    state=PASS
  elif grep -qE "$skip_pat" "$logf"; then
    state=BLOCKED
  else
    state=FAIL
  fi
  LEGACY_RESULTS="$LEGACY_RESULTS{\"name\":\"$name\",\"status\":\"$state\",\"rc\":$rc,\"script\":\"$script\",\"kind\":\"legacy_regression_only\",\"runtime_path_evidence\":false,\"out\":\"$gdir\",\"pass_line\":$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$pass_line")},"
  log "legacy/$name: $state rc=$rc $pass_line"
  [[ $state == PASS ]]
}

stage_legacy() {
  local missing
  missing=$(prereq_missing)
  if [[ -n $missing ]]; then
    write_status legacy BLOCKED 2 "missing prerequisite: $missing; legacy_regression_only=true runtime_path_evidence=false"
    return 0
  fi
  if ! ensure_binaries; then
    write_status legacy FAIL 1 "runtime binary auto-build failed; legacy_regression_only=true"
    return 1
  fi
  LEGACY_RESULTS="["
  local rc=0 blocked=0 failed=0
  legacy_one gate31 gate31-mixed-sandbox.sh 'GATE31_MIXED_PASS \(' 'GATE31_MIXED_SKIP' g31 || { rc=$?; if [[ -f $LOGS/legacy-gate31.log ]] && grep -q 'GATE31_MIXED_SKIP' $LOGS/legacy-gate31.log; then blocked=1; else failed=1; fi; }
  legacy_one gate35 gate35-live-merge-back.sh 'GATE35_PASS \(' 'GATE35_SKIP' g35 || { rc=$?; if grep -q 'GATE35_SKIP' $LOGS/legacy-gate35.log; then blocked=1; else failed=1; fi; }
  legacy_one gate31-process gate31-repository-process.sh 'GATE31_PROCESS_PASS' 'GATE31_PROCESS_SKIP' gp || { rc=$?; if grep -q 'GATE31_PROCESS_SKIP' $LOGS/legacy-gate31-process.log; then blocked=1; else failed=1; fi; }
  legacy_one gate38 gate38-real-sandbox-scale.sh 'GATE38_PASS' 'GATE38_SKIP' g38 || { rc=$?; if grep -q 'GATE38_SKIP' $LOGS/legacy-gate38.log; then blocked=1; else failed=1; fi; }
  LEGACY_RESULTS="${LEGACY_RESULTS%,}]"
  LEGACY_RESULTS="$LEGACY_RESULTS" python3 - <<'PY' > "$EVIDENCE/legacy-gates.json"
import json, os
print(json.dumps({"gates": json.loads(os.environ["LEGACY_RESULTS"]),
                  "kind": "legacy_regression_only",
                  "runtime_path_evidence": False,
                  "note": "legacy gates are regression-only and never Runtime-path evidence; gate9c/9d/9e/10/12 not run in this FC single-sandbox acceptance (uninitialized thirdparty submodules/QEMU fabric requirements)"}, indent=2, sort_keys=True))
PY
  if [[ $failed -ne 0 ]]; then
    write_status legacy FAIL "$rc" "legacy_regression_only=true runtime_path_evidence=false see $EVIDENCE/legacy-gates.json $LOGS/legacy-*.log"
  elif [[ $blocked -ne 0 ]]; then
    write_status legacy BLOCKED 2 "legacy_regression_only=true runtime_path_evidence=false some legacy gate skipped (see $EVIDENCE/legacy-gates.json)"
  else
    write_status legacy PASS 0 "legacy_regression_only=true runtime_path_evidence=false gates=gate31,gate35,gate31-process,gate38 evidence=$EVIDENCE/legacy-gates.json"
  fi
}

stage_fs_only() {
  if ! command -v cargo >/dev/null 2>&1; then
    write_status fs_only BLOCKED 2 "cargo not installed"
    return 0
  fi
  local missing
  missing=$(prereq_missing)
  if [[ -n $missing ]]; then
    write_status fs_only BLOCKED 2 "missing prerequisite: $missing"
    return 0
  fi
  if ! ensure_binaries; then
    write_status fs_only FAIL 1 "runtime binary auto-build failed; see $LOGS/build-auto.log"
    return 1
  fi
  export_common_env
  local log_real="$LOGS/fs_only-real.log" log_filter="$LOGS/fs_only.log"
  local rc_real=0 rc_filter=0
  log "fs_only: Phase 1 fs_only equivalents (real-KVM fs_only tests + fs_only contract/service filter)"
  (cd "$ROOT" && cargo test -p agentvfs --test sandbox_runtime_fc --locked \
    real::real_kvm_ -- --test-threads=1 --skip live::) >"$log_real" 2>&1 || rc_real=$?
  (cd "$ROOT" && cargo test -p agentvfs --locked fs_only -- --test-threads=1) \
    >"$log_filter" 2>&1 || rc_filter=$?
  local c1 c2 p1 f1 i1 p2 f2 i2
  c1=$(parse_test_counts "$log_real")
  c2=$(parse_test_counts "$log_filter")
  p1=$(printf '%s\n' "$c1" | awk '{print $1}')
  f1=$(printf '%s\n' "$c1" | awk '{print $2}')
  i1=$(printf '%s\n' "$c1" | awk '{print $3}')
  p2=$(printf '%s\n' "$c2" | awk '{print $1}')
  f2=$(printf '%s\n' "$c2" | awk '{print $2}')
  i2=$(printf '%s\n' "$c2" | awk '{print $3}')
  {
    sed -n 's/^test \(.*\) \.\.\. ok$/\1/p' "$log_real" 2>/dev/null || true
    sed -n 's/^test \(.*\) \.\.\. ok$/\1/p' "$log_filter"
  } | sort -u > "$EVIDENCE/fs-only-tests.tsv"
  {
    echo "command_real=cargo test -p agentvfs --test sandbox_runtime_fc --locked real::real_kvm_ -- --test-threads=1 --skip live::"
    echo "real_rc=$rc_real passed=$p1 failed=$f1 ignored=$i1"
    grep -E '^test result:|^error: ' "$log_real" || true
    echo "command_filter=cargo test -p agentvfs --locked fs_only -- --test-threads=1"
    echo "filter_rc=$rc_filter passed=$p2 failed=$f2 ignored=$i2"
    grep -E '^test result:|^error: ' "$log_filter" || true
  } > "$EVIDENCE/fs-only-summary.txt"
  if [[ $rc_real -eq 0 && $rc_filter -eq 0 && $f1 -eq 0 && $f2 -eq 0 && \
        $p1 -ge 4 && $p2 -ge 8 ]]; then
    write_status fs_only PASS 0 "phase1_fs_only_equivalents=true real_kvm_fs_only_passed=$p1 fs_only_filter_passed=$p2 evidence=$EVIDENCE/fs-only-summary.txt"
  else
    local fail_rc=$rc_real
    if [[ $fail_rc -eq 0 && $rc_filter -ne 0 ]]; then fail_rc=$rc_filter; fi
    write_status fs_only FAIL "$fail_rc" "real_rc=$rc_real filter_rc=$rc_filter real_passed=$p1 real_failed=$f1 filter_passed=$p2 filter_failed=$f2 see $log_real $log_filter"
  fi
}

abba_one() { # <label> <metrics> <root>
  local label=$1 metrics=$2 root=$3
  local base="$root/$label"
  local short="$TMP/abba-$label"
  rm -rf "$base" "$short"
  mkdir -p "$base" "$short"
  local logf="$LOGS/abba-$label.log"
  log "abba $label metrics=$metrics"
  if ! record_exec_hashes "$EVIDENCE/abba-$label-exec-hashes.txt"; then
    echo "1" > "$root/$label.rc"
    return 1
  fi
  local rc=0
  local -a dargs
  mapfile -t dargs < <(driver_args "$base" "$short" "$metrics")
  if [[ $metrics == 1 ]]; then
    (cd "$ROOT" && PHASE2_SPLIT_TIMING_LOG="$base/split-legs.log" \
      python3 "$SAMPLER_DRIVER" "${dargs[@]}") >"$logf" 2>&1 || rc=$?
  else
    (cd "$ROOT" && env -u PHASE2_SPLIT_TIMING_LOG \
      python3 "$SAMPLER_DRIVER" "${dargs[@]}") >"$logf" 2>&1 || rc=$?
  fi
  echo "$rc" > "$root/$label.rc"
  return $rc
}

stage_abba() {
  if [[ ${PHASE2_SKIP_ABBA:-0} == 1 ]]; then
    write_status abba SKIPPED 0 "PHASE2_SKIP_ABBA=1"
    return 0
  fi
  local missing
  missing=$(prereq_missing)
  if [[ -n $missing ]]; then
    write_status abba BLOCKED 2 "missing prerequisite: $missing"
    return 0
  fi
  if ! ensure_binaries; then
    write_status abba FAIL 1 "runtime binary auto-build failed"
    return 1
  fi
  write_driver_script
  local root="$OUT/abba"
  rm -rf "$root"
  mkdir -p "$root"
  local rc=0
  abba_one A1 0 "$root" || rc=1
  abba_one B1 1 "$root" || rc=1
  abba_one B2 1 "$root" || rc=1
  abba_one A2 0 "$root" || rc=1
  local vrc=0
  ABBA_ROOT="$root" ABBA_OUT="$EVIDENCE/abba.json" BIN_DIR="$TOOLS_BIN" \
    python3 - <<'PY' || vrc=$?
import hashlib, json, os, pathlib, statistics as st
root = pathlib.Path(os.environ["ABBA_ROOT"])
out_path = pathlib.Path(os.environ["ABBA_OUT"])
bin_dir = pathlib.Path(os.environ.get("BIN_DIR", "")).resolve()
def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()
labels = [("A1", 0), ("B1", 1), ("B2", 1), ("A2", 0)]
errors = []
runs = {}
def leg_hashes(summary):
    legs = ((summary.get("metrics") or {}).get("split_legs") or [])
    hs = [l.get("hash_walk") for l in legs if isinstance(l.get("hash_walk"), (int, float))]
    return (hs[0] if len(hs) >= 1 else None, hs[1] if len(hs) >= 2 else None, len(legs))
for label, metrics in labels:
    base = root / label
    rc_path = root / f"{label}.rc"
    rc = int(rc_path.read_text().strip()) if rc_path.is_file() else -1
    summary_path = base / "summary.json"
    doc = {}
    if summary_path.is_file():
        try:
            doc = json.loads(summary_path.read_text())
        except Exception as exc:
            errors.append(f"{label}: unreadable summary: {exc}")
    else:
        errors.append(f"{label}: summary missing")
    if rc != 0:
        errors.append(f"{label}: driver rc={rc}")
    if doc.get("result") != "pass":
        errors.append(f"{label}: result={doc.get('result')} error={doc.get('error')}")
    checks = doc.get("checks", [])
    if not checks or not all(c.get("ok") is True for c in checks):
        errors.append(f"{label}: checks failed/missing")
    metrics_doc = doc.get("metrics", {})
    pss = metrics_doc.get("pss")
    store_opens = metrics_doc.get("store_opens")
    split_legs = metrics_doc.get("split_legs")
    if metrics_doc.get("instrumentation") is not bool(metrics):
        errors.append(f"{label}: instrumentation flag {metrics_doc.get('instrumentation')} != {bool(metrics)}")
    if metrics:
        if not pss or pss.get("sample_count", 0) <= 0:
            errors.append(f"{label}: PSS missing on instrumented run")
        if not store_opens or store_opens.get("total_store_opens", 0) <= 0:
            errors.append(f"{label}: store opens missing on instrumented run")
        if not split_legs:
            errors.append(f"{label}: split legs missing on instrumented run")
    else:
        if pss is not None or store_opens is not None or split_legs is not None:
            errors.append(f"{label}: instrumentation-off run emitted pss/store/split legs")
    root_walk, diff_walk, nlegs = leg_hashes(doc)
    if metrics and (not root_walk or not diff_walk or nlegs < 2):
        errors.append(f"{label}: hash_walk missing on instrumented run: root={root_walk} diff={diff_walk} legs={nlegs}")
    tm = doc.get("timings", {})
    req = []
    for block in ("root_checkpoint", "diff_checkpoint", "rollback_inplace",
                  "restore_root", "rollback_restore_diff"):
        if not isinstance(tm.get(block), dict):
            errors.append(f"{label}: timing block {block} missing")
            continue
        for f in ("total_us",):
            v = tm[block].get(f, 0)
            if not isinstance(v, (int, float)) or v <= 0:
                errors.append(f"{label}: {block}.{f} missing/non-positive: {v}")
    labels_doc = doc.get("compression_labels", {})
    if not labels_doc.get("store_version") or not labels_doc.get("p162_caveat"):
        errors.append(f"{label}: compression labels/caveat missing")
    commits = doc.get("commits", {})
    shape_ok = bool(
        commits.get("root_commit") and commits.get("diff_commit")
        and commits.get("root_commit") != commits.get("diff_commit")
        and commits.get("root_manifest") != commits.get("diff_manifest")
        and commits.get("root_tree") != commits.get("diff_tree"))
    if not shape_ok:
        errors.append(f"{label}: commit shape not distinct: {commits}")
    binary_hashes = doc.get("binary_hashes")
    bmap = {}
    if not isinstance(binary_hashes, dict) or not binary_hashes:
        errors.append(f"{label}: binary_hashes missing")
    else:
        for bname, info in sorted(binary_hashes.items()):
            if not isinstance(info, dict) or not info.get("path") or not info.get("sha256"):
                errors.append(f"{label}: binary hash entry malformed: {bname}: {info}")
                continue
            bpath = pathlib.Path(info["path"]).resolve()
            if not str(bpath).startswith(str(bin_dir) + "/"):
                errors.append(f"{label}: binary {bname} not under immutable bin dir: {bpath}")
            elif not bpath.is_file():
                errors.append(f"{label}: binary {bname} missing: {bpath}")
            else:
                cur = sha256_file(bpath)
                if cur != info["sha256"]:
                    errors.append(f"{label}: binary {bname} hash mismatch")
                bmap[bname] = {"path": str(bpath), "sha256": info["sha256"]}
    runs[label] = {
        "label": label,
        "metrics": "on" if metrics else "off",
        "rc": rc,
        "result": doc.get("result"),
        "checks": len(checks),
        "timings": tm,
        "hash_walk_ms": {"root": root_walk, "diff": diff_walk},
        "split_leg_count": nlegs,
        "commit_shape_ok": shape_ok,
        "commits": commits,
        "compression_labels": labels_doc,
        "binary_hashes": bmap,
        "pss_sample_count": (pss or {}).get("sample_count") if pss else None,
        "store_opens_total": (store_opens or {}).get("total_store_opens") if store_opens else None,
        "leaks": doc.get("leaks"),
        "cell": str(base),
    }
maps = [json.dumps(runs[x]["binary_hashes"], sort_keys=True) for x in ("A1", "B1", "B2", "A2") if runs.get(x)]
if len(maps) == 4 and len(set(maps)) != 1:
    errors.append("ABBA runs executed different binary hash sets")
def med(values):
    vals = [v for v in values if isinstance(v, (int, float))]
    return st.median(vals) if vals else None
off = ["A1", "A2"]
on = ["B1", "B2"]
def pick(label, path):
    node = runs.get(label, {}).get("timings", {})
    cur = node
    for key in path:
        if not isinstance(cur, dict):
            return None
        cur = cur.get(key)
    return cur
def pick_walk(label, which):
    return runs.get(label, {}).get("hash_walk_ms", {}).get(which)
medians = {}
for name, path in [
    ("root_total_us", ("root_checkpoint", "total_us")),
    ("root_quiesce_us", ("root_checkpoint", "quiesce_us")),
    ("root_pause_us", ("root_checkpoint", "pause_us")),
    ("root_prepare_fs_us", ("root_checkpoint", "prepare_fs_us")),
    ("root_dirty_fetch_us", ("root_checkpoint", "dirty_fetch_us")),
    ("root_capture_us", ("root_checkpoint", "capture_us")),
    ("root_resume_us", ("root_checkpoint", "resume_us")),
    ("root_land_us", ("root_checkpoint", "land_us")),
    ("root_publish_us", ("root_checkpoint", "publish_us")),
    ("diff_total_us", ("diff_checkpoint", "total_us")),
    ("diff_quiesce_us", ("diff_checkpoint", "quiesce_us")),
    ("diff_pause_us", ("diff_checkpoint", "pause_us")),
    ("diff_prepare_fs_us", ("diff_checkpoint", "prepare_fs_us")),
    ("diff_dirty_fetch_us", ("diff_checkpoint", "dirty_fetch_us")),
    ("diff_prefault_us", ("diff_checkpoint", "prefault_us")),
    ("diff_capture_us", ("diff_checkpoint", "capture_us")),
    ("diff_resume_us", ("diff_checkpoint", "resume_us")),
    ("diff_land_us", ("diff_checkpoint", "land_us")),
    ("diff_publish_us", ("diff_checkpoint", "publish_us")),
    ("rollback_inplace_total_us", ("rollback_inplace", "total_us")),
    ("rollback_inplace_fs_us", ("rollback_inplace", "fs_us")),
    ("rollback_inplace_drain_us", ("rollback_inplace", "drain_us")),
    ("restore_root_total_us", ("restore_root", "total_us")),
    ("restore_root_stop_us", ("restore_root", "stop_us")),
    ("restore_root_serve_us", ("restore_root", "serve_us")),
    ("restore_root_load_us", ("restore_root", "load_us")),
    ("restore_root_resume_us", ("restore_root", "resume_us")),
    ("rollback_restore_diff_total_us", ("rollback_restore_diff", "total_us")),
    ("rollback_restore_diff_load_us", ("rollback_restore_diff", "load_us")),
]:
    medians[f"off_{name}"] = med([pick(x, path) for x in off])
    medians[f"on_{name}"] = med([pick(x, path) for x in on])
medians["off_hash_walk_root_ms"] = med([pick_walk(x, "root") for x in off])
medians["on_hash_walk_root_ms"] = med([pick_walk(x, "root") for x in on])
medians["off_hash_walk_diff_ms"] = med([pick_walk(x, "diff") for x in off])
medians["on_hash_walk_diff_ms"] = med([pick_walk(x, "diff") for x in on])
doc = {
    "schema_version": "phase2-abba-v1",
    "kind": "runtime_live_deferred",
    "runtime_path_evidence": True,
    "mode": "external_instrumentation_off_on",
    "split_legs_unit": "ms",
    "order": ["A1(metrics off)", "B1(metrics on)", "B2(metrics on)", "A2(metrics off)"],
    "note": ("Instrumentation off/on ABBA on the real Runtime live_deferred driver "
             "(PSS sampler + strace openat/execve + split-leg timing shim); measurements only, "
             "no performance improvement claim. Compression labels recorded; p162 uncompressed "
             "RefCache dedup result is not extrapolated to compressed stores; not an equal-scope "
             "legacy/Phase 0 comparison."),
    "no_improvement_claim": True,
    "compression_labels": {x: runs[x]["compression_labels"] for x in ("A1", "B1", "B2", "A2") if runs.get(x)},
    "p162_caveat": "p162 RefCache dedup is uncompressed-store-only; compressed-store dedup is unmeasured; p162 synthetic 131.38->56.55 ms result is not reused here",
    "runs": runs,
    "medians": medians,
    "errors": errors,
    "ok": not errors,
}
out_path.write_text(json.dumps(doc, indent=2, sort_keys=True) + "\n")
print(json.dumps({"abba_ok": doc["ok"], "errors": errors}, indent=2))
raise SystemExit(0 if not errors else 1)
PY
  if [[ $rc -eq 0 && $vrc -eq 0 ]]; then
    write_status abba PASS 0 "mode=external_instrumentation_off_on order=A1(off),B1(on),B2(on),A2(off) no_improvement_claim=true exec_hashes=$EVIDENCE/abba-*-exec-hashes.txt evidence=$EVIDENCE/abba.json"
  else
    local fail_rc=$rc
    if [[ $fail_rc -eq 0 && $vrc -ne 0 ]]; then fail_rc=$vrc; fi
    write_status abba FAIL "$fail_rc" "abba_rc=$rc verify_rc=$vrc see $LOGS/abba-*.log"
  fi
}

stage_summary() {
  local vrc=0
  B="$B" EVIDENCE="$EVIDENCE" STATUS="$STATUS" LOGS="$LOGS" ROOT="$ROOT" \
    TARGET="$TARGET" TOOLS="$TOOLS" TOOLS_BIN="$TOOLS_BIN" \
    python3 - <<'PY' || vrc=$?
import hashlib, json, os, re, stat, time
from pathlib import Path
B = Path(os.environ["B"])
ev = Path(os.environ["EVIDENCE"])
status_dir = Path(os.environ["STATUS"])
logs = Path(os.environ["LOGS"])
tools_bin = Path(os.environ["TOOLS_BIN"])
stages = {}
for p in sorted(status_dir.glob("*.status")):
    parts = p.read_text().strip().split("\t")
    stages[p.stem] = {
        "status": parts[0] if parts else "UNKNOWN",
        "rc": int(parts[1]) if len(parts) > 1 and parts[1].lstrip("-").isdigit() else None,
        "note": parts[2] if len(parts) > 2 else "",
    }
def load(name):
    p = ev / name
    if not p.is_file():
        return None
    try:
        return json.loads(p.read_text())
    except Exception:
        return None
pre = {}
pf = ev / "preflight.env"
if pf.is_file():
    for line in pf.read_text().splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            pre[k] = v
driver = load("runtime-phase2-driver.json")
driver_check = load("driver-check.json")
metrics = load("phase2-metrics.json")
fault = load("runtime-phase2-fault.json")
fault_check = load("fault-check.json")
gate14 = load("gate14-check.json")
legacy = load("legacy-gates.json")
abba = load("abba.json")

def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()

immutable_bin_dir = (tools_bin).resolve()
require_manifests = stages.get("build", {}).get("status") == "PASS"
provenance_errors = []
provenance_files = {}
hash_file_names = ["binary-hashes.txt", "driver-exec-hashes.txt",
                   "fault-exec-hashes.txt", "gate14-exec-hashes.txt",
                   "runner-hashes.txt"]
hash_file_names += sorted(p.name for p in ev.glob("abba-*-exec-hashes.txt"))
binary_hash_entries = {}
for hname in hash_file_names:
    hp = ev / hname
    if not hp.is_file():
        if require_manifests and hname in ("binary-hashes.txt", "runner-hashes.txt"):
            provenance_errors.append(f"{hname}: required provenance manifest missing")
        continue
    entries = 0
    for line_no, line in enumerate(hp.read_text().splitlines(), 1):
        line = line.strip()
        if not line:
            continue
        bits = line.split(None, 1)
        if len(bits) != 2:
            provenance_errors.append(f"{hname}:{line_no}: malformed hash line")
            continue
        digest, fpath = bits[0], bits[1].strip()
        if fpath.startswith("*"):
            fpath = fpath[1:]
        if digest == "MISSING":
            provenance_errors.append(f"{hname}:{line_no}: missing fixture entry {fpath}")
            continue
        if not re.fullmatch(r"[0-9a-f]{64}", digest):
            provenance_errors.append(f"{hname}:{line_no}: malformed sha256 digest for {fpath}")
            continue
        entries += 1
        fp = Path(fpath)
        if not fp.is_file():
            provenance_errors.append(f"{hname}:{line_no}: missing {fpath}")
            continue
        actual = sha256_file(fp)
        if actual != digest:
            provenance_errors.append(
                f"{hname}:{line_no}: sha256 mismatch for {fpath} "
                f"(recorded {digest[:12]} actual {actual[:12]})")
        if hname != "runner-hashes.txt" and not str(fp.resolve()).startswith(str(immutable_bin_dir) + "/"):
            provenance_errors.append(f"{hname}:{line_no}: executed file not under tools/bin: {fp}")
        if hname == "binary-hashes.txt":
            binary_hash_entries[str(fp.resolve())] = digest
    if entries == 0 and hname != "runner-hashes.txt":
        provenance_errors.append(f"{hname}: empty hash file")
    provenance_files[hname] = {"entries": entries}

# Fixture manifest: rehash EVERY recorded fixture digest (never trust the
# manifest text alone). MISSING rows remain blockers for prerequisite-missing
# runs; malformed/mismatched rows are provenance failures.
fixture_missing = []
fixture_path = ev / "fixture-hashes.txt"
if not fixture_path.is_file():
    if require_manifests:
        provenance_errors.append("fixture-hashes.txt: required provenance manifest missing")
else:
    fixture_entries = 0
    raw_fixture_lines = fixture_path.read_text().splitlines()
    for line_no, raw_line in enumerate(raw_fixture_lines, 1):
        line = raw_line.strip()
        if not line:
            continue
        if line.startswith("MISSING"):
            fixture_missing.append(line)
            continue
        bits = line.split(None, 1)
        if len(bits) != 2:
            provenance_errors.append(f"fixture-hashes.txt:{line_no}: malformed fixture hash line")
            continue
        digest, fpath = bits[0], bits[1].strip()
        if fpath.startswith("*"):
            fpath = fpath[1:]
        if not re.fullmatch(r"[0-9a-f]{64}", digest):
            provenance_errors.append(f"fixture-hashes.txt:{line_no}: malformed fixture sha256 digest for {fpath}")
            continue
        fp = Path(fpath)
        if not fp.is_file():
            provenance_errors.append(f"fixture-hashes.txt:{line_no}: missing fixture file {fpath}")
            continue
        actual = sha256_file(fp)
        if actual != digest:
            provenance_errors.append(
                f"fixture-hashes.txt:{line_no}: fixture sha256 mismatch for {fpath} "
                f"(recorded {digest[:12]} actual {actual[:12]})")
        fixture_entries += 1
    if fixture_entries == 0 and not fixture_missing:
        provenance_errors.append("fixture-hashes.txt: empty fixture manifest")
    provenance_files["fixture-hashes.txt"] = {
        "entries": fixture_entries, "missing": len(fixture_missing)}

# Binary-copy manifest: exact membership, destinations, hashes, mode 0555,
# link count 1, regular non-symlink independent copy. Do NOT consult mutable
# build-target sources (they may be rebuilt after the immutable copy is made).
copy_manifest = ev / "binary-copies.tsv"
expected_copies = ["agentvfs-sandbox", "nydusd", "agentvfs-repo",
                   "store_dump", "memsnap", "firecracker"]
expected_copy_header = "name\tsource_path\tsource_inode\tcopy_path\tcopy_inode\tlinks\tsha256"
if not copy_manifest.is_file():
    if require_manifests:
        provenance_errors.append("binary-copies.tsv: required provenance manifest missing")
else:
    copy_rows_ok = 0
    copy_lines = copy_manifest.read_text().splitlines()
    if not copy_lines or copy_lines[0] != expected_copy_header:
        provenance_errors.append("binary-copies.tsv: malformed header")
    rows_seen = {}
    for line_no, raw_line in enumerate(copy_lines[1:], 2):
        if not raw_line.strip():
            continue
        parts = raw_line.split("\t")
        if len(parts) != 7:
            provenance_errors.append(f"binary-copies.tsv:{line_no}: malformed row (expected 7 tab fields)")
            continue
        name, source_path, source_inode, copy_path, copy_inode, links, digest = parts
        if name in rows_seen:
            provenance_errors.append(f"binary-copies.tsv:{line_no}: duplicate entry for {name}")
        rows_seen[name] = line_no
        if name not in expected_copies:
            provenance_errors.append(f"binary-copies.tsv:{line_no}: unexpected binary name {name!r}")
            continue
        row_ok = True
        for col_label, col_val in (("source_path", source_path), ("copy_path", copy_path),
                                   ("source_inode", source_inode), ("copy_inode", copy_inode),
                                   ("links", links), ("sha256", digest)):
            if not col_val:
                provenance_errors.append(f"binary-copies.tsv:{line_no}: empty {col_label} for {name}")
                row_ok = False
        if not source_inode.isdigit() or not copy_inode.isdigit() or not links.isdigit():
            provenance_errors.append(f"binary-copies.tsv:{line_no}: non-numeric inode/links for {name}")
            row_ok = False
        if not re.fullmatch(r"[0-9a-f]{64}", digest):
            provenance_errors.append(f"binary-copies.tsv:{line_no}: malformed sha256 for {name}")
            row_ok = False
        expected_dest = immutable_bin_dir / name
        if Path(copy_path) != expected_dest:
            provenance_errors.append(
                f"binary-copies.tsv:{line_no}: copy_path {copy_path!r} != expected destination {expected_dest}")
            row_ok = False
        if source_path and copy_path and Path(source_path) == Path(copy_path):
            provenance_errors.append(f"binary-copies.tsv:{line_no}: source_path equals copy_path for {name}")
            row_ok = False
        if source_inode.isdigit() and copy_inode.isdigit() and int(source_inode) == int(copy_inode):
            provenance_errors.append(f"binary-copies.tsv:{line_no}: source_inode equals copy_inode for {name}")
            row_ok = False
        if links != "1":
            provenance_errors.append(f"binary-copies.tsv:{line_no}: recorded links {links} != 1 for {name}")
            row_ok = False
        cp = Path(copy_path)
        if os.path.islink(cp):
            provenance_errors.append(f"binary-copies.tsv:{line_no}: copy is a symlink for {name}")
            row_ok = False
        try:
            st = os.lstat(cp)
        except OSError as exc:
            provenance_errors.append(f"binary-copies.tsv:{line_no}: copy missing/unreadable for {name}: {exc}")
            row_ok = False
            st = None
        if st is not None:
            if not stat.S_ISREG(st.st_mode):
                provenance_errors.append(f"binary-copies.tsv:{line_no}: copy is not a regular file for {name}")
                row_ok = False
            if stat.S_IMODE(st.st_mode) != 0o555:
                provenance_errors.append(
                    f"binary-copies.tsv:{line_no}: copy mode {oct(stat.S_IMODE(st.st_mode))} != 0o555 for {name}")
                row_ok = False
            if st.st_nlink != 1:
                provenance_errors.append(
                    f"binary-copies.tsv:{line_no}: copy link count {st.st_nlink} != 1 for {name}")
                row_ok = False
            if copy_inode.isdigit() and st.st_ino != int(copy_inode):
                provenance_errors.append(
                    f"binary-copies.tsv:{line_no}: copy_inode {copy_inode} != actual inode {st.st_ino} for {name}")
                row_ok = False
            if source_path:
                try:
                    source_st = os.stat(source_path)
                    if source_st.st_ino == st.st_ino:
                        provenance_errors.append(
                            f"binary-copies.tsv:{line_no}: copy shares inode with source for {name}")
                        row_ok = False
                except OSError:
                    pass  # mutable build-target source may be gone/rebuilt; never required
            if cp.is_file():
                actual = sha256_file(cp)
                if actual != digest:
                    provenance_errors.append(
                        f"binary-copies.tsv:{line_no}: copy sha256 mismatch for {name} "
                        f"(recorded {digest[:12]} actual {actual[:12]})")
                    row_ok = False
                recorded_bin_hash = binary_hash_entries.get(str(cp.resolve()))
                if recorded_bin_hash is None:
                    provenance_errors.append(f"binary-copies.tsv:{line_no}: copy {name} missing from binary-hashes.txt")
                    row_ok = False
                elif recorded_bin_hash != digest:
                    provenance_errors.append(
                        f"binary-copies.tsv:{line_no}: copy {name} sha256 disagrees with binary-hashes.txt")
                    row_ok = False
            else:
                row_ok = False
        if row_ok:
            copy_rows_ok += 1
    for missing_name in expected_copies:
        if missing_name not in rows_seen:
            provenance_errors.append(f"binary-copies.tsv: missing required row for {missing_name}")
    provenance_files["binary-copies.tsv"] = {
        "entries": copy_rows_ok, "expected": len(expected_copies),
        "sha256": sha256_file(copy_manifest)}

def check_summary_binary_hashes(label, mapping):
    if not isinstance(mapping, dict) or not mapping:
        provenance_errors.append(f"{label}: binary_hashes missing")
        return None
    keymap = {}
    for bname, info in sorted(mapping.items()):
        if not isinstance(info, dict) or not info.get("path") or not info.get("sha256"):
            provenance_errors.append(f"{label}: binary hash entry malformed: {bname}: {info}")
            continue
        bpath = Path(info["path"]).resolve()
        digest = info["sha256"]
        if not str(bpath).startswith(str(immutable_bin_dir) + "/"):
            provenance_errors.append(f"{label}: {bname} executed binary not under tools/bin: {bpath}")
        if not bpath.is_file():
            provenance_errors.append(f"{label}: {bname} executed binary missing: {bpath}")
            continue
        actual = sha256_file(bpath)
        if actual != digest:
            provenance_errors.append(
                f"{label}: {bname} executed binary hash mismatch "
                f"(recorded {digest[:12]} actual {actual[:12]})")
        keymap[bname] = {"path": str(bpath), "sha256": digest}
    return keymap

driver_map = None
if driver:
    driver_map = check_summary_binary_hashes("driver", driver.get("binary_hashes"))
if abba:
    abba_maps = {}
    for label in ("A1", "B1", "B2", "A2"):
        run = (abba.get("runs") or {}).get(label) or {}
        bmap = check_summary_binary_hashes(f"abba {label}", run.get("binary_hashes"))
        if bmap:
            abba_maps[label] = bmap
    if len(abba_maps) == 4:
        rendered = {label: json.dumps(m, sort_keys=True) for label, m in abba_maps.items()}
        if len(set(rendered.values())) != 1:
            provenance_errors.append("abba runs executed different binary hash sets")
    if driver_map and abba_maps:
        first = next(iter(abba_maps.values()))
        if json.dumps(driver_map, sort_keys=True) != json.dumps(first, sort_keys=True):
            provenance_errors.append("driver and abba executed different binary hash sets")

# Passed tests collected from focused logs
passed = set()
for p in sorted(ev.glob("focused-*-tests.tsv")):
    for line in p.read_text(errors="replace").splitlines():
        if line.strip():
            passed.add(line.strip())
for line in (ev / "rust-tests.tsv").read_text(errors="replace").splitlines() if (ev / "rust-tests.tsv").is_file() else []:
    if line.strip():
        passed.add(line.strip())
def test_present(name):
    return any(t == name or t.endswith("::" + name) for t in passed)

driver_checks = {}
if driver:
    for c in driver.get("checks", []):
        driver_checks[c.get("name")] = c.get("ok") is True
fault_checks = {}
if fault:
    for c in fault.get("checks", []):
        fault_checks[c.get("name")] = c.get("ok") is True
legacy_gates = {}
if legacy:
    for g in legacy.get("gates", []):
        legacy_gates[g.get("name")] = g
gate14_cells = (gate14 or {}).get("cells", {})

coverage_spec = {
    "real_runtime_live_deferred_flow": {
        "stages": ["driver"],
        "tests": ["live::real_kvm_live_root_diff_uffd_restore_rollback_content_lease_guard_and_cleanup"],
        "driver_checks": [
            "runtime_lease_refuses_second_server", "double_writer_second_sandbox_refused",
            "create_ok", "start_ok", "guest_ready_marker", "guest_ping",
            "checkpoint_root_ok", "checkpoint_root_receipt", "checkpoint_root_timings",
            "checkpoint_root_quiesce_protocol",
            "checkpoint_root_runtime_compat", "manifest_head_root_depth",
            "checkpoint_root_manifest_dense", "checkpoint_diff_ok",
            "checkpoint_diff_receipt", "checkpoint_diff_timings",
            "checkpoint_diff_quiesce_protocol",
            "manifest_head_diff_depth", "manifest_head_diff_parent",
            "checkpoint_diff_sparse_parent", "rollback_inplace_ok",
            "rollback_inplace_drain_protocol", "rollback_inplace_same_processes",
            "restore_root_ok", "restore_root_receipt",
            "rollback_restore_diff_ok", "rollback_restore_diff_receipt",
            "recover_ok", "restart_recover_ok", "final_no_process_leaks",
        ],
        "fault_checks": [],
        "evidence": ["evidence/runtime-phase2-driver.json", "evidence/driver-check.json"],
    },
    "dual_uffd_restore_rollback_guest_ram_fs_cas": {
        "stages": ["driver"],
        "tests": ["live::real_kvm_live_root_diff_uffd_restore_rollback_content_lease_guard_and_cleanup",
                  "live::real_kvm_p162_reset_replay_restore_open_inode_dev_null_and_python"],
        "driver_checks": [
            "restore_root_dual_uffd_handshakes", "restore_root_old_processes_gone",
            "restore_root_new_process_records", "restore_root_nydusd_status",
            "restore_root_branch_head", "restore_root_guest_ram_exact",
            "rollback_restore_diff_dual_uffd_handshakes",
            "rollback_restore_diff_old_processes_gone",
            "rollback_restore_diff_process_records",
            "rollback_restore_diff_nydusd_status",
            "rollback_restore_diff_guest_ram_exact",
            "stop_no_sandbox_process_leaks", "stop_sockets_and_fifo_removed",
            "stop_writer_lock_free", "stop_no_stale_server_fds",
            "status_burst_no_fd_growth", "status_burst_no_stale_fds",
        ],
        "fault_checks": [],
        "evidence": ["evidence/runtime-phase2-driver.json", "evidence/driver-check.json"],
    },
    "root_swap_guard_pre_post_actual_guest_swap": {
        "stages": ["fault"],
        "tests": [
            "root_proof_tracker_strict_interval_matrix",
            "root_proof_interval_brackets_and_zeroing_window",
            "root_proof_rejects_reversed_or_invalid_pause_context",
            "swap_clean_evidence_sources_golden",
            "live::live_resume_fence_pre_fetch_and_post_fetch_no_capture",
            "live::real_kvm_live_root_guard_kill_during_capture_discards_capture_and_cleans_up",
            "mock_live_checkpoint_quiesce_failure_fences_before_pause",
            "mock_live_checkpoint_lost_pause_response_resumes_and_releases_guest",
            "mock_live_checkpoint_lost_pause_and_resume_failure_tears_down",
            "parked_boundary_detection_is_fresh_consumed_and_vm_bound",
            "claimed_seq_reprint_forces_drain_for_same_and_different_op",
            "fence_land_release_parked_go_resumes_without_go_and_skips_released",
            "pending_recovery_requires_backend_artifact_evidence",
            "recovery_artifact_classifier_uses_store_truth",
            "live_recover_artifact_truth_classification_and_live_capture_preservation",
        ],
        "driver_checks": [],
        "fault_checks": [
            "swap_proof_helper_guest_mapping_present", "swap_proof_initial_guest_swap_zero",
            "swap_proof_pre_clean", "swap_proof_post_clean_control",
            "swap_proof_madvise_pageout_ok", "swap_proof_actual_swap_observed",
            "swap_proof_post_rejected", "swap_proof_pre_rejected_after_swap",
            "swap_proof_identity_mismatch_rejected",
            "swap_proof_zero_pause_seq_rejected",
            "crash_capture_post_proof_rejected", "crash_capture_no_root_commit",
        ],
        "evidence": ["evidence/swapproof.json", "evidence/runtime-phase2-fault.json",
                     "evidence/fault-check.json"],
    },
    "failure_matrix_pending_land_publish_crash_recovery": {
        "stages": ["fault"],
        "tests": [
            "live::live_checkpoint_pending_retry_force_land_and_blocked_boundaries",
            "live::live_land_failures_stop_restore_resolution_and_land_publish_retry",
            "live::live_restart_pending_reconciles_with_cas_truth",
            "live::live_restore_receipts_generation_abort_and_failure_cleanup",
            "live_publish_commit_faults_fence_failed_until_cas_reconcile",
            "live_restore_commit_faults_fence_failed_until_recover",
            "live_land_from_stopped_after_restart_recover_keeps_stopped_and_publishes",
            "publish_never_accepts_no_cas_or_wrong_parent_tree_manifest_compat",
            "publish_reconciles_exact_cas_on_lost_malformed_and_non_200_responses",
            "publish_rejects_valid_200_commit_or_root_disagreeing_with_cas",
            "live::real_kvm_fresh_backend_same_id_land_retry_after_restart",
            "fence_land_release_drain_orders_resume_before_go_and_ack",
            "fence_land_release_failures_tear_down_and_keep_flags_conservative",
            "live::real_kvm_live_go_failure_same_id_land_and_fence_teardown",
            "live::real_kvm_live_parked_boundary_freshness_and_release_immediate_checkpoint",
            "live::real_kvm_live_resume_fault_same_id_land_root_and_diff",
            "live::real_kvm_live_resume_fence_failure_tears_down_without_running",
            "post_fetch_failure_matrix_golden",
            "pending_resolution_matches_same_operation_and_manifest_only",
            "pending_invalidated_lost_or_uncertain_follows_dirty_safety",
            "post_proof_failure_discards_capture_and_forbids_publish",
            "root_pre_proof_failure_rejected_before_capture",
            "deferred_child_dead_lost_land_timeout_and_fake_landed_fail_closed",
            "live_split_args_root_rejects_parent_and_dirty_bitmap",
        ],
        "driver_checks": [],
        "fault_checks": [
            "crash_capture_post_proof_rejected", "crash_capture_status_failed_no_publish",
            "crash_capture_no_vmstate", "crash_capture_stop_ok", "crash_capture_cleanup",
            "missing_uffd_restore_rejected", "missing_uffd_no_lineage_advance",
            "missing_uffd_cleanup", "missing_uffd_writer_lock_free",
            "abort_restore_keeps_running", "abort_restore_same_processes",
            "abort_restore_retry_ok", "abort_restore_cleanup",
        ],
        "evidence": ["evidence/runtime-phase2-fault.json", "evidence/fault-check.json",
                     "evidence/focused-sandbox_runtime_service-tests.tsv",
                     "evidence/focused-sandbox_runtime-tests.tsv",
                     "evidence/focused-sandbox_runtime_capture-tests.tsv"],
    },
    "dirty_prefault_n_write_capture": {
        "stages": ["driver"],
        "tests": [
            "real_parented_diff_sparse_and_prefault_evidence",
            "real_root_capture_dirty_settle_land_and_abort",
            "dirty_union_parse_decode_and_http_helpers",
            "prefault_apply_and_fake_plan_helpers",
        ],
        "driver_checks": [
            "ram_root_pattern_write", "ram_diff_pattern_write", "ram_patterns_distinct",
            "checkpoint_root_quiesce_protocol", "checkpoint_diff_timings",
            "checkpoint_diff_quiesce_protocol", "manifest_head_diff_depth",
            "manifest_head_diff_parent", "checkpoint_diff_sparse_parent",
        ],
        "fault_checks": [],
        "evidence": ["evidence/runtime-phase2-driver.json", "evidence/driver-check.json"],
    },
    "missing_uffd_and_lease_cleanup": {
        "stages": ["driver", "fault"],
        "tests": ["live::live_restore_receipts_generation_abort_and_failure_cleanup"],
        "driver_checks": [
            "runtime_lease_refuses_second_server", "second_server_no_live_socket",
            "double_writer_second_sandbox_refused", "stop_writer_lock_free",
        ],
        "fault_checks": [
            "missing_uffd_restore_rejected", "missing_uffd_no_lineage_advance",
            "missing_uffd_cleanup", "missing_uffd_writer_lock_free",
        ],
        "evidence": ["evidence/runtime-phase2-fault.json", "evidence/fault-check.json"],
    },
    "gate14_runtime_linear_reset": {
        "stages": ["gate14"],
        "tests": [],
        "driver_checks": [],
        "fault_checks": [],
        "gate14": True,
        "evidence": ["evidence/gate14-check.json", "logs/gate14.log"],
    },
    "metrics_instrumentation_abba_compression_labels": {
        "stages": ["driver", "abba"],
        "tests": [],
        "driver_checks": [
            "metrics_pss_available", "metrics_pss_roles", "metrics_store_opens",
            "metrics_split_legs_hash_walk", "compression_label_recorded",
        ],
        "fault_checks": [],
        "metrics": True,
        "evidence": ["evidence/phase2-metrics.json", "evidence/abba.json"],
    },
    "rust_focused_clippy_and_phase1_fs_only_equivalents": {
        "stages": ["focused", "rust", "clippy", "fs_only"],
        "tests": [
            "real::real_kvm_fs_only_lifecycle_checkpoint_rollback_stop_recover",
            "real::real_kvm_kill_stop_truth_and_failed_recover_orphan_cleanup",
            "real::real_kvm_create_persist_failure_sigkill_restart_cleanup",
            "real::real_kvm_start_persist_failure_sigkill_restart_cleanup",
            "live::real_kvm_live_root_diff_uffd_restore_rollback_content_lease_guard_and_cleanup",
            "live::real_kvm_live_root_guard_kill_during_capture_discards_capture_and_cleans_up",
            "live::real_kvm_live_restore_abort_before_stop_keeps_running_and_cleanup",
            "live::real_kvm_live_typed_dax_fc_api_sock_boot_and_checkpoint",
            "live::real_kvm_fresh_backend_same_id_land_retry_after_restart",
            "live::real_kvm_p162_reset_replay_restore_open_inode_dev_null_and_python",
            "live::real_kvm_live_go_failure_same_id_land_and_fence_teardown",
            "live::real_kvm_live_parked_boundary_freshness_and_release_immediate_checkpoint",
            "live::real_kvm_live_resume_fault_same_id_land_root_and_diff",
            "live::real_kvm_live_resume_fence_failure_tears_down_without_running",
        ],
        "driver_checks": [],
        "fault_checks": [],
        "evidence": ["evidence/focused-summary.txt", "evidence/rust-summary.txt",
                     "evidence/clippy-summary.txt"],
    },
    "legacy_regression_only": {
        "stages": ["legacy"],
        "tests": [],
        "driver_checks": [],
        "fault_checks": [],
        "legacy_only": True,
        "evidence": ["evidence/legacy-gates.json"],
    },
}
metrics_ok = bool(metrics and metrics.get("runtime_path_evidence") is True
                  and metrics.get("timings", {}).get("root_checkpoint", {}).get("total_us", 0) > 0
                  and metrics.get("pss", {}).get("sample_count", 0) > 0
                  and metrics.get("store_opens", {}).get("total_store_opens", 0) > 0
                  and isinstance(metrics.get("hash_walk_ms", {}).get("root"), (int, float))
                  and isinstance(metrics.get("hash_walk_ms", {}).get("diff"), (int, float))
                  and metrics.get("compression_labels", {}).get("p162_caveat"))
abba_ok = bool(abba and abba.get("ok") is True
               and abba.get("no_improvement_claim") is True
               and abba.get("runtime_path_evidence") is True
               and abba.get("compression_labels"))
coverage = {}
for req, spec in coverage_spec.items():
    missing = []
    for stage in spec["stages"]:
        info = stages.get(stage)
        if not info or info["status"] != "PASS":
            missing.append(f"stage {stage} status={info['status'] if info else 'MISSING'}")
    for test in spec["tests"]:
        if not test_present(test):
            missing.append(f"test {test}")
    for chk in spec["driver_checks"]:
        if not driver_checks.get(chk):
            missing.append(f"driver check {chk}")
    for chk in spec["fault_checks"]:
        if not fault_checks.get(chk):
            missing.append(f"fault check {chk}")
    if spec.get("gate14"):
        if not (gate14 and gate14.get("ok") is True):
            missing.append("gate14-check not ok")
        for shape in ("linear", "reset"):
            if not any(k.endswith("/" + shape) for k in gate14_cells):
                missing.append(f"gate14 cell {shape}")
        if not (logs / "gate14.log").is_file() or "GATE14_PASS" not in (logs / "gate14.log").read_text(errors="replace"):
            missing.append("gate14 log missing GATE14_PASS")
    if spec.get("metrics"):
        if not metrics_ok:
            missing.append("metrics incomplete")
        if not abba_ok:
            missing.append("ABBA incomplete/failed")
    if spec.get("legacy_only"):
        if not legacy or legacy.get("kind") != "legacy_regression_only" or legacy.get("runtime_path_evidence") is not False:
            missing.append("legacy evidence not marked legacy_regression_only/runtime_path_evidence=false")
        for gname in ("gate31", "gate35", "gate31-process", "gate38"):
            g = legacy_gates.get(gname)
            if not g or g.get("status") != "PASS" or g.get("kind") != "legacy_regression_only" \
                    or g.get("runtime_path_evidence") is not False:
                missing.append(f"legacy gate {gname} not PASS legacy_regression_only")
    coverage[req] = {
        "ok": not missing,
        "missing": missing,
        "stages": spec["stages"],
        "tests": spec["tests"],
        "driver_checks": spec["driver_checks"],
        "fault_checks": spec["fault_checks"],
        "evidence": spec["evidence"],
        "runtime_path_evidence": not spec.get("legacy_only", False),
    }
blockers = []
if pre.get("kvm_ok") == "0":
    blockers.append("KVM missing/not rw")
if pre.get("uffd_ok") == "0":
    blockers.append("userfaultfd missing/not rw")
for stage, info in stages.items():
    if stage == "summary":
        continue
    if info["status"] in ("FAIL", "PARTIAL", "BLOCKED"):
        blockers.append(f"stage {stage} {info['status']}: {info['note']}")
for req, info in coverage.items():
    if not info["ok"]:
        blockers.append(f"coverage {req} missing: {info['missing']}")
if not metrics_ok:
    blockers.append("metrics collection incomplete/missing (driver timings/PSS/store-open/hash_walk/compression labels)")
if not abba_ok:
    blockers.append("ABBA verification incomplete/failed")
if driver and driver.get("result") != "pass":
    blockers.append(f"driver failed: {driver.get('error')}")
if fault and fault.get("result") != "pass":
    blockers.append(f"fault driver failed: {fault.get('error')}")
if not (gate14 and gate14.get("ok") is True):
    blockers.append("gate14 Runtime linear/reset verification failed/missing")
for err in provenance_errors:
    blockers.append(f"binary provenance: {err}")
for miss in fixture_missing:
    blockers.append(f"fixture hash missing: {miss}")
core_stages = ["preflight", "build", "focused", "rust", "clippy", "driver", "fault",
               "gate14", "legacy", "fs_only", "abba", "selftest"]
all_core_pass = all(stages.get(s, {}).get("status") == "PASS" for s in core_stages)
runtime_evidence = bool(stages.get("driver", {}).get("status") == "PASS"
                        and stages.get("fault", {}).get("status") == "PASS"
                        and stages.get("gate14", {}).get("status") == "PASS")
summary = {
    "schema_version": "phase2-acceptance-summary-v1",
    "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    "evidence_root": str(B),
    "runner": "scripts/gate51-sandbox-runtime-phase2.sh",
    "preflight": pre,
    "stages": stages,
    "test_summaries": {
        k: (ev / f"{k}-summary.txt").read_text().strip()
        for k in ("rust", "clippy") if (ev / f"{k}-summary.txt").is_file()
    },
    "focused": {
        "summary": (ev / "focused-summary.txt").read_text().strip()
        if (ev / "focused-summary.txt").is_file() else None,
        "passed_tests": len(passed),
        "real_kvm_tests": sum(1 for t in passed if t.startswith(("real::real_kvm_", "live::real_kvm_"))),
    },
    "driver": {
        "result": driver.get("result") if driver else None,
        "checks": len(driver.get("checks", [])) if driver else 0,
        "summary": "evidence/runtime-phase2-driver.json",
        "metrics": "evidence/phase2-metrics.json",
        "check": driver_check,
        "timings": driver.get("timings") if driver else None,
        "guest": driver.get("guest") if driver else None,
        "compression_labels": driver.get("compression_labels") if driver else None,
    },
    "fault": {
        "result": fault.get("result") if fault else None,
        "checks": len(fault.get("checks", [])) if fault else 0,
        "summary": "evidence/runtime-phase2-fault.json",
        "check": fault_check,
        "swap_proof": fault.get("swap_proof") if fault else None,
    },
    "gate14": gate14,
    "metrics_ok": metrics_ok,
    "metrics": metrics,
    "abba": abba,
    "abba_ok": abba_ok,
    "legacy_gates": legacy,
    "legacy_gates_note": "legacy gates are legacy_regression_only and are not Runtime-path evidence; gate9c/9d/9e/10/12 were not run (uninitialized thirdparty submodules / QEMU fabric prerequisites); Phase 1 fs_only equivalents are re-run by the fs_only stage and also covered by focused/rust",
    "provenance": {
        "ok": not provenance_errors,
        "errors": provenance_errors,
        "files": provenance_files,
        "immutable_bin_dir": str(immutable_bin_dir),
    },
    "coverage": coverage,
    "blockers": blockers,
    "runtime_path_evidence_claimed": runtime_evidence,
    "phase2_claimed": bool(all_core_pass and not blockers and runtime_evidence),
    "phase3_claimed": False,
    "notes": [
        "Runtime-path evidence: real Runtime live_deferred driver (driver stage), real fault matrix + actual swapped guest_mem production proof observation (fault stage), Runtime-backed gate14 linear,reset (gate14 stage), and real-KVM Rust suites (focused/rust).",
        "Legacy gates gate31/gate35/gate31-process/gate38 are regression-only (runtime_path_evidence=false), never Runtime-path evidence.",
        "Metrics: Runtime receipt timings, per-capture split legs (hash_walk etc.) through the immutable memsnap instrumentation shim, 50 ms PSS by role, strace store opens, compression labels; ABBA toggles external instrumentation only. No performance improvement is claimed; p162 uncompressed RefCache caveat retained.",
        "No Phase 3 fork/family/pool work or claim.",
        "Swapproof uses an actual swappable /memfd:guest_mem mapping (MADV_PAGEOUT) and production observe_guest_smaps_swap_proof; host-global swap is recorded only as context and never used as proof.",
    ],
    "unmet_items": sorted({b for b in blockers}),
}
(ev / "phase2-acceptance-summary.json").write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n")
lines = ["# Phase 2 acceptance summary", "",
         f"Evidence root: `{B}`", f"Source base: `{pre.get('source_base', 'unknown')}` branch `{pre.get('branch', 'unknown')}`", "",
         "| stage | status | rc | note |", "|---|---|---|---|"]
for name, info in stages.items():
    note = info["note"].replace("|", "\\|")
    lines.append(f"| {name} | {info['status']} | {info['rc']} | {note} |")
if driver:
    tm = driver.get("timings", {})
    lines += ["", "## Real Runtime live_deferred driver",
              f"- result={driver.get('result')} checks={len(driver.get('checks', []))} evidence=`evidence/runtime-phase2-driver.json`"]
    for block in ("root_checkpoint", "diff_checkpoint", "rollback_inplace", "restore_root", "rollback_restore_diff"):
        t = tm.get(block, {})
        lines.append(f"- {block}: total_us={t.get('total_us')} quiesce_us={t.get('quiesce_us', '-')} "
                     f"pause_us={t.get('pause_us', '-')} "
                     f"capture_us={t.get('capture_us', '-')} land_us={t.get('land_us', '-')} "
                     f"serve_us={t.get('serve_us', '-')} load_us={t.get('load_us', '-')}")
    lines.append(f"- guest: {json.dumps(driver.get('guest'))}")
    lines.append(f"- compression labels: {json.dumps(driver.get('compression_labels'))}")
    if metrics:
        pss = metrics.get("pss") or {}
        roles = pss.get("role_stats", {})
        lines.append("- PSS peak by role: " + ", ".join(
            f"{role}={roles.get(role, {}).get('pss_peak_bytes')}"
            for role in ("runtime", "nydusd", "firecracker", "memsnap")))
        so = metrics.get("store_opens") or {}
        lines.append(f"- store_opens={so.get('total_store_opens')} by_role={json.dumps(so.get('by_role'))}")
        lines.append(f"- hash_walk_ms={json.dumps(metrics.get('hash_walk_ms'))}")
if fault:
    lines += ["", "## Real fault matrix",
              f"- result={fault.get('result')} checks={len(fault.get('checks', []))} evidence=`evidence/runtime-phase2-fault.json`",
              f"- swap proof: {json.dumps((fault.get('swap_proof') or {}).get('guest_swap_kib_after'))} guest swap KiB; source=guest_smaps"]
if gate14:
    lines += ["", "## Gate14 Runtime-backed linear,reset",
              f"- ok={gate14.get('ok')} cells={json.dumps(sorted(gate14_cells))} runtime_adapter=true legacy_file_baseline=false"]
if abba:
    lines += ["", "## Instrumentation off/on ABBA (no performance claim)",
              f"- ok={abba.get('ok')} no_improvement_claim={abba.get('no_improvement_claim')}",
              f"- medians={json.dumps(abba.get('medians'))}"]
if legacy:
    lines += ["", "## Legacy gates (legacy_regression_only, NOT Runtime-path evidence)"]
    for gname, g in legacy_gates.items():
        lines.append(f"- {gname}: {g.get('status')} ({g.get('pass_line','')})")
lines += ["", "## Coverage"]
for req, info in coverage.items():
    lines.append(f"- {req}: {'pass' if info['ok'] else 'MISSING ' + str(info['missing'])}")
lines += ["", "## Binary provenance",
          f"- ok={not provenance_errors} immutable_bin_dir=`{immutable_bin_dir}` files={json.dumps(provenance_files, sort_keys=True)}"]
for err in provenance_errors:
    lines.append(f"- ERROR: {err}")
if blockers:
    lines += ["", "## Blockers / unmet items"]
    for b in blockers:
        lines.append(f"- {b}")
lines += ["", "No Phase 3 work or claim is made."]
(ev / "phase2-acceptance-summary.md").write_text("\n".join(lines) + "\n")
print("\n".join(lines))
if provenance_errors:
    print(json.dumps({"provenance_ok": False, "errors": provenance_errors}, indent=2))
    raise SystemExit(1)
PY
  if [[ $vrc -eq 0 ]]; then
    write_status summary PASS 0 "see $EVIDENCE/phase2-acceptance-summary.json / .md"
  else
    write_status summary FAIL "$vrc" "summary generator failed rc=$vrc"
  fi
}

stage_selftest() {
  local root="$B/selftest"
  local tsv="$EVIDENCE/selftest.tsv"
  rm -rf "$root"
  mkdir -p "$root" "$EVIDENCE"
  : > "$tsv"
  local script
  script=$(readlink -f "${BASH_SOURCE[0]}")
  local failures=0 ok rc d
  local real_py=/usr/bin/python3
  [[ -x $real_py ]] || real_py=$(command -v python3)
  make_copy_fixture() {
    local dir=$1
    "$real_py" - "$dir" <<'PYCOPY'
import hashlib, os, pathlib, sys
root = pathlib.Path(sys.argv[1])
tb = root / "tools" / "bin"
ev = root / "evidence"
tb.mkdir(parents=True, exist_ok=True)
ev.mkdir(parents=True, exist_ok=True)
names = ["agentvfs-sandbox", "nydusd", "agentvfs-repo", "store_dump", "memsnap", "firecracker"]
lines = ["name\tsource_path\tsource_inode\tcopy_path\tcopy_inode\tlinks\tsha256"]
hashes = []
for i, name in enumerate(names):
    path = tb / name
    path.write_bytes(f"copy-payload-{name}-{i}\n".encode())
    os.chmod(path, 0o555)
    st = path.lstat()
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    source = root / "mutable-target" / "debug" / name  # intentionally absent/mutable
    lines.append("\t".join([name, str(source), str(900000 + i), str(path), str(st.st_ino), "1", digest]))
    hashes.append(f"{digest}  {path}")
(ev / "binary-copies.tsv").write_text("\n".join(lines) + "\n")
(ev / "binary-hashes.txt").write_text("\n".join(hashes) + "\n")
PYCOPY
  }
  # 1) invalid stage returns 2 while summary still runs
  d="$root/invalid"
  mkdir -p "$d"
  rc=0
  (PHASE2_BASE="$d" bash "$script" summary __review_invalid_stage__) >"$root/invalid.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 2 ]] || ok=0
  grep -q 'unknown stage: __review_invalid_stage__' "$root/invalid.log" || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  [[ -f $d/evidence/phase2-acceptance-summary.md ]] || ok=0
  printf 'invalid_stage\t2\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 2) FAIL stage propagates rc and continues to summary
  d="$root/rust-fail"
  mkdir -p "$d/bin"
  printf '#!/bin/sh\necho selftest-cargo-fail >&2\nexit 7\n' > "$d/bin/cargo"
  chmod +x "$d/bin/cargo"
  rc=0
  (PHASE2_BASE="$d" PATH="$d/bin:$PATH" bash "$script" rust summary) >"$root/rust-fail.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 7 ]] || ok=0
  [[ $(cut -f1 "$d/status/rust.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/rust.status" 2>/dev/null) == 7 ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  grep -q 'continuing requested stages' "$root/rust-fail.log" || ok=0
  "$real_py" - "$d/evidence/phase2-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["rust"]["status"] == "FAIL", doc["stages"]["rust"]
assert any(b.startswith("stage rust FAIL:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'rust_fail\t7\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 3) missing P0 prerequisite is BLOCKED (not PASS) and exits 0
  d="$root/preflight-blocked"
  mkdir -p "$d"
  rc=0
  (PHASE2_BASE="$d" PHASE2_P0="$d/no-p0" bash "$script" preflight summary) >"$root/preflight-blocked.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 0 ]] || ok=0
  [[ $(cut -f1 "$d/status/preflight.status" 2>/dev/null) == BLOCKED ]] || ok=0
  grep -q 'missing prerequisite\|missing:' "$d/status/preflight.status" 2>/dev/null || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  "$real_py" - "$d/evidence/phase2-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["preflight"]["status"] == "BLOCKED", doc["stages"]["preflight"]
assert any(b.startswith("stage preflight BLOCKED:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'preflight_blocked\t0\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 4) driver with missing prerequisite is BLOCKED, not FAIL
  d="$root/driver-blocked"
  mkdir -p "$d"
  rc=0
  (PHASE2_BASE="$d" PHASE2_P0="$d/no-p0" bash "$script" driver summary) >"$root/driver-blocked.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 0 ]] || ok=0
  [[ $(cut -f1 "$d/status/driver.status" 2>/dev/null) == BLOCKED ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  "$real_py" - "$d/evidence/phase2-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["driver"]["status"] == "BLOCKED", doc["stages"]["driver"]
assert any(b.startswith("stage driver BLOCKED:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'driver_blocked\t0\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 5) driver execution success + verification failure records rc=1, not 0
  d="$root/driver-verify-fail"
  mkdir -p "$d/bin" "$d/fake-target/debug" "$d/tools"
  for b in agentvfs-sandbox nydusd agentvfs-repo store_dump memsnap; do
    printf '#!/bin/sh\nexit 0\n' > "$d/fake-target/debug/$b"
    chmod +x "$d/fake-target/debug/$b"
  done
  printf '#!/bin/sh\nexit 0\n' > "$d/fake-fc"
  chmod +x "$d/fake-fc"
  cat > "$d/bin/python3" <<PYSH
#!/bin/bash
if [[ \$# -gt 0 && \$1 == *runtime_phase2_driver.py ]]; then
  base=""; short=""; sandbox=""; nydusd=""; fc=""; ms=""; msd=""; sd=""
  shift
  while ((\$#)); do
    case "\$1" in
      --base) base=\$2; shift 2;;
      --short-root) short=\$2; shift 2;;
      --sandbox) sandbox=\$2; shift 2;;
      --nydusd) nydusd=\$2; shift 2;;
      --firecracker) fc=\$2; shift 2;;
      --memsnap) ms=\$2; shift 2;;
      --memsnap-driver) msd=\$2; shift 2;;
      --store-dump) sd=\$2; shift 2;;
      --p0|--metrics) shift 2;;
      *) shift;;
    esac
  done
  mkdir -p "\$base"
  h_sandbox=\$(sha256sum "\$sandbox" | awk '{print \$1}')
  h_nydusd=\$(sha256sum "\$nydusd" | awk '{print \$1}')
  h_fc=\$(sha256sum "\$fc" | awk '{print \$1}')
  h_ms=\$(sha256sum "\$ms" | awk '{print \$1}')
  h_msd=\$(sha256sum "\$msd" | awk '{print \$1}')
  h_sd=\$(sha256sum "\$sd" | awk '{print \$1}')
  cat > "\$base/summary.json" <<JSON
{
  "schema_version": "phase2-runtime-driver-v1",
  "result": "pass",
  "base": "\$base",
  "binary_hashes": {
    "agentvfs-sandbox": {"path": "\$sandbox", "sha256": "\$h_sandbox"},
    "nydusd": {"path": "\$nydusd", "sha256": "\$h_nydusd"},
    "firecracker": {"path": "\$fc", "sha256": "\$h_fc"},
    "memsnap": {"path": "\$ms", "sha256": "\$h_ms"},
    "memsnap_driver": {"path": "\$msd", "sha256": "\$h_msd"},
    "store_dump": {"path": "\$sd", "sha256": "\$h_sd"}
  },
  "checks": [{"name": "create_ok", "ok": true}],
  "timings": {},
  "metrics": {"instrumentation": true, "pss": null, "store_opens": null, "split_legs": null},
  "leaks": {},
  "guest": {},
  "compression_labels": {}
}
JSON
  exit 0
fi
exec $real_py "\$@"
PYSH
  chmod +x "$d/bin/python3"
  rc=0
  (PHASE2_BASE="$d" CARGO_TARGET_DIR="$d/fake-target" FC_BIN="$d/fake-fc" \
    PATH="$d/bin:$PATH" bash "$script" driver summary) >"$root/driver-verify-fail.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/driver.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/driver.status" 2>/dev/null) == 1 ]] || ok=0
  grep -q 'verify_rc=1' "$d/status/driver.status" 2>/dev/null || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  "$real_py" - "$d/evidence/phase2-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["driver"]["status"] == "FAIL", doc["stages"]["driver"]
assert doc["stages"]["driver"]["rc"] == 1, doc["stages"]["driver"]
assert any(b.startswith("stage driver FAIL:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'driver_verify_fail\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 6) Rust execution rc=0 with insufficient passed count persists FAIL rc=1
  d="$root/rust-count-insufficient"
  mkdir -p "$d/bin"
  cat > "$d/bin/cargo" <<'SH'
#!/bin/sh
cat <<'OUT'
test result: ok. 39 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
OUT
exit 0
SH
  chmod +x "$d/bin/cargo"
  rc=0
  (PHASE2_BASE="$d" PATH="$d/bin:$PATH" bash "$script" rust summary) >"$root/rust-count-insufficient.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/rust.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/rust.status" 2>/dev/null) == 1 ]] || ok=0
  grep -q 'STAGE rust: FAIL (rc=1)' "$root/rust-count-insufficient.log" || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  "$real_py" - "$d/evidence/phase2-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["rust"]["status"] == "FAIL", doc["stages"]["rust"]
assert doc["stages"]["rust"]["rc"] == 1, doc["stages"]["rust"]
assert any(b.startswith("stage rust FAIL:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'rust_count_insufficient\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 7) summary rejects a current execution-file hash mismatch (must FAIL)
  d="$root/provenance-mismatch"
  mkdir -p "$d/tools" "$d/evidence"
  printf 'payload\n' > "$d/payload.bin"
  bad=$(printf '%064d' 0)
  printf '%s  %s\n' "$bad" "$d/payload.bin" > "$d/evidence/driver-exec-hashes.txt"
  rc=0
  (PHASE2_BASE="$d" bash "$script" summary) >"$root/provenance-mismatch.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/summary.status" 2>/dev/null) == 1 ]] || ok=0
  "$real_py" - "$d/evidence/phase2-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["provenance"]["ok"] is False, doc["provenance"]
assert any("sha256 mismatch" in e for e in doc["provenance"]["errors"]), doc["provenance"]
assert any(b.startswith("binary provenance:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'provenance_mismatch\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 8) harness opt-in hook preserves legacy default and selects RuntimeFcAdapter only when set
  local legacy_name runtime_name
  legacy_name=$(cd "$ROOT" && env -u AGENTSTATE_RUNTIME_ADAPTER "$real_py" -c \
    "import sys; sys.path.insert(0,'benchmarks/agent-state'); import harness; print(harness.ADAPTERS['agentvfs-fc'].__name__)" 2>>"$root/hook.log")
  runtime_name=$(cd "$ROOT" && AGENTSTATE_RUNTIME_ADAPTER=1 "$real_py" -c \
    "import sys; sys.path.insert(0,'benchmarks/agent-state'); import harness; print(harness.ADAPTERS['agentvfs-fc'].__name__)" 2>>"$root/hook.log")
  ok=1
  [[ $legacy_name == FcAgentvfsAdapter ]] || ok=0
  [[ $runtime_name == RuntimeFcAdapter ]] || ok=0
  printf 'runtime_adapter_hook\t0\t%s\t%s\n' "${legacy_name}/${runtime_name}" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 9) summary rejects corrupted fixture digest (provenance failure, no claim)
  d="$root/fixture-digest-mismatch"
  mkdir -p "$d/tools" "$d/evidence"
  printf 'fixture-payload\n' > "$d/fixture.bin"
  bad=$(printf '%064d' 0)
  printf '%s  %s\n' "$bad" "$d/fixture.bin" > "$d/evidence/fixture-hashes.txt"
  rc=0
  (PHASE2_BASE="$d" bash "$script" summary) >"$root/fixture-digest-mismatch.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/summary.status" 2>/dev/null) == 1 ]] || ok=0
  "$real_py" - "$d/evidence/phase2-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["provenance"]["ok"] is False, doc["provenance"]
assert any("fixture-hashes.txt" in e and "sha256 mismatch" in e for e in doc["provenance"]["errors"]), doc["provenance"]
assert any(b.startswith("binary provenance:") for b in doc["blockers"]), doc["blockers"]
assert doc["phase2_claimed"] is False, doc["phase2_claimed"]
PY
  printf 'fixture_digest_mismatch\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 10) summary validates binary-copy manifest membership/destination/hash/mode/links/independence
  d="$root/binary-copy-mismatch"
  make_copy_fixture "$d"
  rc=0
  (PHASE2_BASE="$d" bash "$script" summary) >"$root/binary-copy-mismatch-valid.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 0 ]] || ok=0
  "$real_py" - "$d/evidence/phase2-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["provenance"]["ok"] is True, doc["provenance"]
assert "binary-copies.tsv" in doc["provenance"]["files"], doc["provenance"]["files"]
PY
  "$real_py" - "$d" <<'PY' || ok=0
import os, pathlib, sys
root = pathlib.Path(sys.argv[1])
ev = root / "evidence"
tb = root / "tools" / "bin"
lines = (ev / "binary-copies.tsv").read_text().splitlines()
rows = [l.split("\t") for l in lines[1:]]
zm = "0" * 64
for row in rows:
    name = row[0]
    if name == "agentvfs-sandbox":
        row[6] = zm
        os.chmod(tb / name, 0o2555)  # setgid special bit on base 0555
    elif name == "nydusd":
        row[3] = str(root / "wrong-destination" / name)
    elif name == "agentvfs-repo":
        row[2] = row[4]
        os.chmod(tb / name, 0o1555)  # sticky special bit on base 0555
    elif name == "store_dump":
        row[5] = "2"
        os.link(tb / name, root / "extra-hardlink")
        os.chmod(tb / name, 0o644)  # plain writable mode
    elif name == "memsnap":
        os.chmod(tb / name, 0o4555)  # setuid special bit on base 0555
    elif name == "firecracker":
        (tb / name).unlink()
        os.symlink(str(tb / "agentvfs-sandbox"), tb / name)
(ev / "binary-copies.tsv").write_text(lines[0] + "\n" + "\n".join("\t".join(r) for r in rows) + "\n")
PY
  rc=0
  (PHASE2_BASE="$d" bash "$script" summary) >"$root/binary-copy-mismatch.log" 2>&1 || rc=$?
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/summary.status" 2>/dev/null) == 1 ]] || ok=0
  "$real_py" - "$d/evidence/phase2-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
errs = "\n".join(doc["provenance"]["errors"])
assert doc["provenance"]["ok"] is False, doc["provenance"]
for needle in ("copy sha256 mismatch", "!= expected destination", "source_inode equals copy_inode",
               "recorded links 2 != 1", "copy link count 2 != 1", "copy mode 0o644 != 0o555",
               "copy mode 0o4555 != 0o555", "copy mode 0o2555 != 0o555",
               "copy mode 0o1555 != 0o555", "copy is a symlink for firecracker"):
    assert needle in errs, (needle, errs)
assert any(b.startswith("binary provenance:") for b in doc["blockers"]), doc["blockers"]
assert doc["phase2_claimed"] is False, doc["phase2_claimed"]
PY
  printf 'binary_copy_mismatch\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 11) summary rejects malformed binary-copy manifest (header/row/membership)
  d="$root/binary-copy-malformed"
  make_copy_fixture "$d"
  "$real_py" - "$d" <<'PY' || ok=0
import pathlib, sys
ev = pathlib.Path(sys.argv[1]) / "evidence"
lines = (ev / "binary-copies.tsv").read_text().splitlines()
bad = ["malformed-header"] + lines[2:-1] + ["short\trow"]
(ev / "binary-copies.tsv").write_text("\n".join(bad) + "\n")
PY
  rc=0
  (PHASE2_BASE="$d" bash "$script" summary) >"$root/binary-copy-malformed.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/summary.status" 2>/dev/null) == 1 ]] || ok=0
  "$real_py" - "$d/evidence/phase2-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
errs = "\n".join(doc["provenance"]["errors"])
assert doc["provenance"]["ok"] is False, doc["provenance"]
assert "binary-copies.tsv: malformed header" in errs, errs
assert "malformed row" in errs, errs
assert "missing required row for firecracker" in errs, errs
assert any(b.startswith("binary provenance:") for b in doc["blockers"]), doc["blockers"]
assert doc["phase2_claimed"] is False, doc["phase2_claimed"]
PY
  printf 'binary_copy_malformed\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  local cases
  cases=$(wc -l < "$tsv" | tr -d ' ')
  if [[ $failures -eq 0 ]]; then
    write_status selftest PASS 0 "cases=$cases failures=0 evidence=$tsv"
  else
    write_status selftest FAIL 1 "cases=$cases failures=$failures evidence=$tsv"
  fi
}

sweep_runner_processes() {
  local proc pid comm cmd
  for proc in /proc/[0-9]*; do
    pid=${proc#/proc/}
    [[ $pid == "$$" ]] && continue
    comm=$(cat "$proc/comm" 2>/dev/null || true)
    case "$comm" in
      nydusd|firecracker|agentvfs-sandbo|agentvfs-sandbox|agentvfs-repo|memsnap) ;;
      *) continue ;;
    esac
    cmd=$(tr '\0' ' ' <"$proc/cmdline" 2>/dev/null || true)
    case "$cmd" in
      *"$B"*|*"$TMP"*) kill -9 "$pid" 2>/dev/null || true ;;
    esac
  done
}

cleanup_runner() {
  sweep_runner_processes
}
trap cleanup_runner EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

run_stage() {
  case "$1" in
    preflight) resolve_p0 || true; resolve_fc || true; prepare_tools || true; export_common_env; stage_preflight ;;
    build) resolve_fc || true; prepare_tools || true; export_common_env; stage_build ;;
    focused) resolve_p0 || true; resolve_fc || true; prepare_tools || true; export_common_env; stage_focused ;;
    rust) resolve_fc || true; prepare_tools || true; export_common_env; stage_rust ;;
    clippy) export_common_env; stage_clippy ;;
    driver) resolve_p0 || true; resolve_fc || true; prepare_tools || true; export_common_env; stage_driver ;;
    fault) resolve_p0 || true; resolve_fc || true; prepare_tools || true; export_common_env; stage_fault ;;
    gate14) resolve_p0 || true; resolve_fc || true; prepare_tools || true; export_common_env; stage_gate14 ;;
    legacy) resolve_p0 || true; resolve_fc || true; prepare_tools || true; export_common_env; stage_legacy ;;
    fs_only) resolve_p0 || true; resolve_fc || true; prepare_tools || true; export_common_env; stage_fs_only ;;
    abba) resolve_p0 || true; resolve_fc || true; prepare_tools || true; export_common_env; stage_abba ;;
    summary) export_common_env; stage_summary ;;
    selftest) export_common_env; stage_selftest ;;
    *)
      echo "unknown stage: $1" >&2
      log "ERROR unknown stage: $1"
      return 2 ;;
  esac
}

main() {
  local stages=("$@")
  if [[ ${#stages[@]} -eq 0 || ${stages[0]} == all ]]; then
    stages=(preflight build focused rust clippy driver fault gate14 legacy fs_only abba selftest summary)
    rm -rf "$STATUS" "$OUT" "$EVIDENCE" "$LOGS"
    mkdir -p "$STATUS" "$OUT" "$EVIDENCE" "$LOGS" "$TARGET" "$TMP" "$SOCKETS" "$TOOLS" "$TOOLS_BIN" "$FIXTURE" "$FC_TEST_ROOT" "$FC_LIVE_ROOT"
  fi
  write_driver_script
  write_fault_driver_script
  resolve_p0 || true
  resolve_fc || true
  prepare_tools || true
  export_common_env
  local overall=0 stage_rc=0 s
  for s in "${stages[@]}"; do
    [[ $s == all ]] && continue
    run_stage "$s"
    stage_rc=$?
    if [[ $stage_rc -ne 0 ]]; then
      if [[ $overall -eq 0 ]]; then overall=$stage_rc; fi
      log "FAILURE stage $s exited $stage_rc (continuing requested stages)"
    fi
  done
  log "done: $B (exit=$overall)"
  return "$overall"
}

main "$@"
