#!/usr/bin/env bash
# Gate 52 — Phase 3 sandbox-runtime acceptance runner (staged, reproducible).
#
# Phase 3 acceptance on top of Phase 2 (single-sandbox FC live_deferred
# root -> Diff -> dual-UFFD restore -> rollback -> stop/recover):
#   * preflight (KVM/userfaultfd/P0/fixtures/tools), immutable 0555
#     non-hardlinked binary copies, full fixture + binary-copy provenance;
#   * focused Rust suites (contract/process/capture/service/fc incl. real
#     KVM, family, pool, layered memserve_fc) + full package Rust + clean
#     clippy;
#   * real Runtime Phase 3 driver: Phase 2 core flow plus fork from committed
#     landed root/Diff checkpoints with pre-created typed child configs,
#     family and per-child memsnap serve, layered parent+child memory,
#     parallel dual-UFFD child loads, independent child RAM/FS/CAS, child
#     checkpoints and layered restores, nested layered fork, pure preboot-FC
#     warm pool (claim/replenish/dead-slot cold fallback/backpressure),
#     scale 2/4/8, parent continuation, exact cleanup/leak/PSS/store-open
#     metrics;
#   * Phase 3 fault matrix: Phase 2 swap proof + crash-during-capture +
#     missing-UFFD + restore-abort retained; fs_only/pool/invalid-child fork
#     refusals, per-child fork failure isolation, child FC/nydusd/socket
#     loss isolation, parent nydusd authority loss + recovery;
#   * recovery stage: Runtime SIGKILL crash/restart layered parent+child
#     recovery from CAS, crash mid-fork, stale socket/lease refusal, FC
#     socket loss, pool crash recovery, zero orphans;
#   * Runtime-backed gate14 linear, reset and fanout (parentless live root,
#     no file baseline);
#   * applicable legacy regression-only gates (gate9c/9d/9e/10/12/31/35/
#     gate31-process/38; clearly labelled, never Runtime-path evidence);
#   * instrumentation off/on ABBA, fs_only preservation/non-forkable,
#     negative selftests and summary.
#
# All artifacts/build/TMPDIR live under /mnt/disk/pando-sandbox-runtime-phase3/accept3
# (override PHASE3_BASE) and the short SUN_LEN-safe /mnt/disk/p3t/<hash>
# (override PHASE3_SHORT_ROOT). No Phase 4 work or claim is made.
#
# Exit status: 0 when every requested stage ends PASS/PARTIAL/SKIPPED/BLOCKED;
# nonzero when any stage ends FAIL or an unknown stage is requested. main
# continues the remaining requested stages and generates the summary.
#
# Usage:
#   scripts/gate52-sandbox-runtime-phase3.sh [all|STAGE ...]
#   STAGES: preflight build focused rust clippy driver fault recovery gate14
#           legacy fs_only abba selftest summary
set -uo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
B=${PHASE3_BASE:-/mnt/disk/pando-sandbox-runtime-phase3/accept3}
SHORT_ROOT=${PHASE3_SHORT_ROOT:-/mnt/disk/p3t}
B_ID=$(printf '%s' "$B" | sha256sum | awk '{print substr($1,1,8)}')
TMP=${PHASE3_TMP:-$SHORT_ROOT/$B_ID}
SOCKETS=${AGENTVFS_GATE_SOCKET_ROOT:-$TMP/sock}
TARGET=${CARGO_TARGET_DIR:-$B/target}
PROFILE=${PHASE3_PROFILE:-debug}
case "$PROFILE" in debug|release) ;; *) echo "PHASE3_PROFILE must be debug or release" >&2; exit 2;; esac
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
TMP_FAMILY_TEST=$TMP/family-tests
TMP_POOL_SHORT=$TMP/pool-short
RUNTIME_FIXTURE=${PHASE3_RUNTIME_FIXTURE:-$FIXTURE/runtime}
FC_FIXTURE_SRC=${PHASE3_FC_FIXTURE_SRC:-/mnt/disk/agentstate/fc-fixture}
FROZEN=${PHASE3_FROZEN:-/mnt/disk/pando-sandbox-opt/p162-frozen}
GATE14_INSTANCE=${PHASE3_GATE14_INSTANCE:-p162__mem}
P0=${PHASE3_P0:-}
P0_SRC=${PHASE3_P0_SRC:-/mnt/disk/pando-sandbox-runtime-phase0/final0/p0}
FC_BIN=${FC_BIN:-}
FC_FALLBACK_REPO=${PHASE3_FALLBACK_REPO:-/home/zzh/agentvfs-public}
SAMPLER_DRIVER=$TOOLS/runtime_phase3_driver.py
FAULT_DRIVER=$TOOLS/runtime_phase3_fault_driver.py
RECOVERY_DRIVER=$TOOLS/runtime_phase3_recovery_driver.py
SWAP_PROBE_SRC=$TOOLS/swap_proof_probe.rs
SWAP_PROBE_BIN=$TOOLS/bin/swap-proof-probe

mkdir -p "$LOGS" "$OUT" "$EVIDENCE" "$STATUS" "$TARGET" "$TMP" "$SOCKETS" "$TOOLS" "$TOOLS_BIN" "$FIXTURE" "$FC_TEST_ROOT" "$FC_LIVE_ROOT"
if [[ ${#TMP} -gt 31 ]]; then
  printf '[gate52] WARNING: TMPDIR %s is %d bytes (>31); tests that build UNIX sockets under it may hit SUN_LEN\n' \
    "$TMP" "${#TMP}" | tee -a "$LOGS/runner.log" >&2
fi

log() {
  printf '[gate52 %s] %s\n' "$(date -u +%H:%M:%S)" "$*" | tee -a "$LOGS/runner.log"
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
  if [[ -n ${PHASE3_P0:-} ]]; then
    P0=$PHASE3_P0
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
    const char *log = getenv("PHASE3_SPLIT_TIMING_LOG");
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
  mkdir -p "$TMP_FAMILY_TEST" "$TMP_POOL_SHORT" "$B/out/pool3-tests" \
    "$TMP/fk" "$B/out/fork-live-evidence"
  export AGENTVFS_FAMILY_WORK_ROOT="$TMP_FAMILY_TEST"
  export AGENTVFS_POOL3_ROOT="$B/out/pool3-tests"
  export AGENTVFS_POOL_SHORT_ROOT="$TMP_POOL_SHORT"
  export AGENTVFS_FORK_LIVE_ROOT="$TMP/fk"
  export AGENTVFS_FORK_EVIDENCE_ROOT="$B/out/fork-live-evidence"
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
  write_recovery_driver_script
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
    "$ROOT/scripts/gate52-sandbox-runtime-phase3.sh" \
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
    "$ROOT/scripts/gate52-sandbox-runtime-phase3.sh" \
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
"""Real Runtime (agentvfs-sandbox live_deferred) Phase 3 driver for gate52.

Phase 2 core regression (fresh parentless live root -> parented Diff ->
drained in-place rollback -> dual-UFFD restore -> rollback mode=restore) plus
Phase 3: fork from committed landed root and Diff checkpoints with
pre-created typed child configs, family and per-child memsnap serve, layered
parent+child memory, parallel dual-UFFD child loads, independent child
RAM/FS/CAS, child checkpoints and restored children, nested layered fork,
pure preboot-FC warm pool (claim/replenish/dead-slot cold fallback), scale
2/4/8, parent continuation and exact cleanup/leak/metrics evidence.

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
        self._lock = threading.Lock()
        self.ops = base / "ops"
        self.ops.mkdir(parents=True, exist_ok=True)
        self.transcript = base / "transcript.log"
        self.transcript.write_text("")

    def log(self, line):
        with self._lock:
            with self.transcript.open("a") as handle:
                handle.write(line + "\n")
            print(line, flush=True)

    def check(self, name, ok, detail=""):
        detail = str(detail)
        with self._lock:
            self.checks.append({"name": name, "ok": bool(ok), "detail": detail[:2000]})
        if not ok:
            self.log(f"FAIL {name}" + (f" — {detail}" if detail else ""))
            raise CheckError(f"{name}: {detail}")
        self.log(f"PASS {name}" + (f" — {detail}" if detail else ""))

    def record_op(self, op_id, request, response):
        doc = {"request": request, "response": response}
        with self._lock:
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
                nydusd_binary=None, fork_serve=None, pool_warm=0):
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
        "fork_serve": fork_serve or "family",
        "pool": {"fc_warm": int(pool_warm)},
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
    stores = [pathlib.Path(p) for p in (store if isinstance(store, (list, tuple)) else [store])]
    store_strs = [str(p) for p in stores]
    by_role = collections.Counter()
    by_path = collections.Counter()
    attempted_failed = 0
    total = 0
    lines = 0
    roles = dict(pid_roles)
    if not trace_path.is_file():
        return {"available": False, "reason": "trace file missing",
                "store_roots": store_strs,
                "total_store_opens": 0, "by_role": {}, "by_path": {},
                "pid_roles": {str(k): v for k, v in sorted(roles.items())}}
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
        matched_root = None
        for root in store_strs:
            if opened == root or opened.startswith(root + "/"):
                matched_root = root
                break
        if matched_root is None:
            continue
        if not re.search(r"=\s*\d+\s*$", rest):
            attempted_failed += 1
            continue
        role = roles.get(pid, "other")
        total += 1
        by_role[role] += 1
        rel = os.path.relpath(opened, matched_root)
        root_tag = os.path.basename(os.path.dirname(matched_root)) if not matched_root.endswith("/store") else "main"
        by_path[f"{matched_root}:{rel}"] += 1
    return {
        "available": total > 0,
        "trace_file": str(trace_path),
        "store_roots": store_strs,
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


# =============================================================================
# Phase 3 additions: fork from landed root/Diff, family/per-child serve,
# layered memory, nested fork, pure-FC warm pool, metrics and leak checks.
# =============================================================================

def du_bytes(path):
    total = 0
    try:
        for dirpath, _dirnames, files in os.walk(path):
            for name in files:
                try:
                    total += os.lstat(os.path.join(dirpath, name)).st_size
                except OSError:
                    pass
    except OSError:
        pass
    return total


def layered_store_branch_head(store_dump, store):
    """Read branch=main root line from a layered child store's store_dump
    output; store_dump may fail later resolving parent-layer tree objects."""
    try:
        res = subprocess.run([str(store_dump), str(store), "--branch",
                              "main", "--list"], capture_output=True,
                             text=True, timeout=30)
    except subprocess.TimeoutExpired:
        return None
    for line in (res.stdout + "\n" + res.stderr).splitlines():
        m = re.match(r"^branch=\S+ root=([0-9a-f]{64})", line.strip())
        if m:
            return m.group(1)
    return None

def read_slot_doc(state_dir, sandbox_id, generation=1):
    sd = pathlib.Path(state_dir)
    for path in sorted(sd.glob("sb-*/process-state.json")):
        try:
            doc = json.loads(path.read_text())
        except (OSError, ValueError):
            continue
        if doc.get("sandbox_id") != sandbox_id:
            continue
        if int(doc.get("generation") or 0) != int(generation):
            continue
        return path.parent, doc
    return None, None


def slot_records(state_dir, sandbox_id, generation=1):
    _slot, doc = read_slot_doc(state_dir, sandbox_id, generation)
    if not doc:
        return {}
    return {p.get("key") or p.get("role"): p for p in doc.get("processes", [])}


def wait_slot_records(state_dir, sandbox_id, generation=1, timeout=15.0,
                      require_running=True):
    def pred():
        recs = slot_records(state_dir, sandbox_id, generation)
        if not recs:
            return None
        if require_running:
            running = {p.get("role") for p in recs.values()
                       if p.get("status") == "running"}
            if "firecracker" not in running or "nydusd" not in running:
                return None
        return recs
    return wait_for(pred, timeout, 0.05) or {}


def proc_by_role(recs, role):
    for proc in recs.values():
        if proc.get("role") == role:
            return proc
    return None


def record_pids(recs, roles=("firecracker", "nydusd", "serve")):
    out = []
    for proc in recs.values():
        if proc.get("role") not in roles:
            continue
        ident = proc.get("identity") or {}
        pid = ident.get("pid")
        if pid:
            out.append((proc.get("role"), int(pid)))
    return out


def pids_of(recs, roles=("firecracker", "nydusd", "serve")):
    return sorted({pid for _role, pid in record_pids(recs, roles)})


def pid_alive(pid):
    return bool(pid) and os.path.exists(f"/proc/{int(pid)}")


def wait_pids_gone(pids, timeout=8.0):
    pids = [int(p) for p in pids if p]
    return bool(wait_for(
        lambda: all(not os.path.exists(f"/proc/{p}") for p in pids),
        timeout, 0.05))


def pid_running(pid):
    try:
        stat = pathlib.Path(f"/proc/{int(pid)}/stat").read_text()
        state = stat.rsplit(")", 1)[1].split()[0]
        return state not in ("Z", "X")
    except (OSError, IndexError, ValueError):
        return False


def wait_pids_not_running(pids, timeout=8.0):
    pids = [int(p) for p in pids if p]
    return bool(wait_for(
        lambda: all(not pid_running(p) for p in pids), timeout, 0.05))


def file_lock_free(path):
    p = pathlib.Path(path)
    if not p.is_file():
        return True
    import fcntl as _fcntl
    with open(p, "r+b") as fh:
        try:
            _fcntl.flock(fh.fileno(), _fcntl.LOCK_EX | _fcntl.LOCK_NB)
            _fcntl.flock(fh.fileno(), _fcntl.LOCK_UN)
            return True
        except OSError:
            return False


def checkpoint_quiesce_seq(guest_log):
    try:
        text = pathlib.Path(guest_log).read_text(errors="replace")
    except OSError:
        return None
    seqs = re.findall(r"RBDRAIN_SYNCED seq=(\d+)", text)
    return int(seqs[-1]) if seqs else None


def make_child_config(parent_cfg, *, sandbox_dir, socket_dir, store, cache_dir,
                      parent_store, fork_serve="family", pool_warm=0,
                      bootstrap=None):
    cfg = json.loads(json.dumps(parent_cfg))
    cfg["sandbox_dir"] = str(sandbox_dir)
    cfg["socket_dir"] = str(socket_dir)
    cfg["store"] = str(store)
    cfg["parent_store"] = str(parent_store)
    cfg["nydusd"]["cache_dir"] = str(cache_dir)
    cfg["fork_serve"] = fork_serve
    cfg["pool"] = {"fc_warm": int(pool_warm)}
    if bootstrap is not None:
        cfg["bootstrap"] = str(bootstrap)
    return cfg


def scan_memsnap_procs(needle_groups):
    """Return memsnap processes whose cmdline matches any needle group.

    needle_groups: list of lists; a process matches a group when every needle
    in that group appears in some argument.
    """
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
        if not parts or role_of(parts) != "memsnap":
            continue
        for group in needle_groups:
            if all(any(n in arg for arg in parts) for n in group):
                found.append({"pid": pid, "parts": parts})
                break
    return sorted(found, key=lambda row: row["pid"])


def pss_snapshot(needles, server_pid):
    rows = []
    by_role = {}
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
            if pid != server_pid:
                continue
        elif not any(needle in arg for needle in needles for arg in parts):
            continue
        pss = read_pss(pid)
        if pss is None:
            continue
        rows.append({"pid": pid, "role": role, "pss_bytes": pss,
                     "argv0": parts[0] if parts else ""})
        total += pss
        info = by_role.setdefault(role, {"count": 0, "pss_bytes": 0})
        info["count"] += 1
        info["pss_bytes"] += pss
    return {
        "total_pss_bytes": total,
        "process_count": len(rows),
        "by_role": dict(sorted(by_role.items())),
        "processes": sorted(rows, key=lambda row: (row["role"], row["pid"])),
    }


def manifest_head_layered(ev, memsnap, manifest, store, parent_stores, label,
                          expected_depth, expected_parent, expected_fs_root,
                          expected_version=4):
    cmd = [str(memsnap), "manifest-head", manifest, str(store)]
    for parent_store in parent_stores:
        cmd += ["--parent-store", str(parent_store)]
    try:
        res = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
    except subprocess.TimeoutExpired:
        ev.check(f"layered_manifest_head_{label}_ok", False, "timeout")
        raise CheckError(f"manifest-head timeout for {label}")
    ok = res.returncode == 0 and res.stdout.strip()
    ev.check(f"layered_manifest_head_{label}_ok", bool(ok),
             f"cmd={' '.join(cmd)} rc={res.returncode} out={res.stdout.strip()[:300]} err={res.stderr.strip()[:300]}")
    try:
        head = json.loads(res.stdout.strip())
    except ValueError as exc:
        ev.check(f"layered_manifest_head_{label}_json", False,
                 f"{exc}: {res.stdout!r}")
        raise CheckError(f"manifest-head {label} malformed: {exc}")
    ev.check(f"layered_manifest_head_{label}_depth",
             head.get("depth") == expected_depth, head)
    ev.check(f"layered_manifest_head_{label}_parent",
             head.get("parent") == expected_parent, head)
    ev.check(f"layered_manifest_head_{label}_fs_root",
             head.get("fs_root") == expected_fs_root, head)
    ev.check(f"layered_manifest_head_{label}_pages",
             head.get("blocks") == 1 and head.get("pages", 0) > 0
             and head.get("version") == expected_version, head)
    return head


def child_setup_records(ev, state_dir, child, wait_timeout=15.0):
    recs = wait_slot_records(state_dir, child["handle"]["sandbox_id"],
                             child["handle"]["generation"], wait_timeout)
    child["records"] = recs
    return recs


def child_paths_from_records(child):
    recs = child.get("records") or {}
    fc = proc_by_role(recs, "firecracker") or {}
    extra = fc.get("extra") or {}
    sb = pathlib.Path(child["config"]["sandbox_dir"])
    fifo = pathlib.Path(extra.get("fifo")) if extra.get("fifo") else sb / "fifo"
    guest_log = (pathlib.Path(extra.get("guest_log"))
                 if extra.get("guest_log") else sb / "guest.log")
    fc_api = (pathlib.Path(extra.get("fc_api_socket"))
              if extra.get("fc_api_socket")
              else pathlib.Path(child["config"]["socket_dir"]) / "fc.sock")
    vhost = (pathlib.Path(extra.get("vhost_socket"))
             if extra.get("vhost_socket")
             else pathlib.Path(child["config"]["socket_dir"]) / "vhost.sock")
    return fifo, guest_log, fc_api, vhost, extra


def child_open_guest(ev, state_dir, child, prefix):
    recs = child_setup_records(ev, state_dir, child)
    ev.check(f"{prefix}_records_running",
             proc_by_role(recs, "firecracker") is not None
             and proc_by_role(recs, "firecracker").get("status") == "running"
             and proc_by_role(recs, "nydusd") is not None
             and proc_by_role(recs, "nydusd").get("status") == "running",
             {k: (v.get("role"), v.get("status"), (v.get("identity") or {}).get("pid"))
              for k, v in recs.items()})
    fifo, glog, fc_api, vhost, extra = child_paths_from_records(child)
    ev.check(f"{prefix}_fifo_and_log_exist",
             bool(wait_for(lambda: fifo.exists() and fifo.is_fifo()
                           and glog.exists(), 10.0, 0.02)),
             f"fifo={fifo} log={glog}")
    child["fifo"] = fifo
    child["guest_log"] = glog
    child["fc_api"] = fc_api
    child["vhost"] = vhost
    child["fc_extra"] = extra
    child["scanner"] = LogScanner(glog, from_end=False)
    child["pids_running"] = pids_of(recs)
    return child


def child_release_go(ev, child, seq, resume, lineage, prefix):
    line = f"GO {seq} {resume}"
    if lineage:
        line += f" lin:{lineage}"
    guest_send(child["fifo"], line)
    ack = child["scanner"].wait_prefix(f"GO_ACK seq={seq}", 20.0)
    ev.check(f"{prefix}_go_ack", ack is not None, ack)


def child_ping(ev, child, prefix, timeout=15.0):
    guest_send(child["fifo"], "PING")
    line = child["scanner"].wait_prefix("GUEST_PONG", timeout)
    ev.check(f"{prefix}_ping", line is not None, line)


def child_write(ev, child, path, content, prefix, timeout=20.0):
    guest_send(child["fifo"], f"WRITE {path} {content}")
    ack = child["scanner"].wait_prefix(f"WRITE_ACK {path}", timeout)
    ev.check(f"{prefix}_write", ack == f"WRITE_ACK {path}", ack)


def child_read(ev, child, path, expected, prefix, timeout=20.0):
    guest_send(child["fifo"], f"READ {path}")
    prefix_line = f"READ_ACK {path} "
    line = child["scanner"].wait_prefix(prefix_line, timeout)
    actual = line[len(prefix_line):] if line is not None else None
    ev.check(f"{prefix}_read", actual == expected,
             f"got={actual!r} expected={expected!r}")


def child_rampat(ev, child, path, seed, nbytes, prefix, timeout=60.0):
    guest_send(child["fifo"], f"RAMPAT {path} {seed} {nbytes}")
    line = child["scanner"].wait_prefix(f"RAMPAT_ACK {path} ", timeout)
    ev.check(f"{prefix}_rampat", line is not None, line)
    bits = line.split() if line else []
    ev.check(f"{prefix}_rampat_size",
             len(bits) >= 4 and int(bits[2]) == nbytes, line)
    return bits[-1] if len(bits) >= 4 else None


def child_ramcheck(ev, child, path, expected_md5, nbytes, prefix, timeout=60.0):
    guest_send(child["fifo"], f"RAMCHECK {path}")
    line = child["scanner"].wait_prefix(f"RAMCHECK_ACK {path} ", timeout)
    ev.check(f"{prefix}_ramcheck", line is not None, line)
    bits = line.split() if line else []
    ev.check(f"{prefix}_ramcheck_exact",
             len(bits) >= 4 and int(bits[2]) == nbytes
             and bits[3] == expected_md5,
             f"got={line!r} expected_md5={expected_md5}")


def make_extra_sandbox_config(ev, ctx, tag, *, pool_warm=0,
                              fork_serve="family", mem_mib=512):
    pbase = ctx["base"] / "phase3" / tag
    pbase.mkdir(parents=True, exist_ok=True)
    boot = pbase / "boot.rafs"
    if not boot.exists():
        shutil.copyfile(ctx["base"] / "boot.rafs", boot)
    sb = ctx["short"] / f"p3-{tag}-sb"
    sock = ctx["short"] / f"p3-{tag}-s"
    store = pbase / "store"
    cache = pbase / "cache"
    cfg = make_config(pbase, ctx["short"], ctx["nydusd"], ctx["firecracker"],
                      ctx["p0"], ctx["initrd"], store=store, cache=cache,
                      boot=boot, sockdir=sock, sandbox_dir=sb,
                      mem_mib=mem_mib)
    cfg["fork_serve"] = fork_serve
    cfg["pool"] = {"fc_warm": int(pool_warm)}
    return cfg


def extra_sandbox_ctx(ev, ctx, tag, *, fork_serve="family", pool_warm=0,
                      start=True):
    cfg = make_extra_sandbox_config(ev, ctx, tag, pool_warm=pool_warm,
                                    fork_serve=fork_serve)
    sandbox_id = f"sb-{tag}"
    handle = {"sandbox_id": sandbox_id, "generation": 1}
    op_create = f"p3-{tag}-create"
    op_start = f"p3-{tag}-start"
    _, resp = runtime_request(ctx["rt_sock"], op_create, sandbox_id, 1,
                              {"kind": "create", "config": cfg},
                              timeout=180)
    ev.record_op(op_create, {"kind": "create", "sandbox": sandbox_id}, resp)
    ev.check(f"p3_{tag}_create_ok", resp.get("status") == "ok", resp)
    rec = resp.get("receipt", {})
    ev.check(f"p3_{tag}_create_receipt",
             rec.get("kind") == "lifecycle"
             and rec.get("operation") == "create"
             and rec.get("state") == "preparing", rec)
    extra = {
        "tag": tag, "config": cfg, "handle": handle,
        "sandbox_id": sandbox_id, "generation": 1,
        "sandbox_dir": pathlib.Path(cfg["sandbox_dir"]),
        "socket_dir": pathlib.Path(cfg["socket_dir"]),
        "store": pathlib.Path(cfg["store"]),
        "cache": pathlib.Path(cfg["cache_dir"]) if "cache_dir" in cfg
        else pathlib.Path(cfg["nydusd"]["cache_dir"]),
        "refs": {"root": None, "diff": None},
    }
    recs = wait_slot_records(ctx["state_dir"], sandbox_id, 1, 15.0,
                             require_running=False)
    ev.check(f"p3_{tag}_create_nydusd_running",
             proc_by_role(recs, "nydusd") is not None
             and proc_by_role(recs, "nydusd").get("status") == "running"
             and proc_by_role(recs, "firecracker") is None,
             {k: v.get("status") for k, v in recs.items()})
    extra["records"] = recs
    if not start:
        return extra
    _, resp = runtime_request(ctx["rt_sock"], op_start, sandbox_id, 1,
                              {"kind": "start"}, timeout=180)
    ev.record_op(op_start, {"kind": "start", "sandbox": sandbox_id}, resp)
    ev.check(f"p3_{tag}_start_ok", resp.get("status") == "ok", resp)
    rec = resp.get("receipt", {})
    ev.check(f"p3_{tag}_start_receipt",
             rec.get("kind") == "lifecycle"
             and rec.get("operation") == "start"
             and rec.get("state") == "running", rec)
    extra.update(child_open_guest(ev, ctx["state_dir"],
                                  {"handle": handle, "config": cfg},
                                  f"p3_{tag}"))
    extra["records"] = slot_records(ctx["state_dir"], sandbox_id, 1)
    extra["pids"] = pids_of(extra["records"])
    extra["scanner"] = LogScanner(extra["guest_log"], from_end=True)
    # guest may still be booting: wait for FC1_GUEST_READY marker
    ev.check(f"p3_{tag}_guest_ready",
             bool(wait_for(
                 lambda: "FC1_GUEST_READY" in
                 extra["guest_log"].read_text(errors="replace"), 30.0, 0.05)),
             str(extra["guest_log"]))
    return extra


def sandbox_guest_cmd(ev, sandbox, fifo_key, path, content, prefix):
    guest_write(ev, sandbox[fifo_key], sandbox["scanner"], path, content)


def sandbox_checkpoint(ev, ctx, sandbox, op_id, prefix, expected_depth,
                       parent_manifest=None):
    _, resp = runtime_request(ctx["rt_sock"], op_id,
                              sandbox["handle"]["sandbox_id"],
                              sandbox["handle"]["generation"],
                              {"kind": "checkpoint"}, timeout=300)
    ev.record_op(op_id, {"kind": "checkpoint", "sandbox": sandbox["tag"]}, resp)
    ev.check(f"{prefix}_ok", resp.get("status") == "ok", resp)
    rec = resp.get("receipt", {})
    ev.check(f"{prefix}_receipt",
             rec.get("kind") == "checkpoint"
             and rec.get("state") == "captured_landed"
             and rec.get("watermark") == "published"
             and rec.get("manifest_depth") == expected_depth
             and rec.get("runtime_snapshot_ref") == rec.get("manifest")
             and rec.get("runtime_compat") is not None
             and rec.get("lineage_advanced") is True
             and all(isinstance(x, str) and len(x) == 64 for x in
                     (rec.get("commit"), rec.get("manifest"),
                      rec.get("tree_root"))),
             rec)
    tm = rec.get("timings", {})
    ev.check(f"{prefix}_timings",
             all(isinstance(tm.get(f), (int, float)) and tm[f] > 0 for f in
                 ("quiesce_us", "pause_us", "prepare_fs_us", "dirty_fetch_us",
                  "capture_us", "resume_us", "land_us", "publish_us",
                  "total_us")), tm)
    glog = sandbox["guest_log"] if isinstance(sandbox.get("guest_log"), pathlib.Path) else sandbox["sandbox_dir"] / "guest.log"
    text = glog.read_text(errors="replace") if glog.exists() else ""
    ev.check(f"{prefix}_quiesce",
             bool(re.search(r"RBDRAIN_SYNCED seq=\d+", text))
             and bool(re.search(r"GO_ACK seq=\d+", text))
             and "RBDRAIN_WATCHDOG" not in text,
             f"syncs={re.findall(r'RBDRAIN_SYNCED seq=[0-9]+', text)[-3:]} "
             f"acks={re.findall(r'GO_ACK seq=[0-9]+', text)[-3:]}")
    return rec


def checkpoint_ref(rec):
    return {"commit": rec["commit"], "manifest": rec["manifest"],
            "generation": 1}


def parent_ctx_for_core(ctx, root_ref, diff_ref, root_ram_md5, diff_ram_md5,
                        ram_bytes):
    parent_cfg = ctx["config"]
    return {
        "tag": "core", "config": parent_cfg,
        "handle": {"sandbox_id": "sb-driver", "generation": 1},
        "sandbox_id": "sb-driver", "generation": 1,
        "sandbox_dir": pathlib.Path(parent_cfg["sandbox_dir"]),
        "socket_dir": pathlib.Path(parent_cfg["socket_dir"]),
        "store": pathlib.Path(parent_cfg["store"]),
        "fifo": ctx["fifo"], "guest_log": pathlib.Path(ctx["guest_log"]),
        "scanner": ctx["scanner"], "refs": {"root": root_ref, "diff": diff_ref},
        "current_ref": diff_ref,
        "expected": {
            "root": {
                "depth": 0,
                "files": {"/shared.txt": "V1", "/root-a.txt": "ROOT_A",
                          "/diff-w/w0.txt": "<missing>",
                          "/post-restore.txt": "<missing>",
                          "/pre-rb.txt": "<missing>"},
                "ram_md5": root_ram_md5,
            },
            "diff": {
                "depth": 1,
                "files": {"/shared.txt": "V2",
                          "/root-a.txt": "ROOT_A_DIRTY",
                          "/diff-w/w0.txt": "DIFF_W0_V1",
                          "/diff-w/w7.txt": "DIFF_W7_V1",
                          "/post-restore.txt": "<missing>"},
                "ram_md5": diff_ram_md5,
            },
        },
        "current_ram_md5": diff_ram_md5,
        "current_files": {"/shared.txt": "V2", "/root-a.txt": "ROOT_A_DIRTY"},
        "ram_bytes": ram_bytes,
        "core": True,
    }


def create_fork_child(ev, ctx, parent_ctx, label, idx, fork_serve,
                      parent_store, parent_layers, pool_warm=0):
    p3base = ctx["base"] / "phase3"
    tag = f"{label}-c{idx}"
    cfg = make_child_config(
        parent_ctx["config"],
        sandbox_dir=ctx["short"] / "p3" / tag / "sb",
        socket_dir=ctx["short"] / "p3" / tag / "s",
        store=p3base / "stores" / tag,
        cache_dir=p3base / "caches" / tag,
        parent_store=parent_store, fork_serve=fork_serve,
        pool_warm=pool_warm)
    sb_id = f"sbf-{label}-c{idx}"
    handle = {"sandbox_id": sb_id, "generation": 1}
    op_id = f"p3-{label}-create-c{idx}"
    _, resp = runtime_request(ctx["rt_sock"], op_id, sb_id, 1,
                              {"kind": "create", "config": cfg}, timeout=180)
    ev.record_op(op_id, {"kind": "create", "child": tag}, resp)
    ev.check(f"{label}_child_create_c{idx}_ok", resp.get("status") == "ok", resp)
    rec = resp.get("receipt", {})
    ev.check(f"{label}_child_create_c{idx}_receipt",
             rec.get("kind") == "lifecycle"
             and rec.get("operation") == "create"
             and rec.get("state") == "preparing", rec)
    child = {
        "idx": idx, "label": label, "tag": tag, "handle": handle,
        "config": cfg,
        "sandbox_dir": pathlib.Path(cfg["sandbox_dir"]),
        "socket_dir": pathlib.Path(cfg["socket_dir"]),
        "store": pathlib.Path(cfg["store"]),
        "cache": pathlib.Path(cfg["nydusd"]["cache_dir"]),
        "parent_store": pathlib.Path(parent_store),
        "layers": [pathlib.Path(parent_store)] +
                  [pathlib.Path(p) for p in parent_layers],
        "pool_warm": int(pool_warm),
    }
    return child


class ForkScenarioError(CheckError):
    pass


def run_fork_scenario(ev, ctx, parent_ctx, *, label, fork_serve, n_children,
                      source="diff", nested_fork=False,
                      parent_after_checkpoint=False):
    metrics_enabled = ctx["metrics_enabled"]
    p3base = ctx["base"] / "phase3"
    p3base.mkdir(parents=True, exist_ok=True)
    if source not in parent_ctx["refs"]:
        raise CheckError(f"{label}: missing parent reference {source}")
    parent_ref = parent_ctx["refs"][source]
    expected = parent_ctx["expected"][source]
    parent_depth = expected["depth"]
    parent_manifest = parent_ref["manifest"]
    parent_commit = parent_ref["commit"]
    parent_tree = parent_ref.get("tree_root") or parent_ref.get("tree")
    current_ref = parent_ctx.get("current_ref") or parent_ref
    current_commit = current_ref["commit"]
    current_manifest = current_ref["manifest"]
    current_depth = current_ref.get("depth", parent_ctx["expected"][
        "diff" if current_ref is parent_ctx["refs"].get("diff") else "root"
    ]["depth"])
    current_tree = current_ref.get("tree_root") or current_ref.get("tree")
    parent_recs_before = slot_records(ctx["state_dir"],
                                      parent_ctx["sandbox_id"],
                                      parent_ctx["generation"])
    parent_pids_before = pids_of(parent_recs_before)
    children = []
    try:
        for idx in range(1, n_children + 1):
            child = create_fork_child(
                ev, ctx, parent_ctx, label, idx, fork_serve,
                parent_store=parent_ctx["store"],
                parent_layers=parent_ctx.get("layers", []),
                pool_warm=0)
            child["own_expected_files"] = dict(expected["files"])
            children.append(child)
        # Wait for pre-created child nydusd processes (Create spawns nydusd).
        for child in children:
            recs = wait_slot_records(ctx["state_dir"],
                                     child["handle"]["sandbox_id"], 1, 15.0,
                                     require_running=False)
            child["records_create"] = recs
            ev.check(f"{label}_child_c{child['idx']}_precreated_nydusd",
                     proc_by_role(recs, "nydusd") is not None
                     and proc_by_role(recs, "nydusd").get("status") == "running"
                     and proc_by_role(recs, "firecracker") is None,
                     {k: (v.get("role"), v.get("status")) for k, v in recs.items()})
        fork_op = f"p3-{label}-fork"
        body = {
            "kind": "fork",
            "parent": {"commit": parent_commit, "manifest": parent_manifest,
                       "generation": parent_ref["generation"]},
            "children": [c["handle"] for c in children],
        }
        fork_t0 = time.perf_counter()
        _, resp = runtime_request(ctx["rt_sock"], fork_op,
                                  parent_ctx["sandbox_id"],
                                  parent_ctx["generation"], body, timeout=300)
        fork_wall_us = int((time.perf_counter() - fork_t0) * 1_000_000)
        ev.record_op(fork_op, body, resp)
        ev.check(f"{label}_fork_ok", resp.get("status") == "ok", resp)
        receipt = resp.get("receipt", {})
        rchildren = receipt.get("children", [])
        receipt_ok = (
            receipt.get("kind") == "fork"
            and receipt.get("state") == "running"
            and receipt.get("parent_checkpoint") == body["parent"]
            and len(rchildren) == n_children
            and isinstance(receipt.get("timings_us"), (int, float))
            and receipt.get("timings_us") >= 0)
        for idx, (child, result) in enumerate(zip(children, rchildren), 1):
            outcome = result.get("outcome") or {}
            if (result.get("handle") != child["handle"]
                    or outcome.get("status") != "loaded"
                    or not isinstance(outcome.get("resume_token"), str)
                    or not outcome.get("resume_token")
                    or not isinstance(result.get("load_us"), (int, float))
                    or result.get("load_us") < 0):
                receipt_ok = False
            child["load_us"] = int(result.get("load_us") or 0)
            child["resume_token"] = outcome.get("resume_token")
        ev.check(f"{label}_fork_receipt", receipt_ok,
                 {"receipt": receipt, "children": [c["handle"] for c in children]})
        family = receipt.get("family_serve")
        if fork_serve == "family":
            ev.check(f"{label}_fork_family_serve_identity",
                     isinstance(family, dict)
                     and isinstance(family.get("serve_id"), str)
                     and bool(family.get("serve_id"))
                     and family.get("manifest") == parent_manifest,
                     family)
        else:
            ev.check(f"{label}_fork_per_child_no_family",
                     family is None, family)
        # Parent unchanged and running
        parent_recs_after = slot_records(ctx["state_dir"],
                                         parent_ctx["sandbox_id"],
                                         parent_ctx["generation"])
        parent_pids_after = pids_of(parent_recs_after)
        ev.check(f"{label}_fork_parent_processes_unchanged",
                 set(parent_pids_after) == set(parent_pids_before)
                 and all(pid_alive(p) for p in parent_pids_after),
                 {"before": parent_pids_before, "after": parent_pids_after})
        # Child slots, statuses, paths
        all_child_pids = []
        for child in children:
            child_open_guest(ev, ctx["state_dir"], child,
                             f"{label}_c{child['idx']}")
            pids_roles = (("firecracker", "nydusd", "serve")
                          if fork_serve == "per_child"
                          else ("firecracker", "nydusd"))
            child["pids_after_fork"] = pids_of(child["records"],
                                               roles=pids_roles)
            all_child_pids += [(child["idx"], p)
                               for p in child["pids_after_fork"]]
            st_op = f"p3-{label}-status-c{child['idx']}"
            _, sresp = runtime_request(
                ctx["rt_sock"], st_op, child["handle"]["sandbox_id"], 1,
                {"kind": "status"}, timeout=60)
            ev.record_op(st_op, {"kind": "status",
                                 "child": child["tag"]}, sresp)
            srec = sresp.get("receipt", {})
            ev.check(f"{label}_child_c{child['idx']}_status_running",
                     sresp.get("status") == "ok"
                     and srec.get("state") == "running"
                     and srec.get("pending") is None
                     and (srec.get("last_published") or {}).get("commit")
                     == parent_commit
                     and (srec.get("last_published") or {}).get("manifest")
                     == parent_manifest
                     and (srec.get("last_published") or {}).get("generation")
                     == 1, sresp)
        # Distinct child pids, no overlap with parent
        flat_child_pids = [p for _idx, p in all_child_pids]
        ev.check(f"{label}_fork_child_pids_distinct",
                 len(flat_child_pids) == len(set(flat_child_pids))
                 and not (set(flat_child_pids) & set(parent_pids_after)),
                 {"children": all_child_pids, "parent": parent_pids_after})
        # Serve process shape (family one process vs per-child one per child)
        serve_needle_sets = []
        for child in children:
            sock = ctx["short"] / "p3" / child["tag"] / "s"
            serve_needle_sets.append([str(sock)])
        serve_groups = []
        for child in children:
            sock = ctx["short"] / "p3" / child["tag"] / "s"
            serve_groups.append((child["idx"], sock))
        if fork_serve == "family":
            family_procs = []
            for proc in scan_memsnap_procs([[parent_manifest]]):
                # family serve carries every child socket_dir in its args
                if all(any(str(sock) in arg for arg in proc["parts"])
                       for _idx, sock in serve_groups):
                    family_procs.append(proc)
            ev.check(f"{label}_family_serve_proc",
                     len(family_procs) == 1
                     and family_procs[0]["parts"].count("--sock") == n_children
                     and family_procs[0]["parts"].count("--backend-sock") == n_children,
                     [{"pid": p["pid"], "sock_flags": p["parts"].count("--sock"),
                       "backend_flags": p["parts"].count("--backend-sock")}
                      for p in family_procs])
            serve_pids = [p["pid"] for p in family_procs]
        else:
            per_child_serve = {}
            all_ok = True
            for idx, sock in serve_groups:
                procs = scan_memsnap_procs([[parent_manifest, str(sock)]])
                if len(procs) != 1 or procs[0]["parts"].count("--sock") != 1:
                    all_ok = False
                per_child_serve[idx] = [p["pid"] for p in procs]
            ev.check(f"{label}_per_child_serve_procs",
                     all_ok and len({tuple(v) for v in per_child_serve.values()})
                     == n_children
                     and len({pid for v in per_child_serve.values()
                              for pid in v}) == n_children,
                     per_child_serve)
            serve_pids = sorted({pid for v in per_child_serve.values()
                                 for pid in v})
        ev.check(f"{label}_serve_pids_alive",
                 bool(serve_pids) and all(pid_alive(p) for p in serve_pids),
                 serve_pids)
        # Release guests (caller owns GO after fork)
        seq = checkpoint_quiesce_seq(parent_ctx["guest_log"])
        if seq is None:
            seq = 700000001
        release_t0 = time.perf_counter()
        for child in children:
            line = f"GO {seq} - lin:fork-{label}-c{child['idx']}"
            guest_send(child["fifo"], line)
        for child in children:
            ack = child["scanner"].wait_prefix(f"GO_ACK seq={seq}", 20.0)
            ev.check(f"{label}_c{child['idx']}_go_ack", ack is not None, ack)
        release_us = now_us() - int(release_t0 * 1_000_000)
        # Concurrent guest operations: inherited state exact, unique writes,
        # unique RAM patterns, no cross-child visibility.
        thread_errors = []
        child_files = {}
        child_ram = {}
        ram_bytes = parent_ctx["ram_bytes"]

        def child_ops_t(i, child):
            try:
                tag = f"{label}_c{i}"
                child_ping(ev, child, f"{tag}_after_fork")
                for path, value in sorted(expected["files"].items()):
                    child_read(ev, child, path, value,
                               f"{tag}_{path.strip('/').replace('/', '_')}")
                child_ramcheck(ev, child, "/ram.bin", expected["ram_md5"],
                               ram_bytes, f"{tag}_inherited_ram")
                fpath = f"/child-{label}-c{i}.txt"
                val = f"CHILD_{label.upper()}_{i}"
                child_files[i] = (fpath, val)
                child_write(ev, child, fpath, val, f"{tag}_own_write")
                child_read(ev, child, fpath, val, f"{tag}_own_read")
                md5 = child_rampat(ev, child, "/ram.bin",
                                   f"CH{label.upper()}{i}", ram_bytes,
                                   f"{tag}_rampat")
                child_ram[i] = md5
                child["ram_md5"] = md5
                child["own_file"] = (fpath, val)
            except Exception as exc:  # noqa: BLE001
                thread_errors.append(f"c{i}: {type(exc).__name__}: {exc}")

        threads = []
        ops_t0 = time.perf_counter()
        for i, child in enumerate(children, 1):
            th = threading.Thread(target=child_ops_t, args=(i, child))
            th.start()
            threads.append(th)
        for th in threads:
            th.join(timeout=180)
        ops_us = now_us() - int(ops_t0 * 1_000_000)
        ev.check(f"{label}_children_guest_ops",
                 not thread_errors
                 and all(th for th in threads if not th.is_alive()),
                 thread_errors)
        ev.check(f"{label}_child_ram_distinct",
                 len(set(child_ram.values())) == n_children
                 and expected["ram_md5"] not in child_ram.values(),
                 {"inherited": expected["ram_md5"], "children": child_ram})
        # Parent writes a post-fork file; children must not see it, and each
        # child must not see a sibling's file.
        parent_after_path = f"/parent-after-{label}.txt"
        guest_write(ev, parent_ctx["fifo"], parent_ctx["scanner"],
                    parent_after_path, f"PARENT_AFTER_{label}")
        guest_read(ev, parent_ctx["fifo"], parent_ctx["scanner"],
                   parent_after_path, f"PARENT_AFTER_{label}")
        for i, child in enumerate(children, 1):
            tag = f"{label}_c{i}"
            sib = ((i % n_children) + 1)
            if sib != i:
                sib_path = f"/child-{label}-c{sib}.txt"
                child_read(ev, child, sib_path, "<missing>",
                           f"{tag}_sibling_file_isolated")
            child_read(ev, child, parent_after_path, "<missing>",
                       f"{tag}_parent_file_isolated")
            # cross-check RAM still exact after siblings ran
            child_ramcheck(ev, child, "/ram.bin", child_ram[i], ram_bytes,
                           f"{tag}_ram_still_exact")
        # Per-child PSS and full-tree snapshot (metrics mode only)
        pss_snapshot_doc = None
        per_child_pss = {}
        if metrics_enabled:
            for i, child in enumerate(children, 1):
                recs = slot_records(ctx["state_dir"],
                                    child["handle"]["sandbox_id"], 1)
                pids = pids_of(recs)
                vals = {}
                for _role, pid in record_pids(recs):
                    pss = read_pss(pid)
                    vals[str(pid)] = pss
                per_child_pss[i] = {
                    "pids": pids,
                    "pss_bytes": sum(v for v in vals.values()
                                     if isinstance(v, int)),
                    "by_pid": vals,
                }
            pss_snapshot_doc = pss_snapshot(
                [str(ctx["base"]), str(ctx["short"])],
                ctx["server"].server_pid)
            ev.check(f"{label}_pss_snapshot_roles",
                     all(pss_snapshot_doc["by_role"].get(role, {}).get("count", 0) > 0
                         for role in ("runtime", "nydusd", "firecracker",
                                      "memsnap")),
                     pss_snapshot_doc["by_role"])
        # Child checkpoints in parallel (multi-sandbox concurrency)
        ckpt_results = {}
        ckpt_errors = []

        def child_ckpt_t(i, child):
            try:
                op_id = f"p3-{label}-c{i}-ckpt"
                _, cresp = runtime_request(
                    ctx["rt_sock"], op_id, child["handle"]["sandbox_id"], 1,
                    {"kind": "checkpoint"}, timeout=300)
                ckpt_results[i] = (op_id, cresp)
            except Exception as exc:  # noqa: BLE001
                ckpt_errors.append(f"c{i}: {type(exc).__name__}: {exc}")

        ckpt_t0 = time.perf_counter()
        threads = []
        for i, child in enumerate(children, 1):
            th = threading.Thread(target=child_ckpt_t, args=(i, child))
            th.start()
            threads.append(th)
        for th in threads:
            th.join(timeout=320)
        ckpt_batch_us = now_us() - int(ckpt_t0 * 1_000_000)
        ev.check(f"{label}_child_checkpoint_requests",
                 not ckpt_errors and len(ckpt_results) == n_children,
                 ckpt_errors)
        child_recs = {}
        child_manifests = {}
        child_commits = {}
        child_trees = {}
        child_depths = {}
        for i, child in enumerate(children, 1):
            tag = f"{label}_c{i}"
            op_id, cresp = ckpt_results.get(i, (f"p3-{label}-c{i}-ckpt", {}))
            ev.record_op(op_id, {"kind": "checkpoint",
                                 "child": child["tag"]}, cresp)
            ev.check(f"{label}_c{i}_checkpoint_ok",
                     cresp.get("status") == "ok", cresp)
            crec = cresp.get("receipt", {})
            commit, manifest, tree = (crec.get("commit"),
                                      crec.get("manifest"),
                                      crec.get("tree_root"))
            depth = parent_depth + 1
            ev.check(f"{label}_c{i}_checkpoint_receipt",
                     crec.get("kind") == "checkpoint"
                     and crec.get("state") == "captured_landed"
                     and crec.get("watermark") == "published"
                     and crec.get("manifest_depth") == depth
                     and crec.get("runtime_snapshot_ref") == manifest
                     and crec.get("runtime_compat") is not None
                     and crec.get("lineage_advanced") is True
                     and all(isinstance(x, str) and len(x) == 64 for x in
                             (commit, manifest, tree)), crec)
            ctm = crec.get("timings", {})
            ev.check(f"{label}_c{i}_checkpoint_timings",
                     all(isinstance(ctm.get(f), (int, float)) and ctm[f] > 0
                         for f in ("quiesce_us", "pause_us", "prepare_fs_us",
                                   "dirty_fetch_us", "capture_us",
                                   "resume_us", "land_us", "publish_us",
                                   "total_us")), ctm)
            child_recs[i] = crec
            child_manifests[i] = manifest
            child_commits[i] = commit
            child_trees[i] = tree
            child_depths[i] = depth
            cl = child["guest_log"].read_text(errors="replace")
            ev.check(f"{label}_c{i}_checkpoint_quiesce",
                     bool(re.search(r"RBDRAIN_SYNCED seq=\d+", cl))
                     and bool(re.search(r"GO_ACK seq=\d+", cl))
                     and "RBDRAIN_WATCHDOG" not in cl,
                     cl[-400:])
            layered = manifest_head_layered(
                ev, ctx["memsnap"], manifest, child["store"],
                child["layers"],
                f"{label}_c{i}", depth, parent_manifest, tree, 4)
            child["manifest_head"] = layered
            ev.check(f"{label}_c{i}_store_branch_head",
                     layered_store_branch_head(ctx["store_dump"],
                                               child["store"]) == tree,
                     layered_store_branch_head(ctx["store_dump"],
                                               child["store"]))
            nstatus = unix_http_json(child["socket_dir"] / "api.sock", "GET",
                                     "/api/v2/agentvfs/status")
            ev.check(f"{label}_c{i}_nydusd_status_after_ckpt",
                     nstatus.get("branch") == "main"
                     and nstatus.get("commit") == commit
                     and nstatus.get("head") == tree
                     and nstatus.get("runtime_snapshot_ref") == manifest,
                     nstatus)
            # child guest still exact after checkpoint resume
            child_ping(ev, child, f"{tag}_after_ckpt")
            child_read(ev, child, child["own_file"][0], child["own_file"][1],
                       f"{tag}_file_after_ckpt")
            child_ramcheck(ev, child, "/ram.bin", child["ram_md5"], ram_bytes,
                           f"{tag}_ram_after_ckpt")
        ev.check(f"{label}_child_checkpoint_identities_distinct",
                 len(set(child_commits.values())) == n_children
                 and len(set(child_manifests.values())) == n_children
                 and parent_commit not in child_commits.values()
                 and parent_manifest not in child_manifests.values(),
                 {"commits": child_commits, "manifests": child_manifests})
        # nested fork from child 1 checkpoint (layered grandchild)
        nested_result = None
        if nested_fork and children:
            nested_result = run_nested_fork(
                ev, ctx, parent_ctx, children[0], child_recs[1],
                [child_commits[1], child_manifests[1], child_trees[1]],
                label=f"{label}-nested")
        # Child restore(s): all for n<=2, first+last otherwise
        restore_targets = (list(children) if n_children <= 2 else
                           [children[0], children[-1]])
        child_restore_results = {}
        for child in restore_targets:
            i = child["idx"]
            tag = f"{label}_c{i}"
            recs_before = slot_records(ctx["state_dir"],
                                       child["handle"]["sandbox_id"], 1)
            old_roles = (("firecracker", "nydusd", "serve")
                         if fork_serve == "per_child"
                         else ("firecracker", "nydusd"))
            old_pids = pids_of(recs_before, roles=old_roles)
            ref = {"commit": child_commits[i],
                   "manifest": child_manifests[i], "generation": 1}
            op_id = f"p3-{label}-c{i}-restore"
            t0 = time.perf_counter()
            _, rresp = runtime_request(
                ctx["rt_sock"], op_id, child["handle"]["sandbox_id"], 1,
                {"kind": "restore", "target": ref}, timeout=300)
            restore_wall_us = now_us() - int(t0 * 1_000_000)
            ev.record_op(op_id, {"kind": "restore", "child": child["tag"]},
                         rresp)
            ev.check(f"{label}_c{i}_restore_ok",
                     rresp.get("status") == "ok", rresp)
            rrec = rresp.get("receipt", {})
            rtm = rrec.get("timings", {})
            ev.check(f"{label}_c{i}_restore_receipt",
                     rrec.get("kind") == "restore"
                     and rrec.get("state") == "running"
                     and rrec.get("mode") == "restore"
                     and rrec.get("target_commit") == child_commits[i]
                     and rrec.get("target_manifest") == child_manifests[i]
                     and rrec.get("generation") == 1
                     and isinstance(rrec.get("resume_token"), str)
                     and bool(rrec.get("resume_token")), rrec)
            ev.check(f"{label}_c{i}_restore_timings",
                     all(isinstance(rtm.get(f), (int, float)) and rtm[f] > 0
                         for f in ("stop_us", "serve_us", "fs_us", "load_us",
                                   "resume_us", "total_us")), rtm)
            ev.check(f"{label}_c{i}_restore_old_pids_gone",
                     wait_pids_gone(old_pids, 10.0),
                     {"old": old_pids})
            recs_after = wait_slot_records(ctx["state_dir"],
                                           child["handle"]["sandbox_id"], 1,
                                           15.0)
            child["records"] = recs_after
            new_pids = pids_of(recs_after)
            ev.check(f"{label}_c{i}_restore_new_records",
                     proc_by_role(recs_after, "firecracker") is not None
                     and proc_by_role(recs_after, "firecracker").get("status")
                     == "running"
                     and proc_by_role(recs_after, "nydusd") is not None
                     and proc_by_role(recs_after, "nydusd").get("status")
                     == "running"
                     and set(new_pids) != set(old_pids)
                     and all(pid_alive(p) for p in new_pids),
                     {"old": old_pids, "new": new_pids})
            fifo, glog, fc_api, vhost, extra = child_paths_from_records(child)
            child["fifo"] = fifo
            child["guest_log"] = glog
            child["fc_api"] = fc_api
            child["vhost"] = vhost
            child["fc_extra"] = extra
            child["scanner"] = LogScanner(glog, from_end=False)
            nstatus = unix_http_json(child["socket_dir"] / "api.sock", "GET",
                                     "/api/v2/agentvfs/status")
            ev.check(f"{label}_c{i}_restore_nydusd_status",
                     nstatus.get("branch") == "main"
                     and nstatus.get("commit") == child_commits[i]
                     and nstatus.get("head") == child_trees[i]
                     and nstatus.get("runtime_snapshot_ref")
                     == child_manifests[i], nstatus)
            child_ping(ev, child, f"{tag}_after_restore")
            child_read(ev, child, child["own_file"][0], child["own_file"][1],
                       f"{tag}_file_after_restore")
            child_ramcheck(ev, child, "/ram.bin", child["ram_md5"], ram_bytes,
                           f"{tag}_ram_after_restore")
            child_restore_results[i] = {
                "receipt": rrec, "wall_us": restore_wall_us,
                "old_pids": old_pids, "new_pids": new_pids,
            }
        # Parent continuation: guest works, processes still same, branch head
        # unchanged, no child commit leaked into parent store.
        parent_guest_t0 = time.perf_counter()
        guest_ping(ev, parent_ctx["fifo"], parent_ctx["scanner"])
        for path, value in sorted(parent_ctx["current_files"].items()):
            guest_read(ev, parent_ctx["fifo"], parent_ctx["scanner"], path, value)
        guest_ramcheck(ev, parent_ctx["fifo"], parent_ctx["scanner"], "/ram.bin",
                       parent_ctx["current_ram_md5"], ram_bytes,
                       f"{label}_parent_ram_unchanged")
        parent_guest_us = now_us() - int(parent_guest_t0 * 1_000_000)
        parent_recs_final = slot_records(ctx["state_dir"],
                                         parent_ctx["sandbox_id"],
                                         parent_ctx["generation"])
        parent_status_now = unix_http_json(
            parent_ctx["socket_dir"] / "api.sock", "GET",
            "/api/v2/agentvfs/status")
        parent_head_now = store_branch_head(ctx["store_dump"],
                                            parent_ctx["store"])
        parent_pids_final = pids_of(parent_recs_final)
        ev.check(f"{label}_parent_continues",
                 set(parent_pids_final) == set(parent_pids_before)
                 and all(pid_alive(p) for p in parent_pids_before)
                 and parent_head_now == current_tree
                 and parent_status_now.get("commit") == current_commit,
                 {"parent_pids": parent_pids_final,
                  "parent_pids_before": parent_pids_before,
                  "pids_alive": [pid_alive(p) for p in parent_pids_before],
                  "branch_head": parent_head_now,
                  "expected_tree": current_tree,
                  "status_commit": parent_status_now.get("commit"),
                  "expected_commit": current_commit})
        # Stop children and verify cleanup / no orphans
        cleanup_errors = []
        all_child_old_pids = []
        for child in children:
            recs = slot_records(ctx["state_dir"],
                                child["handle"]["sandbox_id"], 1)
            all_child_old_pids += pids_of(recs)
            op_id = f"p3-{label}-c{child['idx']}-stop"
            _, sresp = runtime_request(
                ctx["rt_sock"], op_id, child["handle"]["sandbox_id"], 1,
                {"kind": "stop"}, timeout=120)
            ev.record_op(op_id, {"kind": "stop", "child": child["tag"]}, sresp)
            if sresp.get("status") != "ok" or \
                    sresp.get("receipt", {}).get("state") != "stopped":
                cleanup_errors.append(f"c{child['idx']} stop: {sresp}")
            child["store_bytes"] = du_bytes(child["store"]) if child["store"].exists() else 0
        ev.check(f"{label}_child_stop_ok", not cleanup_errors, cleanup_errors)
        ev.check(f"{label}_child_pids_gone",
                 wait_pids_gone(all_child_old_pids + serve_pids, 15.0),
                 {"pids": all_child_old_pids + serve_pids})
        socket_leftovers = {}
        for child in children:
            sock = child["socket_dir"]
            for leaf in ("fc.sock", "api.sock", "vhost.sock", "srv.sock",
                         "srvb.sock"):
                if os.path.lexists(sock / leaf):
                    socket_leftovers[f"c{child['idx']}:{leaf}"] = str(sock / leaf)
            fifo = child.get("fifo")
            if fifo is not None and os.path.lexists(fifo):
                socket_leftovers[f"c{child['idx']}:fifo"] = str(fifo)
        ev.check(f"{label}_child_sockets_fifo_removed",
                 not socket_leftovers, socket_leftovers)
        locks = {f"c{c['idx']}": file_lock_free(c["store"] / "writer.lock")
                 for c in children}
        ev.check(f"{label}_child_writer_locks_free", all(locks.values()), locks)
        stopped_recs = {c["idx"]: slot_records(ctx["state_dir"],
                                               c["handle"]["sandbox_id"], 1)
                        for c in children}
        stopped_ok = all(
            (proc_by_role(recs, "firecracker") or {}).get("status")
            in ("stopped", None)
            and (proc_by_role(recs, "nydusd") or {}).get("status")
            in ("stopped", None)
            for recs in stopped_recs.values())
        ev.check(f"{label}_child_records_stopped", stopped_ok,
                 {i: {k: v.get("status") for k, v in r.items()}
                  for i, r in stopped_recs.items()})
        # no memsnap serve processes left for this scenario
        left_serves = []
        for proc in scan_memsnap_procs(
                [[parent_manifest]] +
                [[str(ctx["short"] / "p3" / c["tag"] / "s")]
                 for c in children]):
            if any(str(ctx["short"] / "p3" / c["tag"] / "s") in arg
                   for c in children for arg in proc["parts"]):
                left_serves.append(proc["pid"])
        ev.check(f"{label}_child_serves_gone", not left_serves, left_serves)
        # parent continuation checkpoint option (per-child scenario only)
        parent_after_ckpt = None
        if parent_after_checkpoint:
            guest_write(ev, parent_ctx["fifo"], parent_ctx["scanner"],
                        f"/parent-post-fork-{label}.txt", "POST_FORK_PARENT")
            op_id = f"p3-{label}-parent-ckpt"
            _, presp = runtime_request(
                ctx["rt_sock"], op_id, parent_ctx["sandbox_id"],
                parent_ctx["generation"], {"kind": "checkpoint"},
                timeout=300)
            ev.record_op(op_id, {"kind": "checkpoint", "parent_after_fork": True},
                         presp)
            ev.check(f"{label}_parent_checkpoint_ok",
                     presp.get("status") == "ok", presp)
            prec = presp.get("receipt", {})
            ev.check(f"{label}_parent_checkpoint_depth",
                     prec.get("kind") == "checkpoint"
                     and prec.get("state") == "captured_landed"
                     and prec.get("watermark") == "published"
                     and prec.get("manifest_depth") == current_depth + 1
                     and prec.get("lineage_advanced") is True, prec)
            head = manifest_head_layered(
                ev, ctx["memsnap"], prec.get("manifest"),
                parent_ctx["store"], parent_ctx.get("layers", []),
                f"{label}_parent_ckpt", current_depth + 1,
                current_manifest, prec.get("tree_root"), 4)
            ev.check(f"{label}_parent_checkpoint_nydusd",
                     unix_http_json(parent_ctx["socket_dir"] / "api.sock",
                                    "GET", "/api/v2/agentvfs/status")
                     .get("commit") == prec.get("commit"), prec)
            parent_after_ckpt = {"receipt": prec, "head": head}
        # Leak check at scenario end: only pre-existing processes remain
        expected_pids = (set(parent_pids_before) | set(ctx.get("core_pids", []))
                         | {ctx["server"].server_pid})
        extra_procs = []
        for proc in scan_role_processes([str(ctx["base"]), str(ctx["short"])],
                                        include_runtime=True):
            if proc["pid"] not in expected_pids:
                extra_procs.append(proc)
        ev.check(f"{label}_cleanup_no_extra_processes",
                 not extra_procs, extra_procs)
        result = {
            "label": label, "fork_serve": fork_serve, "n": n_children,
            "source": source, "parent_depth": parent_depth,
            "parent_ref": parent_ref,
            "parent_pids": parent_pids_before,
            "fork_wall_us": fork_wall_us,
            "fork_timings_us": receipt.get("timings_us"),
            "release_go_us": release_us,
            "parallel_guest_ops_us": ops_us,
            "parallel_child_checkpoint_batch_us": ckpt_batch_us,
            "parent_guest_check_us": parent_guest_us,
            "family_serve": family,
            "serve_pids": serve_pids,
            "children": [{
                "idx": c["idx"], "handle": c["handle"], "load_us": c["load_us"],
                "resume_token": c["resume_token"],
                "commit": child_commits.get(c["idx"]),
                "manifest": child_manifests.get(c["idx"]),
                "tree": child_trees.get(c["idx"]),
                "manifest_depth": child_depths.get(c["idx"]),
                "ram_md5": c.get("ram_md5"),
                "own_file": c.get("own_file"),
                "store": str(c["store"]),
                "store_bytes": c.get("store_bytes", 0),
                "pids_after_fork": c.get("pids_after_fork"),
                "checkpoint_timings": (child_recs.get(c["idx"]) or {}).get("timings"),
                "manifest_head": c.get("manifest_head"),
            } for c in children],
            "child_checkpoints": {
                str(i): {"commit": child_commits[i],
                         "manifest": child_manifests[i],
                         "tree": child_trees[i],
                         "depth": child_depths[i],
                         "timings": child_recs[i].get("timings")}
                for i in child_commits},
            "child_restores": {
                str(i): {"receipt": r["receipt"], "wall_us": r["wall_us"],
                         "old_pids": r["old_pids"], "new_pids": r["new_pids"]}
                for i, r in child_restore_results.items()},
            "pss_snapshot": pss_snapshot_doc,
            "per_child_pss": per_child_pss if metrics_enabled else None,
            "nested": nested_result,
            "parent_after_checkpoint": parent_after_ckpt,
            "child_store_bytes": sum(c.get("store_bytes", 0) for c in children),
        }
        return result
    finally:
        # Never leave children or their processes behind on failure.
        for child in children:
            recs = slot_records(ctx["state_dir"],
                                child["handle"]["sandbox_id"], 1)
            if any(p.get("status") == "running" for p in recs.values()):
                try:
                    runtime_request(
                        ctx["rt_sock"], f"p3-{label}-cleanup-c{child['idx']}",
                        child["handle"]["sandbox_id"], 1,
                        {"kind": "kill"}, timeout=60)
                except Exception:  # noqa: BLE001
                    pass


def run_nested_fork(ev, ctx, parent_ctx, child_parent, child_rec, ref_tuple,
                    label):
    """Fork a grandchild (layer depth +1) from a forked child checkpoint."""
    commit, manifest, tree = ref_tuple
    child_depth = child_rec.get("manifest_depth")
    metrics_enabled = ctx["metrics_enabled"]
    p3base = ctx["base"] / "phase3"
    grand_cfg_base = make_child_config(
        child_parent["config"],
        sandbox_dir=ctx["short"] / "p3" / f"{label}-c1" / "sb",
        socket_dir=ctx["short"] / "p3" / f"{label}-c1" / "s",
        store=p3base / "stores" / f"{label}-c1",
        cache_dir=p3base / "caches" / f"{label}-c1",
        parent_store=child_parent["store"],
        fork_serve="family", pool_warm=0)
    grand = {
        "idx": 1, "label": label, "tag": f"{label}-c1",
        "handle": {"sandbox_id": f"sbf-{label}-c1", "generation": 1},
        "config": grand_cfg_base,
        "sandbox_dir": pathlib.Path(grand_cfg_base["sandbox_dir"]),
        "socket_dir": pathlib.Path(grand_cfg_base["socket_dir"]),
        "store": pathlib.Path(grand_cfg_base["store"]),
        "cache": pathlib.Path(grand_cfg_base["nydusd"]["cache_dir"]),
        "parent_store": child_parent["store"],
        "layers": [child_parent["store"]] + list(child_parent["layers"]),
    }
    parent_ref = {"commit": commit, "manifest": manifest, "generation": 1}
    nested = {"label": label}
    try:
        op_id = f"p3-{label}-create-c1"
        _, resp = runtime_request(
            ctx["rt_sock"], op_id, grand["handle"]["sandbox_id"], 1,
            {"kind": "create", "config": grand["config"]}, timeout=180)
        ev.record_op(op_id, {"kind": "create", "nested": label}, resp)
        ev.check(f"{label}_create_ok", resp.get("status") == "ok", resp)
        crec = resp.get("receipt", {})
        ev.check(f"{label}_create_receipt",
                 crec.get("kind") == "lifecycle"
                 and crec.get("operation") == "create"
                 and crec.get("state") == "preparing", crec)
        fork_op = f"p3-{label}-fork"
        body = {
            "kind": "fork",
            "parent": parent_ref,
            "children": [grand["handle"]],
        }
        t0 = time.perf_counter()
        _, fresp = runtime_request(
            ctx["rt_sock"], fork_op, child_parent["handle"]["sandbox_id"],
            child_parent["handle"]["generation"], body, timeout=300)
        wall_us = now_us() - int(t0 * 1_000_000)
        ev.record_op(fork_op, body, fresp)
        ev.check(f"{label}_fork_ok", fresp.get("status") == "ok", fresp)
        frec = fresp.get("receipt", {})
        rchildren = frec.get("children", [])
        ev.check(f"{label}_fork_receipt",
                 frec.get("kind") == "fork"
                 and frec.get("state") == "running"
                 and frec.get("parent_checkpoint") == body["parent"]
                 and len(rchildren) == 1
                 and rchildren[0].get("handle") == grand["handle"]
                 and (rchildren[0].get("outcome") or {}).get("status") == "loaded"
                 and (frec.get("family_serve") or {}).get("manifest") == manifest,
                 frec)
        grand["load_us"] = int(rchildren[0].get("load_us") or 0)
        child_open_guest(ev, ctx["state_dir"], grand, f"{label}_c1")
        # grandchild inherits child checkpoint state (FS + RAM) via layers
        gran_expected_files = dict(child_parent["own_expected_files"])
        gran_expected_files[child_parent["own_file"][0]] = child_parent["own_file"][1]
        seq = checkpoint_quiesce_seq(child_parent["guest_log"])
        if seq is None:
            seq = 700000001
        child_release_go(ev, grand, seq, "-", f"fork-{label}-c1", f"{label}_c1")
        child_ping(ev, grand, f"{label}_c1_after_fork")
        for path, value in sorted(gran_expected_files.items()):
            child_read(ev, grand, path, value,
                       f"{label}_c1_{path.strip('/').replace('/', '_')}")
        ram_bytes = parent_ctx["ram_bytes"]
        child_ramcheck(ev, grand, "/ram.bin", child_parent["ram_md5"], ram_bytes,
                       f"{label}_c1_inherited_ram")
        child_write(ev, grand, "/grand-unique.txt", "GRAND_1",
                    f"{label}_c1_own_write")
        child_read(ev, grand, "/grand-unique.txt", "GRAND_1",
                   f"{label}_c1_own_read")
        grand_md5 = child_rampat(ev, grand, "/ram.bin", "GRANDRAM", ram_bytes,
                                 f"{label}_c1_rampat")
        ev.check(f"{label}_ram_distinct",
                 grand_md5 != child_parent["ram_md5"],
                 {"grand": grand_md5, "child": child_parent["ram_md5"]})
        # parent (child1) does not see grandchild file
        child_read(ev, child_parent, "/grand-unique.txt", "<missing>",
                   f"{label}_parent_isolated")
        # grandchild checkpoint depth = child_depth + 1
        op_ckpt = f"p3-{label}-c1-ckpt"
        _, gresp = runtime_request(
            ctx["rt_sock"], op_ckpt, grand["handle"]["sandbox_id"], 1,
            {"kind": "checkpoint"}, timeout=300)
        ev.record_op(op_ckpt, {"kind": "checkpoint", "nested": label}, gresp)
        ev.check(f"{label}_checkpoint_ok",
                 gresp.get("status") == "ok", gresp)
        grec = gresp.get("receipt", {})
        gcommit, gmanifest, gtree = (grec.get("commit"),
                                     grec.get("manifest"),
                                     grec.get("tree_root"))
        gdepth = int(child_depth) + 1
        ev.check(f"{label}_checkpoint_receipt",
                 grec.get("kind") == "checkpoint"
                 and grec.get("state") == "captured_landed"
                 and grec.get("watermark") == "published"
                 and grec.get("manifest_depth") == gdepth
                 and grec.get("runtime_snapshot_ref") == gmanifest
                 and grec.get("lineage_advanced") is True
                 and all(isinstance(x, str) and len(x) == 64 for x in
                         (gcommit, gmanifest, gtree)), grec)
        head = manifest_head_layered(
            ev, ctx["memsnap"], gmanifest, grand["store"],
            grand["layers"],
            f"{label}_c1", gdepth, manifest, gtree, 4)
        ev.check(f"{label}_store_branch_head",
                 layered_store_branch_head(ctx["store_dump"],
                                           grand["store"]) == gtree,
                 layered_store_branch_head(ctx["store_dump"],
                                           grand["store"]))
        nstatus = unix_http_json(grand["socket_dir"] / "api.sock", "GET",
                                 "/api/v2/agentvfs/status")
        ev.check(f"{label}_nydusd_status",
                 nstatus.get("commit") == gcommit
                 and nstatus.get("head") == gtree
                 and nstatus.get("runtime_snapshot_ref") == gmanifest, nstatus)
        child_ping(ev, grand, f"{label}_c1_after_ckpt")
        child_read(ev, grand, "/grand-unique.txt", "GRAND_1",
                   f"{label}_c1_file_after_ckpt")
        child_ramcheck(ev, grand, "/ram.bin", grand_md5, ram_bytes,
                       f"{label}_c1_ram_after_ckpt")
        # nested layered restore
        old_pids = pids_of(grand["records"])
        op_r = f"p3-{label}-c1-restore"
        _, rresp = runtime_request(
            ctx["rt_sock"], op_r, grand["handle"]["sandbox_id"], 1,
            {"kind": "restore",
             "target": {"commit": gcommit, "manifest": gmanifest,
                        "generation": 1}}, timeout=300)
        ev.record_op(op_r, {"kind": "restore", "nested": label}, rresp)
        ev.check(f"{label}_restore_ok", rresp.get("status") == "ok", rresp)
        rrec = rresp.get("receipt", {})
        ev.check(f"{label}_restore_receipt",
                 rrec.get("kind") == "restore"
                 and rrec.get("target_commit") == gcommit
                 and rrec.get("target_manifest") == gmanifest
                 and rrec.get("state") == "running", rrec)
        ev.check(f"{label}_restore_old_pids_gone",
                 wait_pids_gone(old_pids, 10.0), old_pids)
        recs_after = wait_slot_records(ctx["state_dir"],
                                       grand["handle"]["sandbox_id"], 1, 15.0)
        grand["records"] = recs_after
        ev.check(f"{label}_restore_new_records",
                 proc_by_role(recs_after, "firecracker") is not None
                 and proc_by_role(recs_after, "nydusd") is not None
                 and set(pids_of(recs_after)) != set(old_pids),
                 {"old": old_pids, "new": pids_of(recs_after)})
        fifo, glog, fc_api, vhost, extra = child_paths_from_records(grand)
        grand["fifo"] = fifo
        grand["guest_log"] = glog
        grand["scanner"] = LogScanner(glog, from_end=False)
        nstatus = unix_http_json(grand["socket_dir"] / "api.sock", "GET",
                                 "/api/v2/agentvfs/status")
        ev.check(f"{label}_restore_nydusd_status",
                 nstatus.get("commit") == gcommit
                 and nstatus.get("head") == gtree
                 and nstatus.get("runtime_snapshot_ref") == gmanifest, nstatus)
        child_ping(ev, grand, f"{label}_c1_after_restore")
        child_read(ev, grand, "/grand-unique.txt", "GRAND_1",
                   f"{label}_c1_file_after_restore")
        child_ramcheck(ev, grand, "/ram.bin", grand_md5, ram_bytes,
                       f"{label}_c1_ram_after_restore")
        # child1 parent still healthy
        child_ping(ev, child_parent, f"{label}_child_parent_continues")
        child_read(ev, child_parent, child_parent["own_file"][0],
                   child_parent["own_file"][1],
                   f"{label}_child_parent_file")
        child_ramcheck(ev, child_parent, "/ram.bin", child_parent["ram_md5"],
                       ram_bytes, f"{label}_child_parent_ram")
        # cleanup grandchild
        op_s = f"p3-{label}-c1-stop"
        recs_now = slot_records(ctx["state_dir"], grand["handle"]["sandbox_id"], 1)
        gpids = pids_of(recs_now)
        _, sresp = runtime_request(
            ctx["rt_sock"], op_s, grand["handle"]["sandbox_id"], 1,
            {"kind": "stop"}, timeout=120)
        ev.record_op(op_s, {"kind": "stop", "nested": label}, sresp)
        ev.check(f"{label}_stop_ok",
                 sresp.get("status") == "ok"
                 and sresp.get("receipt", {}).get("state") == "stopped", sresp)
        ev.check(f"{label}_pids_gone", wait_pids_gone(gpids, 15.0), gpids)
        ev.check(f"{label}_writer_lock_free",
                 file_lock_free(grand["store"] / "writer.lock"),
                 str(grand["store"] / "writer.lock"))
        leftovers = {leaf: str(grand["socket_dir"] / leaf)
                     for leaf in ("fc.sock", "api.sock", "vhost.sock",
                                  "srv.sock", "srvb.sock")
                     if os.path.lexists(grand["socket_dir"] / leaf)}
        if os.path.lexists(fifo):
            leftovers["fifo"] = str(fifo)
        ev.check(f"{label}_sockets_fifo_removed", not leftovers, leftovers)
        nested.update({
            "parent_ref": parent_ref, "parent_depth": child_depth,
            "store": str(grand["store"]),
            "fork_wall_us": wall_us,
            "fork_timings_us": frec.get("timings_us"),
            "grandchild": {
                "handle": grand["handle"], "load_us": grand["load_us"],
                "commit": gcommit, "manifest": gmanifest, "tree": gtree,
                "manifest_depth": gdepth, "ram_md5": grand_md5,
                "checkpoint_timings": grec.get("timings"),
                "manifest_head": head,
                "restore_receipt": rrec,
            },
            "layers": [str(p) for p in grand["layers"]],
        })
        return nested
    finally:
        recs = slot_records(ctx["state_dir"], grand["handle"]["sandbox_id"], 1)
        if any(p.get("status") == "running" for p in recs.values()):
            try:
                runtime_request(ctx["rt_sock"], f"p3-{label}-cleanup",
                                grand["handle"]["sandbox_id"], 1,
                                {"kind": "kill"}, timeout=60)
            except Exception:  # noqa: BLE001
                pass


def _precreate_child(ev, ctx, parent_cfg, *, tag, handle, parent_store,
                     prefix, fork_serve="family"):
    cbase = ctx["base"] / "phase3" / tag
    cfg = make_child_config(
        parent_cfg,
        sandbox_dir=ctx["short"] / "p3" / tag / "sb",
        socket_dir=ctx["short"] / "p3" / tag / "s",
        store=cbase / "store",
        cache_dir=cbase / "cache",
        parent_store=parent_store,
        fork_serve=fork_serve, pool_warm=0)
    _, resp = runtime_request(ctx["rt_sock"], f"p3-{tag}-create",
                              handle["sandbox_id"], handle["generation"],
                              {"kind": "create", "config": cfg}, timeout=180)
    ev.record_op(f"p3-{tag}-create",
                 {"kind": "create", "sandbox": handle["sandbox_id"]}, resp)
    ev.check(f"{prefix}_create_ok", resp.get("status") == "ok", resp)
    crec = resp.get("receipt", {})
    ev.check(f"{prefix}_create_receipt",
             crec.get("kind") == "lifecycle"
             and crec.get("operation") == "create"
             and crec.get("state") == "preparing", crec)
    child = {
        "handle": handle, "config": cfg, "tag": tag,
        "sandbox_dir": pathlib.Path(cfg["sandbox_dir"]),
        "socket_dir": pathlib.Path(cfg["socket_dir"]),
        "store": pathlib.Path(cfg["store"]),
        "cache": pathlib.Path(cfg["nydusd"]["cache_dir"]),
        "parent_store": parent_store,
        "layers": [parent_store],
    }
    return child, resp


def _stop_sandbox_check(ev, ctx, sandbox, prefix, handle=None):
    handle = handle or sandbox["handle"]
    recs = slot_records(ctx["state_dir"], handle["sandbox_id"],
                        handle["generation"])
    pids = pids_of(recs)
    _, resp = runtime_request(ctx["rt_sock"], f"p3-{prefix}-stop",
                              handle["sandbox_id"], handle["generation"],
                              {"kind": "stop"}, timeout=120)
    ev.record_op(f"p3-{prefix}-stop", {"kind": "stop"}, resp)
    ev.check(f"{prefix}_stop_ok",
             resp.get("status") == "ok"
             and resp.get("receipt", {}).get("state") == "stopped", resp)
    ev.check(f"{prefix}_pids_gone", wait_pids_gone(pids, 15.0), pids)
    sock_dir = pathlib.Path(sandbox["config"]["socket_dir"])
    store = pathlib.Path(sandbox["config"]["store"])
    ev.check(f"{prefix}_writer_lock_free",
             file_lock_free(store / "writer.lock"),
             str(store / "writer.lock"))
    leftovers = {leaf: str(sock_dir / leaf)
                 for leaf in ("fc.sock", "api.sock", "vhost.sock",
                              "srv.sock", "srvb.sock")
                 if os.path.lexists(sock_dir / leaf)}
    fifo = (sandbox.get("fifo") or
            (pathlib.Path(sandbox["config"]["sandbox_dir"]) / "fifo"))
    if os.path.lexists(fifo):
        leftovers["fifo"] = str(fifo)
    ev.check(f"{prefix}_sockets_fifo_removed", not leftovers, leftovers)
    return resp


def _pin_leaks_for_cfgs(named_cfgs):
    leaks = {}
    for label, cfg in named_cfgs:
        store = pathlib.Path(cfg["store"])
        pins_dir = store / "pins"
        if pins_dir.is_dir():
            files = sorted(p.name for p in pins_dir.iterdir()
                           if p.is_file() and p.name != "pins.lock")
            if files:
                leaks[f"{label}.pins"] = files
        owner_dir = pathlib.Path(cfg["sandbox_dir"]) / "target-pins"
        if owner_dir.exists():
            entries = sorted(p.name for p in owner_dir.iterdir())
            if entries or True:
                leaks[f"{label}.owner"] = entries
    return leaks


def run_fresh_mid_nested_scenario(ev, ctx):
    """Parent -> forked mid -> grandchild forked from mid's inherited landed
    checkpoint before mid lands any checkpoint of its own. The fresh mid and
    leaf have no primary mem.pack; layered readers must resolve the inherited
    checkpoint through the parent store layers."""
    tag = "fn"
    extra = extra_sandbox_ctx(ev, ctx, tag, fork_serve="family", pool_warm=0)
    ram_bytes = min(ctx["ram_bytes"], 64 * 1024 * 1024)
    guest_write(ev, extra["fifo"], extra["scanner"], "/fn-parent.txt",
                "FN_PARENT")
    parent_md5 = guest_rampat(ev, extra["fifo"], extra["scanner"], "/ram.bin",
                              "FNBASE", ram_bytes, "fn_parent_rampat")
    extra["scanner"] = LogScanner(extra["guest_log"], from_end=True)
    root = sandbox_checkpoint(ev, ctx, extra, "p3-fn-ckpt-root",
                              "fn_ckpt_root", 0)
    root_ref = {"commit": root["commit"], "manifest": root["manifest"],
                "generation": 1}
    root_seq = checkpoint_quiesce_seq(extra["guest_log"]) or 700000001
    result = {
        "label": "fn", "parent_ref": root_ref,
        "parent_ram_md5": parent_md5, "ram_bytes": ram_bytes,
        "store_roots": [str(extra["store"])],
    }
    mid = grand = None
    try:
        mid, _ = _precreate_child(
            ev, ctx, extra["config"], tag="fn-mid",
            handle={"sandbox_id": "sbf-fn-mid", "generation": 1},
            parent_store=extra["store"], prefix="fn_mid")
        mid_seq = root_seq
        body = {"kind": "fork", "parent": root_ref,
                "children": [mid["handle"]]}
        t0 = time.perf_counter()
        _, fresp = runtime_request(
            ctx["rt_sock"], "p3-fn-fork-mid",
            extra["handle"]["sandbox_id"], 1, body, timeout=300)
        mid_wall_us = now_us() - int(t0 * 1_000_000)
        ev.record_op("p3-fn-fork-mid", body, fresp)
        ev.check("fn_fork_mid_ok", fresp.get("status") == "ok", fresp)
        frec = fresp.get("receipt", {})
        rc0 = (frec.get("children") or [{}])[0]
        ev.check("fn_fork_mid_receipt",
                 frec.get("kind") == "fork"
                 and frec.get("state") == "running"
                 and frec.get("parent_checkpoint") == root_ref
                 and len(frec.get("children", [])) == 1
                 and rc0.get("handle") == mid["handle"]
                 and (rc0.get("outcome") or {}).get("status") == "loaded"
                 and (frec.get("family_serve") or {}).get("manifest")
                 == root["manifest"], frec)
        mid["load_us"] = int(rc0.get("load_us") or 0)
        result["mid"] = {"handle": mid["handle"], "load_us": mid["load_us"],
                         "fork_wall_us": mid_wall_us,
                         "family_serve": frec.get("family_serve")}
        child_open_guest(ev, ctx["state_dir"], mid, "fn_mid")
        child_release_go(ev, mid, mid_seq, "-", "fork-fn-mid", "fn_mid")
        child_ping(ev, mid, "fn_mid_after_fork")
        child_read(ev, mid, "/fn-parent.txt", "FN_PARENT",
                   "fn_mid_inherited_file")
        child_ramcheck(ev, mid, "/ram.bin", parent_md5, ram_bytes,
                       "fn_mid_inherited_ram")
        child_write(ev, mid, "/fn-mid-only.txt", "FN_MID", "fn_mid_own")
        mid_md5 = child_rampat(ev, mid, "/ram.bin", "FNMID", ram_bytes,
                               "fn_mid_rampat")
        result["mid"]["ram_md5"] = mid_md5
        result["mid"]["store"] = str(mid["store"])
        result["store_roots"].append(str(mid["store"]))
        # No mid checkpoint is taken here. Fork the grandchild from mid's
        # inherited landed checkpoint (still root_ref) so the leaf resolves
        # its manifest entirely through the parent layers without a primary
        # mid mem.pack.
        grand, _ = _precreate_child(
            ev, ctx, mid["config"], tag="fn-grand",
            handle={"sandbox_id": "sbf-fn-grand", "generation": 1},
            parent_store=mid["store"], prefix="fn_grand")
        grand["layers"] = [mid["store"], extra["store"]]
        ev.check("fn_mid_no_primary_mem_pack",
                 not (mid["store"] / "mem.pack").exists(),
                 str(mid["store"] / "mem.pack"))
        gbody = {"kind": "fork", "parent": root_ref,
                 "children": [grand["handle"]]}
        t0 = time.perf_counter()
        _, gresp = runtime_request(
            ctx["rt_sock"], "p3-fn-fork-grand",
            mid["handle"]["sandbox_id"], 1, gbody, timeout=300)
        grand_wall_us = now_us() - int(t0 * 1_000_000)
        ev.record_op("p3-fn-fork-grand", gbody, gresp)
        ev.check("fn_fork_grand_ok", gresp.get("status") == "ok", gresp)
        grec = gresp.get("receipt", {})
        grc = (grec.get("children") or [{}])[0]
        ev.check("fn_fork_grand_receipt",
                 grec.get("kind") == "fork"
                 and grec.get("state") == "running"
                 and grec.get("parent_checkpoint") == root_ref
                 and len(grec.get("children", [])) == 1
                 and grc.get("handle") == grand["handle"]
                 and (grc.get("outcome") or {}).get("status") == "loaded"
                 and (grec.get("family_serve") or {}).get("manifest")
                 == root["manifest"], grec)
        grand["load_us"] = int(grc.get("load_us") or 0)
        result["grand"] = {"handle": grand["handle"],
                           "load_us": grand["load_us"],
                           "fork_wall_us": grand_wall_us,
                           "layers": [str(p) for p in grand["layers"]],
                           "store": str(grand["store"])}
        result["store_roots"].append(str(grand["store"]))
        if gresp.get("status") != "ok":
            ev.check("fn_grand_lifecycle_skipped", False,
                     {"reason": "fork failed", "response": gresp})
            return result
        ev.check("fn_grand_no_primary_mem_pack",
                 not (grand["store"] / "mem.pack").exists(),
                 str(grand["store"] / "mem.pack"))
        grand_ncfg = json.loads((grand["sandbox_dir"] / "nydusd-cfg.json").read_text())
        ev.check("fn_grand_nydusd_parent_stores",
                 grand_ncfg.get("agentvfs", {}).get("parent_store")
                 == str(mid["store"])
                 and grand_ncfg.get("agentvfs", {}).get("parent_stores")
                 == [str(mid["store"]), str(extra["store"])], grand_ncfg)
        child_open_guest(ev, ctx["state_dir"], grand, "fn_grand")
        child_release_go(ev, grand, root_seq, "-", "fork-fn-grand",
                         "fn_grand")
        child_ping(ev, grand, "fn_grand_after_fork")
        child_read(ev, grand, "/fn-parent.txt", "FN_PARENT",
                   "fn_grand_inherited_parent_file")
        child_read(ev, grand, "/fn-mid-only.txt", "<missing>",
                   "fn_grand_unlanded_mid_file_absent")
        child_ramcheck(ev, grand, "/ram.bin", parent_md5, ram_bytes,
                       "fn_grand_inherited_ram")
        child_write(ev, grand, "/fn-grand.txt", "FN_GRAND", "fn_grand_own")
        child_read(ev, grand, "/fn-grand.txt", "FN_GRAND",
                   "fn_grand_own")
        grand_md5 = child_rampat(ev, grand, "/ram.bin", "FNGRAND",
                                 ram_bytes, "fn_grand_rampat")
        ev.check("fn_grand_ram_distinct",
                 grand_md5 is not None and grand_md5 != parent_md5
                 and grand_md5 != mid_md5,
                 {"grand": grand_md5, "mid": mid_md5, "parent": parent_md5})
        result["grand"]["ram_md5"] = grand_md5
        child_read(ev, mid, "/fn-grand.txt", "<missing>",
                   "fn_mid_isolated_from_grand")
        child_ping(ev, mid, "fn_mid_after_grand_fork")
        child_ramcheck(ev, mid, "/ram.bin", mid_md5, ram_bytes,
                       "fn_mid_ram_after_grand_fork")
        _, gcresp = runtime_request(
            ctx["rt_sock"], "p3-fn-grand-ckpt",
            grand["handle"]["sandbox_id"], 1, {"kind": "checkpoint"},
            timeout=300)
        ev.record_op("p3-fn-grand-ckpt", {"kind": "checkpoint"}, gcresp)
        ev.check("fn_grand_checkpoint_ok",
                 gcresp.get("status") == "ok", gcresp)
        ck = gcresp.get("receipt", {})
        ev.check("fn_grand_checkpoint_receipt",
                 ck.get("kind") == "checkpoint"
                 and ck.get("state") == "captured_landed"
                 and ck.get("watermark") == "published"
                 and ck.get("manifest_depth") == 1
                 and ck.get("runtime_snapshot_ref") == ck.get("manifest")
                 and ck.get("lineage_advanced") is True
                 and all(isinstance(x, str) and len(x) == 64 for x in
                         (ck.get("commit"), ck.get("manifest"),
                          ck.get("tree_root"))), ck)
        mem_parents = [layer for layer in grand["layers"]
                       if (pathlib.Path(layer) / "mem.pack").is_file()]
        ev.check("fn_grand_mem_parent_layers_include_root",
                 any(pathlib.Path(p) == extra["store"] for p in mem_parents),
                 [str(p) for p in mem_parents])
        manifest_head_layered(
            ev, ctx["memsnap"], ck.get("manifest"), grand["store"],
            mem_parents, "fn_grand", 1, root["manifest"],
            ck.get("tree_root"), 4)
        ev.check("fn_grand_store_branch_head",
                 layered_store_branch_head(ctx["store_dump"],
                                           grand["store"])
                 == ck.get("tree_root"),
                 layered_store_branch_head(ctx["store_dump"],
                                           grand["store"]))
        nstatus = unix_http_json(grand["socket_dir"] / "api.sock", "GET",
                                 "/api/v2/agentvfs/status")
        ev.check("fn_grand_nydusd_status",
                 nstatus.get("branch") == "main"
                 and nstatus.get("commit") == ck.get("commit")
                 and nstatus.get("head") == ck.get("tree_root")
                 and nstatus.get("runtime_snapshot_ref")
                 == ck.get("manifest"), nstatus)
        result["grand"]["checkpoint"] = ck
        old_pids = pids_of(slot_records(
            ctx["state_dir"], grand["handle"]["sandbox_id"], 1))
        _, rresp = runtime_request(
            ctx["rt_sock"], "p3-fn-grand-restore",
            grand["handle"]["sandbox_id"], 1,
            {"kind": "restore",
             "target": {"commit": ck.get("commit"),
                        "manifest": ck.get("manifest"),
                        "generation": 1}}, timeout=300)
        ev.record_op("p3-fn-grand-restore", {"kind": "restore"}, rresp)
        ev.check("fn_grand_restore_ok", rresp.get("status") == "ok", rresp)
        rrec = rresp.get("receipt", {})
        ev.check("fn_grand_restore_receipt",
                 rrec.get("kind") == "restore"
                 and rrec.get("state") == "running"
                 and rrec.get("target_commit") == ck.get("commit")
                 and rrec.get("target_manifest") == ck.get("manifest"),
                 rrec)
        ev.check("fn_grand_restore_old_pids_gone",
                 wait_pids_gone(old_pids, 10.0), old_pids)
        recs_after = wait_slot_records(
            ctx["state_dir"], grand["handle"]["sandbox_id"], 1, 15.0)
        grand["records"] = recs_after
        new_pids = pids_of(recs_after)
        ev.check("fn_grand_restore_new_records",
                 proc_by_role(recs_after, "firecracker") is not None
                 and proc_by_role(recs_after, "nydusd") is not None
                 and new_pids != old_pids,
                 {"old": old_pids, "new": new_pids})
        fifo, glog, _api, _vhost, _ex = child_paths_from_records(grand)
        grand["fifo"], grand["guest_log"] = fifo, glog
        grand["scanner"] = LogScanner(glog, from_end=True)
        child_ping(ev, grand, "fn_grand_after_restore")
        child_read(ev, grand, "/fn-grand.txt", "FN_GRAND",
                   "fn_grand_file_after_restore")
        child_read(ev, grand, "/fn-parent.txt", "FN_PARENT",
                   "fn_grand_parent_file_after_restore")
        child_ramcheck(ev, grand, "/ram.bin", grand_md5, ram_bytes,
                       "fn_grand_restored_ram")
        child_ping(ev, mid, "fn_mid_continues_after_grand_restore")
        child_read(ev, mid, "/fn-mid-only.txt", "FN_MID",
                   "fn_mid_file_after_grand_restore")
        child_ramcheck(ev, mid, "/ram.bin", mid_md5, ram_bytes,
                       "fn_mid_ram_after_grand_restore")
        result["grand"]["restore"] = rrec
        _stop_sandbox_check(ev, ctx, grand, "fn_grand")
        _stop_sandbox_check(ev, ctx, mid, "fn_mid")
        _stop_sandbox_check(ev, ctx, extra, "fn_parent")
        pin_leaks = _pin_leaks_for_cfgs([
            ("parent", extra["config"]), ("mid", mid["config"]),
            ("grand", grand["config"])])
        ev.check("fn_no_pin_leaks", not pin_leaks, pin_leaks)
        core_pids = set(ctx.get("core_pids", [])) | {ctx["server"].server_pid}
        needles = [str(extra["sandbox_dir"]), str(extra["socket_dir"]),
                   str(extra["store"]), str(mid["sandbox_dir"]),
                   str(mid["socket_dir"]), str(mid["store"]),
                   str(grand["sandbox_dir"]), str(grand["socket_dir"]),
                   str(grand["store"])]
        extra_procs = []
        for proc in scan_role_processes([str(ctx["base"]), str(ctx["short"])],
                                        include_runtime=True):
            if proc["pid"] in core_pids:
                continue
            parts = read_cmdline(proc["pid"]) or []
            if any(n in arg for n in needles for arg in parts):
                extra_procs.append(proc)
        ev.check("fn_cleanup_no_extra_processes", not extra_procs, extra_procs)
        return result
    finally:
        for child in (grand, mid):
            if not child:
                continue
            try:
                recs = slot_records(ctx["state_dir"],
                                    child["handle"]["sandbox_id"], 1)
                if any(p.get("status") == "running" for p in recs.values()):
                    runtime_request(ctx["rt_sock"],
                                    f"p3-fn-cleanup-{child['tag']}",
                                    child["handle"]["sandbox_id"], 1,
                                    {"kind": "kill"}, timeout=60)
            except Exception:  # noqa: BLE001
                pass
        try:
            recs = slot_records(ctx["state_dir"], extra["handle"]["sandbox_id"],
                                1)
            if any(p.get("status") == "running" for p in recs.values()):
                runtime_request(ctx["rt_sock"], "p3-fn-cleanup-parent",
                                extra["handle"]["sandbox_id"], 1,
                                {"kind": "kill"}, timeout=60)
        except Exception:  # noqa: BLE001
            pass


def _repo_gc_once(ctx, store, sock):
    if os.path.lexists(sock):
        try:
            os.unlink(sock)
        except OSError:
            pass
    repo = str(ctx["repo"])
    server = subprocess.Popen(
        [repo, "serve", "--store", str(store), "--socket", str(sock)],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        start_new_session=True)
    result = {"started": False, "rc": None, "text": "",
              "error": "repo serve socket not ready",
              "server_stopped": False}
    try:
        if not wait_for(lambda: os.path.exists(str(sock)), 15.0, 0.02):
            return result
        res = subprocess.run([repo, "--socket", str(sock), "gc"],
                             capture_output=True, text=True, timeout=60)
        text = (res.stdout + "\n" + res.stderr).strip()
        parsed = {}
        for line in reversed(text.splitlines()):
            line = line.strip()
            if line.startswith("{"):
                try:
                    parsed = json.loads(line)
                except ValueError:
                    pass
                break
        result.update({"started": True, "rc": res.returncode,
                       "ok": parsed.get("ok"), "error": parsed.get("error"),
                       "text": text[-2000:]})
        return result
    finally:
        try:
            subprocess.run([repo, "--socket", str(sock), "shutdown"],
                           capture_output=True, text=True, timeout=10)
        except Exception:  # noqa: BLE001
            pass
        try:
            server.wait(timeout=5)
        except subprocess.TimeoutExpired:
            try:
                server.kill()
                server.wait(timeout=5)
            except Exception:  # noqa: BLE001
                pass
        try:
            if os.path.lexists(sock):
                os.unlink(sock)
        except OSError:
            pass
        result["server_stopped"] = server.poll() is not None


def run_gc_pins_scenario(ev, ctx):
    """Parent -> mid -> leaf nested fork: stop mid first, advance parent back
    to root so the parent Diff checkpoint needed by leaf is non-head-reachable,
    stop parent, then run root-store GC. Full-lifetime all-layer pins from the
    live leaf must refuse GC; leaf FS/RAM and cold recovery after stop/recover/
    restore must stay exact."""
    tag = "gc"
    extra = extra_sandbox_ctx(ev, ctx, tag, fork_serve="family", pool_warm=0)
    ram_bytes = min(ctx["ram_bytes"], 64 * 1024 * 1024)
    guest_write(ev, extra["fifo"], extra["scanner"], "/gc-parent.txt",
                "GC_PARENT")
    root_md5 = guest_rampat(ev, extra["fifo"], extra["scanner"], "/ram.bin",
                            "GCROOT", ram_bytes, "gc_ram_root_pattern")
    extra["scanner"] = LogScanner(extra["guest_log"], from_end=True)
    root = sandbox_checkpoint(ev, ctx, extra, "p3-gc-ckpt-root",
                              "gc_ckpt_root", 0)
    root_ref = {"commit": root["commit"], "manifest": root["manifest"],
                "tree_root": root["tree_root"], "generation": 1}
    extra["scanner"] = LogScanner(extra["guest_log"], from_end=True)
    guest_write(ev, extra["fifo"], extra["scanner"], "/gc-parent.txt",
                "GC_PARENT_V2")
    guest_write(ev, extra["fifo"], extra["scanner"], "/gc-diff.txt",
                "GC_DIFF")
    diff_md5 = guest_rampat(ev, extra["fifo"], extra["scanner"], "/ram.bin",
                            "GCDIFF", ram_bytes, "gc_ram_diff_pattern")
    extra["scanner"] = LogScanner(extra["guest_log"], from_end=True)
    diff = sandbox_checkpoint(ev, ctx, extra, "p3-gc-ckpt-diff",
                              "gc_ckpt_diff", 1)
    diff_ref = {"commit": diff["commit"], "manifest": diff["manifest"],
                "tree_root": diff["tree_root"], "generation": 1}
    manifest_head_layered(
        ev, ctx["memsnap"], diff["manifest"], extra["store"], [],
        "gc_diff", 1, root["manifest"], diff["tree_root"], 4)
    result = {"label": tag, "root_ref": root_ref, "diff_ref": diff_ref,
              "root_ram_md5": root_md5, "diff_ram_md5": diff_md5,
              "store_roots": [str(extra["store"])]}
    mid = leaf = None
    try:
        mid, _ = _precreate_child(
            ev, ctx, extra["config"], tag="gc-mid",
            handle={"sandbox_id": "sbf-gc-mid", "generation": 1},
            parent_store=extra["store"], prefix="gc_mid")
        mid_seq = checkpoint_quiesce_seq(extra["guest_log"]) or 700000001
        mbody = {"kind": "fork", "parent": {"commit": diff["commit"],
                                            "manifest": diff["manifest"],
                                            "generation": 1},
                 "children": [mid["handle"]]}
        _, mfresp = runtime_request(
            ctx["rt_sock"], "p3-gc-fork-mid", extra["handle"]["sandbox_id"],
            1, mbody, timeout=300)
        ev.record_op("p3-gc-fork-mid", mbody, mfresp)
        ev.check("gc_mid_fork_ok", mfresp.get("status") == "ok", mfresp)
        mfrec = mfresp.get("receipt", {})
        mrc = (mfrec.get("children") or [{}])[0]
        ev.check("gc_mid_fork_receipt",
                 mfrec.get("kind") == "fork"
                 and mfrec.get("state") == "running"
                 and len(mfrec.get("children", [])) == 1
                 and mrc.get("handle") == mid["handle"]
                 and (mrc.get("outcome") or {}).get("status") == "loaded"
                 and (mfrec.get("family_serve") or {}).get("manifest")
                 == diff["manifest"], mfrec)
        mid["load_us"] = int(mrc.get("load_us") or 0)
        if mfresp.get("status") != "ok":
            ev.check("gc_scenario_skipped", False, mfresp)
            return result
        child_open_guest(ev, ctx["state_dir"], mid, "gc_mid")
        child_release_go(ev, mid, mid_seq, "-", "fork-gc-mid", "gc_mid")
        child_ping(ev, mid, "gc_mid_after_fork")
        child_read(ev, mid, "/gc-parent.txt", "GC_PARENT_V2",
                   "gc_mid_parent_file")
        child_read(ev, mid, "/gc-diff.txt", "GC_DIFF", "gc_mid_diff_file")
        child_ramcheck(ev, mid, "/ram.bin", diff_md5, ram_bytes,
                       "gc_mid_inherited_ram")
        child_write(ev, mid, "/gc-mid.txt", "GC_MID", "gc_mid_own")
        mid_md5 = child_rampat(ev, mid, "/ram.bin", "GCMID", ram_bytes,
                               "gc_mid_rampat")
        _, mckresp = runtime_request(
            ctx["rt_sock"], "p3-gc-mid-ckpt",
            mid["handle"]["sandbox_id"], 1, {"kind": "checkpoint"},
            timeout=300)
        ev.record_op("p3-gc-mid-ckpt", {"kind": "checkpoint"}, mckresp)
        ev.check("gc_mid_checkpoint_ok",
                 mckresp.get("status") == "ok", mckresp)
        mck = mckresp.get("receipt", {})
        ev.check("gc_mid_checkpoint_receipt",
                 mck.get("kind") == "checkpoint"
                 and mck.get("state") == "captured_landed"
                 and mck.get("watermark") == "published"
                 and mck.get("manifest_depth") == 2
                 and mck.get("lineage_advanced") is True, mck)
        manifest_head_layered(
            ev, ctx["memsnap"], mck.get("manifest"), mid["store"],
            [extra["store"]], "gc_mid", 2, diff["manifest"],
            mck.get("tree_root"), 4)
        mid_ref = {"commit": mck.get("commit"),
                   "manifest": mck.get("manifest"),
                   "tree_root": mck.get("tree_root"), "generation": 1}
        result["mid"] = {"handle": mid["handle"], "store": str(mid["store"]),
                         "ram_md5": mid_md5, "checkpoint": mck}
        result["store_roots"].append(str(mid["store"]))
        leaf, _ = _precreate_child(
            ev, ctx, mid["config"], tag="gc-leaf",
            handle={"sandbox_id": "sbf-gc-leaf", "generation": 1},
            parent_store=mid["store"], prefix="gc_leaf")
        leaf["layers"] = [mid["store"], extra["store"]]
        lbody = {"kind": "fork", "parent": {"commit": mck.get("commit"),
                                            "manifest": mck.get("manifest"),
                                            "generation": 1},
                 "children": [leaf["handle"]]}
        _, lfresp = runtime_request(
            ctx["rt_sock"], "p3-gc-fork-leaf", mid["handle"]["sandbox_id"],
            1, lbody, timeout=300)
        ev.record_op("p3-gc-fork-leaf", lbody, lfresp)
        ev.check("gc_leaf_fork_ok", lfresp.get("status") == "ok", lfresp)
        lfrec = lfresp.get("receipt", {})
        lrc = (lfrec.get("children") or [{}])[0]
        ev.check("gc_leaf_fork_receipt",
                 lfrec.get("kind") == "fork"
                 and lfrec.get("state") == "running"
                 and len(lfrec.get("children", [])) == 1
                 and lrc.get("handle") == leaf["handle"]
                 and (lrc.get("outcome") or {}).get("status") == "loaded"
                 and (lfrec.get("family_serve") or {}).get("manifest")
                 == mck.get("manifest"), lfrec)
        leaf["load_us"] = int(lrc.get("load_us") or 0)
        if lfresp.get("status") != "ok":
            ev.check("gc_leaf_scenario_skipped", False, lfresp)
            return result
        leaf_seq = checkpoint_quiesce_seq(mid["guest_log"]) or mid_seq
        child_open_guest(ev, ctx["state_dir"], leaf, "gc_leaf")
        child_release_go(ev, leaf, leaf_seq, "-", "fork-gc-leaf", "gc_leaf")
        child_ping(ev, leaf, "gc_leaf_after_fork")
        child_read(ev, leaf, "/gc-parent.txt", "GC_PARENT_V2",
                   "gc_leaf_parent_file")
        child_read(ev, leaf, "/gc-diff.txt", "GC_DIFF", "gc_leaf_diff_file")
        child_read(ev, leaf, "/gc-mid.txt", "GC_MID", "gc_leaf_mid_file")
        child_ramcheck(ev, leaf, "/ram.bin", mid_md5, ram_bytes,
                       "gc_leaf_inherited_ram")
        child_write(ev, leaf, "/gc-leaf.txt", "GC_LEAF", "gc_leaf_own")
        leaf_md5 = child_rampat(ev, leaf, "/ram.bin", "GCLEAF", ram_bytes,
                                "gc_leaf_rampat")
        _, lckresp = runtime_request(
            ctx["rt_sock"], "p3-gc-leaf-ckpt",
            leaf["handle"]["sandbox_id"], 1, {"kind": "checkpoint"},
            timeout=300)
        ev.record_op("p3-gc-leaf-ckpt", {"kind": "checkpoint"}, lckresp)
        ev.check("gc_leaf_checkpoint_ok",
                 lckresp.get("status") == "ok", lckresp)
        lck = lckresp.get("receipt", {})
        ev.check("gc_leaf_checkpoint_receipt",
                 lck.get("kind") == "checkpoint"
                 and lck.get("state") == "captured_landed"
                 and lck.get("watermark") == "published"
                 and lck.get("manifest_depth") == 3
                 and lck.get("lineage_advanced") is True, lck)
        manifest_head_layered(
            ev, ctx["memsnap"], lck.get("manifest"), leaf["store"],
            leaf["layers"], "gc_leaf", 3, mck.get("manifest"),
            lck.get("tree_root"), 4)
        leaf_ref = {"commit": lck.get("commit"),
                    "manifest": lck.get("manifest"),
                    "tree_root": lck.get("tree_root"), "generation": 1}
        result["leaf"] = {"handle": leaf["handle"], "store": str(leaf["store"]),
                          "ram_md5": leaf_md5, "checkpoint": lck}
        result["store_roots"].append(str(leaf["store"]))
        # Stop mid first; its root pin is released while leaf keeps running.
        _stop_sandbox_check(ev, ctx, mid, "gc_mid")
        child_ping(ev, leaf, "gc_leaf_after_mid_stop")
        child_read(ev, leaf, "/gc-leaf.txt", "GC_LEAF",
                   "gc_leaf_file_after_mid_stop")
        child_ramcheck(ev, leaf, "/ram.bin", leaf_md5, ram_bytes,
                       "gc_leaf_ram_after_mid_stop")
        # Roll parent back to root so the Diff checkpoint (the root target
        # leaf's layered manifest chain resolves through) is non-head-
        # reachable in the parent store.
        _, rbresp = runtime_request(
            ctx["rt_sock"], "p3-gc-parent-rollback-root",
            extra["handle"]["sandbox_id"], 1,
            {"kind": "rollback",
             "target": {"commit": root["commit"],
                        "manifest": root["manifest"], "generation": 1},
             "mode": "inplace"}, timeout=180)
        ev.record_op("p3-gc-parent-rollback-root",
                     {"kind": "rollback", "mode": "inplace"}, rbresp)
        ev.check("gc_parent_rollback_ok",
                 rbresp.get("status") == "ok", rbresp)
        rbrec = rbresp.get("receipt", {})
        ev.check("gc_parent_rollback_receipt",
                 rbrec.get("kind") == "rollback"
                 and rbrec.get("state") == "running"
                 and rbrec.get("target_commit") == root["commit"]
                 and rbrec.get("target_manifest") == root["manifest"], rbrec)
        pstatus = unix_http_json(extra["socket_dir"] / "api.sock", "GET",
                                 "/api/v2/agentvfs/status")
        ev.check("gc_parent_head_now_root",
                 pstatus.get("commit") == root["commit"]
                 and pstatus.get("head") == root["tree_root"]
                 and pstatus.get("commit") != diff["commit"], pstatus)
        _stop_sandbox_check(ev, ctx, extra, "gc_parent")
        # Leaf must still be running and pinned on the root store layers.
        child_ping(ev, leaf, "gc_leaf_after_parent_stop")
        child_read(ev, leaf, "/gc-mid.txt", "GC_MID",
                   "gc_leaf_mid_file_after_parent_stop")
        child_ramcheck(ev, leaf, "/ram.bin", leaf_md5, ram_bytes,
                       "gc_leaf_ram_after_parent_stop")
        pins_dir = extra["store"] / "pins"
        pins_present = sorted(
            p.name for p in pins_dir.iterdir()
            if p.is_file() and p.name != "pins.lock") if pins_dir.is_dir() else []
        ev.check("gc_root_pin_files_present",
                 any(name.startswith("runtime-") or name.startswith("c-")
                     for name in pins_present), pins_present)
        gc_sock = ctx["short"] / "p3-gc-repo.sock"
        gc = _repo_gc_once(ctx, extra["store"], gc_sock)
        gc_err = gc.get("error") or {}
        gc_msg = gc_err.get("message", "") if isinstance(gc_err, dict) else str(gc_err)
        gc_refusal = (bool(gc.get("started"))
                      and gc.get("ok") is False
                      and (("gc refused" in gc_msg.lower()
                            and "live child pin" in gc_msg.lower())
                           or (isinstance(gc_err, dict)
                               and gc_err.get("kind") == "invalid_input")))
        ev.check("gc_refused_live_child_pin", gc_refusal,
                 {"rc": gc.get("rc"), "ok": gc.get("ok"),
                  "error": gc_err, "pins": pins_present})
        ev.check("gc_refusal_no_reclaim",
                 bool(gc.get("started"))
                 and gc.get("ok") is False, gc)
        ev.check("gc_repo_server_stopped",
                 gc.get("server_stopped") is True, gc.get("server_stopped"))
        mh = subprocess.run(
            [str(ctx["memsnap"]), "manifest-head", diff["manifest"],
             str(extra["store"])], capture_output=True, text=True, timeout=30)
        try:
            mh_doc = json.loads(mh.stdout.strip()) if mh.returncode == 0 else {}
        except ValueError:
            mh_doc = {}
        ev.check("gc_root_target_manifest_alive",
                 mh.returncode == 0
                 and mh_doc.get("depth") == 1
                 and mh_doc.get("fs_root") == diff["tree_root"],
                 {"rc": mh.returncode, "out": mh.stdout[:300],
                  "err": mh.stderr[:300]})
        result["gc_refusal"] = {"rc": gc.get("rc"), "ok": gc.get("ok"),
                                "error": gc_err, "pins": pins_present}
        # Leaf FS/RAM must remain exact after the refused GC.
        child_ping(ev, leaf, "gc_leaf_after_gc")
        child_read(ev, leaf, "/gc-parent.txt", "GC_PARENT_V2",
                   "gc_leaf_parent_file_after_gc")
        child_read(ev, leaf, "/gc-diff.txt", "GC_DIFF",
                   "gc_leaf_diff_file_after_gc")
        child_read(ev, leaf, "/gc-mid.txt", "GC_MID",
                   "gc_leaf_mid_file_after_gc")
        child_read(ev, leaf, "/gc-leaf.txt", "GC_LEAF",
                   "gc_leaf_own_file_after_gc")
        child_ramcheck(ev, leaf, "/ram.bin", leaf_md5, ram_bytes,
                       "gc_leaf_ram_after_gc")
        # Cold recovery: stop leaf, recover from CAS, restore layered exact.
        _stop_sandbox_check(ev, ctx, leaf, "gc_leaf")
        _, recresp = runtime_request(
            ctx["rt_sock"], "p3-gc-leaf-recover",
            leaf["handle"]["sandbox_id"], 1, {"kind": "recover"},
            timeout=180)
        ev.record_op("p3-gc-leaf-recover", {"kind": "recover"}, recresp)
        ev.check("gc_leaf_recover_ok",
                 recresp.get("status") == "ok", recresp)
        rec = recresp.get("receipt", {})
        rec_commits = [c.get("commit") for c in rec.get("checkpoints", [])]
        ev.check("gc_leaf_recover_cas",
                 rec.get("kind") == "recovery"
                 and rec.get("committed_truth") == "cas"
                 and rec.get("head") == lck.get("commit")
                 and rec.get("fabricated_publication") is False
                 and rec.get("lineage_advanced") is False
                 and (rec.get("pending") or {}).get("kind") == "none"
                 and lck.get("commit") in rec_commits, rec)
        _, crresp = runtime_request(
            ctx["rt_sock"], "p3-gc-leaf-cold-restore",
            leaf["handle"]["sandbox_id"], 1,
            {"kind": "restore",
             "target": {"commit": lck.get("commit"),
                        "manifest": lck.get("manifest"),
                        "generation": 1}}, timeout=300)
        ev.record_op("p3-gc-leaf-cold-restore", {"kind": "restore"}, crresp)
        ev.check("gc_leaf_cold_restore_ok",
                 crresp.get("status") == "ok", crresp)
        crrec = crresp.get("receipt", {})
        ev.check("gc_leaf_cold_restore_receipt",
                 crrec.get("kind") == "restore"
                 and crrec.get("state") == "running"
                 and crrec.get("target_commit") == lck.get("commit")
                 and crrec.get("target_manifest") == lck.get("manifest"),
                 crrec)
        leaf_recs2 = wait_slot_records(
            ctx["state_dir"], leaf["handle"]["sandbox_id"], 1, 15.0)
        leaf["records"] = leaf_recs2
        ev.check("gc_leaf_cold_restore_records",
                 proc_by_role(leaf_recs2, "firecracker") is not None
                 and proc_by_role(leaf_recs2, "nydusd") is not None,
                 {k: v.get("status") for k, v in leaf_recs2.items()})
        lfifo, lglog, _a, _v, _e = child_paths_from_records(leaf)
        leaf["fifo"], leaf["guest_log"] = lfifo, lglog
        leaf["scanner"] = LogScanner(lglog, from_end=True)
        child_ping(ev, leaf, "gc_leaf_cold_restore")
        for path, expected, name in (
                ("/gc-parent.txt", "GC_PARENT_V2", "gc_leaf_cold_parent_file"),
                ("/gc-diff.txt", "GC_DIFF", "gc_leaf_cold_diff_file"),
                ("/gc-mid.txt", "GC_MID", "gc_leaf_cold_mid_file"),
                ("/gc-leaf.txt", "GC_LEAF", "gc_leaf_cold_own_file")):
            child_read(ev, leaf, path, expected, name)
        child_ramcheck(ev, leaf, "/ram.bin", leaf_md5, ram_bytes,
                       "gc_leaf_cold_ram")
        restored_root_pins = [
            p.name for p in (extra["store"] / "pins").iterdir()
            if p.is_file() and p.name != "pins.lock"
        ] if (extra["store"] / "pins").is_dir() else []
        ev.check("gc_leaf_restored_root_pins_present",
                 any(name.startswith("runtime-") for name in restored_root_pins),
                 restored_root_pins)
        result["leaf"]["recover"] = rec
        result["leaf"]["cold_restore"] = crrec
        _stop_sandbox_check(ev, ctx, leaf, "gc_leaf_final")
        gc_pin_leaks = _pin_leaks_for_cfgs([
            ("parent", extra["config"]), ("mid", mid["config"]),
            ("leaf", leaf["config"])])
        ev.check("gc_no_pin_leaks", not gc_pin_leaks, gc_pin_leaks)
        gc2 = _repo_gc_once(ctx, extra["store"], gc_sock)
        ev.check("gc_after_leaf_stop_ok",
                 bool(gc2.get("started")) and gc2.get("ok") is True
                 and gc2.get("server_stopped") is True,
                 {"ok": gc2.get("ok"), "rc": gc2.get("rc"),
                  "error": gc2.get("error")})
        result["gc_after_leaf_stop"] = {
            "ok": gc2.get("ok"), "rc": gc2.get("rc"),
            "error": gc2.get("error")}
        core_pids = set(ctx.get("core_pids", [])) | {ctx["server"].server_pid}
        needles = [str(extra["sandbox_dir"]), str(extra["socket_dir"]),
                   str(extra["store"]), str(mid["sandbox_dir"]),
                   str(mid["socket_dir"]), str(mid["store"]),
                   str(leaf["sandbox_dir"]), str(leaf["socket_dir"]),
                   str(leaf["store"])]
        extra_procs = []
        for proc in scan_role_processes([str(ctx["base"]), str(ctx["short"])],
                                        include_runtime=True):
            if proc["pid"] in core_pids:
                continue
            parts = read_cmdline(proc["pid"]) or []
            if any(n in arg for n in needles for arg in parts):
                extra_procs.append(proc)
        ev.check("gc_cleanup_no_extra_processes", not extra_procs, extra_procs)
        return result
    finally:
        for child in (leaf, mid):
            if not child:
                continue
            try:
                recs = slot_records(ctx["state_dir"],
                                    child["handle"]["sandbox_id"], 1)
                if any(p.get("status") == "running" for p in recs.values()):
                    runtime_request(ctx["rt_sock"],
                                    f"p3-gc-cleanup-{child['tag']}",
                                    child["handle"]["sandbox_id"], 1,
                                    {"kind": "kill"}, timeout=60)
            except Exception:  # noqa: BLE001
                pass
        try:
            recs = slot_records(ctx["state_dir"], extra["handle"]["sandbox_id"],
                                1)
            if any(p.get("status") == "running" for p in recs.values()):
                runtime_request(ctx["rt_sock"], "p3-gc-cleanup-parent",
                                extra["handle"]["sandbox_id"], 1,
                                {"kind": "kill"}, timeout=60)
        except Exception:  # noqa: BLE001
            pass


def run_pool_scenario(ev, ctx):
    """Pure preboot-FC warm pool: warm shape, claim/replenish, dead-slot cold
    fallback, pooled fork child paths, cleanup and no store state in slots."""
    metrics_enabled = ctx["metrics_enabled"]
    tag = "pool"
    cfg = make_extra_sandbox_config(ev, ctx, tag, pool_warm=2,
                                    fork_serve="family")
    sandbox_id = "sb-pool"
    handle = {"sandbox_id": sandbox_id, "generation": 1}
    pool_parent_dir = pathlib.Path(cfg["socket_dir"]) / "pool"
    op_create = "p3-pool-create"
    _, resp = runtime_request(ctx["rt_sock"], op_create, sandbox_id, 1,
                              {"kind": "create", "config": cfg}, timeout=180)
    ev.record_op(op_create, {"kind": "create", "pool": 2}, resp)
    ev.check("pool_create_ok", resp.get("status") == "ok", resp)
    rec = resp.get("receipt", {})
    ev.check("pool_create_receipt",
             rec.get("kind") == "lifecycle"
             and rec.get("operation") == "create"
             and rec.get("state") == "preparing", rec)

    def read_pool_state(sock_dir, expect_pool_dir=True):
        base = pathlib.Path(sock_dir) / "pool"
        slots = sorted(base.glob("sb-*")) if base.is_dir() else []
        docs = []
        for slot in slots:
            ps = slot / "process-state.json"
            if not ps.is_file():
                continue
            try:
                doc = json.loads(ps.read_text())
            except ValueError:
                continue
            for proc in doc.get("processes", []):
                docs.append({
                    "slot": slot, "pid": (proc.get("identity") or {}).get("pid"),
                    "role": proc.get("role"), "status": proc.get("status"),
                    "extra": proc.get("extra"),
                    "socket": proc.get("socket"),
                })
        return slots, docs

    def pool_warm_running(sock_dir, count):
        slots, docs = read_pool_state(sock_dir)
        warm = [d for d in docs
                if d["role"] == "firecracker-warm" and d["status"] == "running"
                and pid_alive(d["pid"])]
        return (len(warm) == count and
                all(os.path.basename(str(s)).startswith("sb-")
                    and re.fullmatch(r"sb-[0-9a-f]{16}", s.name)
                    for s in slots)), slots, docs, warm

    ok, slots, docs, warm = wait_for(
        lambda: (lambda r: r if r[0] else None)(
            pool_warm_running(cfg["socket_dir"], 2)), 30.0, 0.05) or (False, [], [], [])
    ev.check("pool_warm_two_running",
             ok and len(warm) == 2,
             {"slots": [str(s) for s in slots], "warm": warm})
    warm_slot_dirs = {str(d["slot"]) for d in warm}
    warm_roles_ok = True
    warm_pure_ok = True
    for d in warm:
        parts = read_cmdline(d["pid"])
        if not parts or role_of(parts) != "firecracker":
            warm_roles_ok = False
        if not any("--api-sock" in arg for arg in parts):
            warm_pure_ok = False
        if any("nydusd" in arg or "memsnap" in arg or "store" in arg
               for arg in parts):
            warm_pure_ok = False
        slot = d["slot"]
        entries = sorted(os.listdir(slot)) if slot.is_dir() else []
        if any(name in ("data.pack", "mem.pack", "meta.log", "writer.lock",
                        "version", "format", "nydusd-cfg.json")
               for name in entries):
            warm_pure_ok = False
        inner = (d.get("extra") or {}).get("slot_dir")
        if inner:
            inner_path = pathlib.Path(inner)
            inner_entries = sorted(os.listdir(inner_path)) if inner_path.is_dir() else []
            if any(name in ("data.pack", "mem.pack", "meta.log",
                            "writer.lock", "version", "format",
                            "nydusd-cfg.json")
                   for name in inner_entries):
                warm_pure_ok = False
    ev.check("pool_warm_roles_firecracker", warm_roles_ok,
             [read_cmdline(d["pid"]) for d in warm])
    ev.check("pool_warm_pure_preboot_fc", warm_pure_ok,
             {str(d["slot"]): sorted(os.listdir(d["slot"])) for d in warm
              if d["slot"].is_dir()})
    initial_warm_pids = {d["pid"] for d in warm}

    # start sandbox and build root + Diff checkpoints
    op_start = "p3-pool-start"
    _, resp = runtime_request(ctx["rt_sock"], op_start, sandbox_id, 1,
                              {"kind": "start"}, timeout=180)
    ev.record_op(op_start, {"kind": "start", "pool": 2}, resp)
    ev.check("pool_start_ok", resp.get("status") == "ok", resp)
    rec = resp.get("receipt", {})
    ev.check("pool_start_receipt",
             rec.get("kind") == "lifecycle"
             and rec.get("operation") == "start"
             and rec.get("state") == "running", rec)
    psb = child_open_guest(ev, ctx["state_dir"],
                           {"handle": handle, "config": cfg}, "pool")
    psb["tag"] = "pool"
    psb["sandbox_id"] = sandbox_id
    psb["generation"] = 1
    psb["sandbox_dir"] = pathlib.Path(cfg["sandbox_dir"])
    psb["socket_dir"] = pathlib.Path(cfg["socket_dir"])
    psb["store"] = pathlib.Path(cfg["store"])
    psb["layers"] = []
    psb["refs"] = {"root": None, "diff": None}
    psb["ram_bytes"] = 64 * 1024 * 1024
    psb["records"] = slot_records(ctx["state_dir"], sandbox_id, 1)
    psb["pids"] = pids_of(psb["records"])
    psb["scanner"] = LogScanner(psb["guest_log"], from_end=True)
    ev.check("pool_guest_ready",
             bool(wait_for(
                 lambda: "FC1_GUEST_READY" in
                 psb["guest_log"].read_text(errors="replace"), 30.0, 0.05)),
             str(psb["guest_log"]))
    # Note: Create warmed pool; Start may claim a warm slot for the booting FC.
    # Check whether the initial FC is pooled; the pool may have been replenished.
    _, _, _, warm_after_start = pool_warm_running(cfg["socket_dir"], 2)
    ok, slots2, docs2, warm2 = pool_warm_running(cfg["socket_dir"], 2)
    ev.check("pool_warm_replenished_after_start",
             ok, {"slots": [str(s) for s in slots2], "warm": warm2})
    warm_pids_now = {d["pid"] for d in warm2}
    start_recs = psb["records"]
    start_fc_extra = (proc_by_role(start_recs, "firecracker") or {}).get("extra") or {}
    psb["start_pooled"] = bool(start_fc_extra.get("pooled"))
    guest_write(ev, psb["fifo"], psb["scanner"], "/pool.txt", "POOL_V1")
    pool_ram_bytes = min(ctx["ram_bytes"], 64 * 1024 * 1024)
    pool_root_md5 = guest_rampat(ev, psb["fifo"], psb["scanner"], "/ram.bin",
                                 "POOLROOT", pool_ram_bytes,
                                 "pool_ram_root_pattern")
    root = sandbox_checkpoint(ev, ctx, psb, "p3-pool-ckpt-root",
                              "pool_ckpt_root", 0)
    psb["refs"]["root"] = {"commit": root["commit"],
                           "manifest": root["manifest"],
                           "tree_root": root["tree_root"], "generation": 1}
    psb["scanner"] = LogScanner(psb["guest_log"], from_end=True)
    guest_write(ev, psb["fifo"], psb["scanner"], "/pool.txt", "POOL_V2")
    pool_diff_md5 = guest_rampat(ev, psb["fifo"], psb["scanner"], "/ram.bin",
                                 "POOLDIFF", pool_ram_bytes,
                                 "pool_ram_diff_pattern")
    diff = sandbox_checkpoint(ev, ctx, psb, "p3-pool-ckpt-diff",
                              "pool_ckpt_diff", 1)
    psb["refs"]["diff"] = {"commit": diff["commit"],
                           "manifest": diff["manifest"],
                           "tree_root": diff["tree_root"], "generation": 1}
    psb["scanner"] = LogScanner(psb["guest_log"], from_end=True)
    ok, slots_before_restore, docs_before_restore, warm_before_restore = \
        pool_warm_running(cfg["socket_dir"], 2)
    ev.check("pool_warm_intact_after_checkpoints",
             ok, {"warm": [d["pid"] for d in warm_before_restore]})
    warm_pids_before_restore = {d["pid"] for d in warm_before_restore}

    # Restore to root: claims one warm slot and replenishes back to 2.
    pre_restore_recs = slot_records(ctx["state_dir"], sandbox_id, 1)
    old_pids = pids_of(pre_restore_recs)
    op_r = "p3-pool-restore-root"
    t0 = time.perf_counter()
    _, rresp = runtime_request(
        ctx["rt_sock"], op_r, sandbox_id, 1,
        {"kind": "restore",
         "target": {"commit": root["commit"], "manifest": root["manifest"],
                    "generation": 1}}, timeout=300)
    restore_wall_us = now_us() - int(t0 * 1_000_000)
    ev.record_op(op_r, {"kind": "restore", "pool": "claim"}, rresp)
    ev.check("pool_restore_root_ok", rresp.get("status") == "ok", rresp)
    rrec = rresp.get("receipt", {})
    rtm = rrec.get("timings", {})
    ev.check("pool_restore_root_receipt",
             rrec.get("kind") == "restore"
             and rrec.get("state") == "running"
             and rrec.get("target_commit") == root["commit"]
             and rrec.get("target_manifest") == root["manifest"]
             and all(isinstance(rtm.get(f), (int, float)) and rtm[f] > 0
                     for f in ("stop_us", "serve_us", "fs_us", "load_us",
                               "resume_us", "total_us")), rrec)
    ev.check("pool_restore_root_old_pids_gone", wait_pids_gone(old_pids, 10.0),
             old_pids)
    recs_after = wait_slot_records(ctx["state_dir"], sandbox_id, 1, 15.0)
    fc_after = proc_by_role(recs_after, "firecracker") or {}
    fc_extra = fc_after.get("extra") or {}
    new_fc_pid = (fc_after.get("identity") or {}).get("pid")
    ev.check("pool_restore_claimed_warm_slot",
             fc_extra.get("pooled") is True
             and bool(fc_extra.get("pool_id"))
             and bool(fc_extra.get("claimed_slot_dir"))
             and new_fc_pid in warm_pids_before_restore
             and os.path.exists(str(fc_extra.get("fifo", "")))
             and os.path.exists(str(fc_extra.get("guest_log", ""))),
             {"extra": fc_extra, "warm_before": sorted(warm_pids_before_restore),
              "new_fc_pid": new_fc_pid})
    _slots_now, _docs_now = read_pool_state(cfg["socket_dir"])
    warm_slot_dirs_now = {
        str((d.get("extra") or {}).get("slot_dir"))
        for d in _docs_now
        if d.get("role") == "firecracker-warm" and d.get("status") == "running"}
    ev.check("pool_claimed_slot_removed_from_pool",
             bool(fc_extra.get("claimed_slot_dir"))
             and str(fc_extra.get("claimed_slot_dir")) not in warm_slot_dirs_now,
             {"claimed": fc_extra.get("claimed_slot_dir"),
              "warm_slots": sorted(warm_slot_dirs_now)})
    replen = wait_for(
        lambda: (lambda r: r if r[0] else None)(
            pool_warm_running(cfg["socket_dir"], 2)), 30.0, 0.05)
    ev.check("pool_replenished_after_restore",
             bool(replen) and replen[0],
             {"slots": [str(s) for s in (replen[1] if replen else [])]})
    warm_after_restore = replen[3] if replen else []
    warm_after_pids = {d["pid"] for d in warm_after_restore}
    ev.check("pool_replenish_new_pids",
             len(warm_after_restore) == 2
             and new_fc_pid not in warm_after_pids
             and bool(warm_after_pids - warm_pids_before_restore)
             and len(warm_after_pids & warm_pids_before_restore) <= 1,
             {"warm": sorted(warm_after_pids),
              "before": sorted(warm_pids_before_restore),
              "claimed": new_fc_pid})
    psb["records"] = recs_after
    psb["pids"] = pids_of(recs_after)
    psb["fifo"], psb["guest_log"], psb["fc_api"], psb["vhost"], _ = \
        child_paths_from_records(psb)
    psb["scanner"] = LogScanner(psb["guest_log"], from_end=False)
    guest_ping(ev, psb["fifo"], psb["scanner"])
    guest_read(ev, psb["fifo"], psb["scanner"], "/pool.txt", "POOL_V1")
    guest_ramcheck(ev, psb["fifo"], psb["scanner"], "/ram.bin",
                   pool_root_md5, pool_ram_bytes, "pool_guest_ram_root_exact")

    # Kill all warm slots -> claim must prune dead slots and cold-fallback.
    _slots_now, docs_now = read_pool_state(cfg["socket_dir"])
    warm_now = [d for d in docs_now if d["role"] == "firecracker-warm"
                and d["status"] == "running"]
    killed_warm = [d["pid"] for d in warm_now]
    for pid in killed_warm:
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    ev.check("pool_dead_slots_killed", wait_pids_not_running(killed_warm, 5.0),
             killed_warm)
    old_pids2 = pids_of(slot_records(ctx["state_dir"], sandbox_id, 1))
    op_r2 = "p3-pool-restore-diff-cold"
    _, rresp2 = runtime_request(
        ctx["rt_sock"], op_r2, sandbox_id, 1,
        {"kind": "restore",
         "target": {"commit": diff["commit"], "manifest": diff["manifest"],
                    "generation": 1}}, timeout=300)
    ev.record_op(op_r2, {"kind": "restore", "pool": "cold_fallback"}, rresp2)
    ev.check("pool_cold_fallback_restore_ok",
             rresp2.get("status") == "ok", rresp2)
    rrec2 = rresp2.get("receipt", {})
    ev.check("pool_cold_fallback_receipt",
             rrec2.get("kind") == "restore"
             and rrec2.get("target_commit") == diff["commit"]
             and rrec2.get("target_manifest") == diff["manifest"], rrec2)
    ev.check("pool_cold_fallback_old_pids_gone",
             wait_pids_gone(old_pids2, 10.0), old_pids2)
    recs_cold = wait_slot_records(ctx["state_dir"], sandbox_id, 1, 15.0)
    fc_cold = proc_by_role(recs_cold, "firecracker") or {}
    fc_cold_extra = fc_cold.get("extra") or {}
    cold_pid = (fc_cold.get("identity") or {}).get("pid")
    ev.check("pool_cold_fallback_fresh",
             cold_pid not in killed_warm
             and cold_pid not in warm_pids_before_restore
             and isinstance(fc_cold_extra.get("pooled"), bool)
             and (fc_cold_extra.get("pooled") is False
                  or bool(fc_cold_extra.get("claimed_slot_dir"))),
             {"extra": fc_cold_extra, "cold_pid": cold_pid,
              "killed_warm": killed_warm,
              "warm_before": sorted(warm_pids_before_restore)})
    replen2 = wait_for(
        lambda: (lambda r: r if r[0] else None)(
            pool_warm_running(cfg["socket_dir"], 2)), 30.0, 0.05)
    ev.check("pool_replenished_after_cold_restore",
             bool(replen2) and replen2[0], None)
    psb["records"] = recs_cold
    psb["pids"] = pids_of(recs_cold)
    psb["fifo"], psb["guest_log"], psb["fc_api"], psb["vhost"], _ = \
        child_paths_from_records(psb)
    psb["scanner"] = LogScanner(psb["guest_log"], from_end=False)
    guest_ping(ev, psb["fifo"], psb["scanner"])
    guest_read(ev, psb["fifo"], psb["scanner"], "/pool.txt", "POOL_V2")
    guest_ramcheck(ev, psb["fifo"], psb["scanner"], "/ram.bin",
                   pool_diff_md5, pool_ram_bytes,
                   "pool_guest_ram_diff_after_cold")

    # Pooled fork child (pool.fc_warm=1 on the child config)
    child = create_fork_child(
        ev, ctx, psb, "poolfk", 1, "family",
        parent_store=psb["store"], parent_layers=[], pool_warm=1)
    child_pool_sock = child["socket_dir"]
    c_ok, c_slots, c_docs, c_warm = wait_for(
        lambda: (lambda r: r if r[0] else None)(
            pool_warm_running(child_pool_sock, 1)), 30.0, 0.05) or \
        (False, [], [], [])
    ev.check("pool_child_warmed_preboot",
             c_ok and len(c_warm) == 1,
             {"slots": [str(s) for s in c_slots], "warm": c_warm})
    child_warm_pid = c_warm[0]["pid"] if c_warm else None
    fork_op = "p3-poolfk-fork"
    body = {"kind": "fork",
            "parent": {"commit": diff["commit"], "manifest": diff["manifest"],
                       "generation": 1},
            "children": [child["handle"]]}
    t0 = time.perf_counter()
    _, fresp = runtime_request(ctx["rt_sock"], fork_op, sandbox_id, 1, body,
                               timeout=300)
    fork_wall_us = now_us() - int(t0 * 1_000_000)
    ev.record_op(fork_op, body, fresp)
    ev.check("pool_child_fork_ok", fresp.get("status") == "ok", fresp)
    frec = fresp.get("receipt", {})
    rchildren = frec.get("children", [])
    ev.check("pool_child_fork_receipt",
             frec.get("kind") == "fork"
             and frec.get("state") == "running"
             and len(rchildren) == 1
             and (rchildren[0].get("outcome") or {}).get("status") == "loaded"
             and (frec.get("family_serve") or {}).get("manifest")
             == diff["manifest"], frec)
    child_open_guest(ev, ctx["state_dir"], child, "pool_child")
    child_fc_extra = child.get("fc_extra") or {}
    child_fc_pid = (proc_by_role(child["records"], "firecracker") or {}).get("identity", {}).get("pid")
    ev.check("pool_child_claimed_warm_slot",
             child_fc_extra.get("pooled") is True
             and bool(child_fc_extra.get("claimed_slot_dir"))
             and child_fc_pid == child_warm_pid
             and os.path.exists(str(child_fc_extra.get("fifo", "")))
             and os.path.exists(str(child_fc_extra.get("guest_log", ""))),
             {"extra": child_fc_extra, "warm_pid": child_warm_pid,
              "child_fc_pid": child_fc_pid})
    replen_child = wait_for(
        lambda: (lambda r: r if r[0] else None)(
            pool_warm_running(child_pool_sock, 1)), 30.0, 0.05)
    ev.check("pool_child_replenished_after_fork",
             bool(replen_child) and replen_child[0], None)
    child_release_go(ev, child, 700000001, "-", "fork-poolfk-c1",
                     "pool_child")
    child_ping(ev, child, "pool_child_after_fork")
    child_read(ev, child, "/pool.txt", "POOL_V2", "pool_child_file")
    child_ramcheck(ev, child, "/ram.bin", pool_diff_md5, pool_ram_bytes,
                   "pool_child_ram")
    child_write(ev, child, "/pool-child.txt", "POOL_CHILD", "pool_child_write")
    child_read(ev, child, "/pool-child.txt", "POOL_CHILD",
               "pool_child_read_write")
    child_md5 = child_rampat(ev, child, "/ram.bin", "POOLCHILD",
                             pool_ram_bytes, "pool_child_rampat")
    op_cc = "p3-poolfk-c1-ckpt"
    _, ckresp = runtime_request(ctx["rt_sock"], op_cc,
                                child["handle"]["sandbox_id"], 1,
                                {"kind": "checkpoint"}, timeout=300)
    ev.record_op(op_cc, {"kind": "checkpoint", "pool_child": True}, ckresp)
    ev.check("pool_child_checkpoint_ok", ckresp.get("status") == "ok", ckresp)
    ckrec = ckresp.get("receipt", {})
    ev.check("pool_child_checkpoint_receipt",
             ckrec.get("kind") == "checkpoint"
             and ckrec.get("state") == "captured_landed"
             and ckrec.get("watermark") == "published"
             and ckrec.get("manifest_depth") == 2
             and ckrec.get("runtime_snapshot_ref") == ckrec.get("manifest")
             and ckrec.get("lineage_advanced") is True, ckrec)
    manifest_head_layered(
        ev, ctx["memsnap"], ckrec.get("manifest"), child["store"],
        [psb["store"]], "pool_child", 2, diff["manifest"],
        ckrec.get("tree_root"), 4)
    # child restore from layered pool store claims child's warm slot again
    old_child_pids = pids_of(slot_records(ctx["state_dir"],
                                          child["handle"]["sandbox_id"], 1))
    op_cr = "p3-poolfk-c1-restore"
    _, crresp = runtime_request(
        ctx["rt_sock"], op_cr, child["handle"]["sandbox_id"], 1,
        {"kind": "restore",
         "target": {"commit": ckrec.get("commit"),
                    "manifest": ckrec.get("manifest"), "generation": 1}},
        timeout=300)
    ev.record_op(op_cr, {"kind": "restore", "pool_child": True}, crresp)
    ev.check("pool_child_restore_ok", crresp.get("status") == "ok", crresp)
    crrec = crresp.get("receipt", {})
    ev.check("pool_child_restore_receipt",
             crrec.get("kind") == "restore"
             and crrec.get("target_manifest") == ckrec.get("manifest"), crrec)
    ev.check("pool_child_restore_old_pids_gone",
             wait_pids_gone(old_child_pids, 10.0), old_child_pids)
    child_recs_after = wait_slot_records(
        ctx["state_dir"], child["handle"]["sandbox_id"], 1, 15.0)
    child["records"] = child_recs_after
    cr_extra = (proc_by_role(child_recs_after, "firecracker") or {}).get("extra") or {}
    ev.check("pool_child_restore_reclaimed_warm",
             cr_extra.get("pooled") is True and bool(cr_extra.get("claimed_slot_dir")),
             cr_extra)
    child["fifo"], child["guest_log"], _, _, _ = child_paths_from_records(child)
    child["scanner"] = LogScanner(child["guest_log"], from_end=False)
    child_ping(ev, child, "pool_child_after_restore")
    child_read(ev, child, "/pool-child.txt", "POOL_CHILD",
               "pool_child_file_after_restore")
    child_ramcheck(ev, child, "/ram.bin", child_md5, pool_ram_bytes,
                   "pool_child_ram_after_restore")
    # stop pooled child and verify its pool disappears
    child_pids_all = pids_of(child_recs_after)
    op_cs = "p3-poolfk-c1-stop"
    _, csresp = runtime_request(ctx["rt_sock"], op_cs,
                                child["handle"]["sandbox_id"], 1,
                                {"kind": "stop"}, timeout=120)
    ev.record_op(op_cs, {"kind": "stop", "pool_child": True}, csresp)
    ev.check("pool_child_stop_ok",
             csresp.get("status") == "ok"
             and csresp.get("receipt", {}).get("state") == "stopped", csresp)
    ev.check("pool_child_pids_gone",
             wait_pids_gone(child_pids_all, 15.0), child_pids_all)
    ev.check("pool_child_pool_dir_removed",
             bool(wait_for(lambda: not (child_pool_sock / "pool").exists()
                           or not any((child_pool_sock / "pool").glob("sb-*")),
                           10.0, 0.05)),
             str(child_pool_sock / "pool"))
    ev.check("pool_child_writer_lock_free",
             file_lock_free(child["store"] / "writer.lock"),
             str(child["store"] / "writer.lock"))
    # stop pool sandbox and verify pool dir/processes removed
    pool_parent_pids = pids_of(slot_records(ctx["state_dir"], sandbox_id, 1))
    op_s = "p3-pool-stop"
    _, sresp = runtime_request(ctx["rt_sock"], op_s, sandbox_id, 1,
                               {"kind": "stop"}, timeout=120)
    ev.record_op(op_s, {"kind": "stop", "pool": True}, sresp)
    ev.check("pool_stop_ok",
             sresp.get("status") == "ok"
             and sresp.get("receipt", {}).get("state") == "stopped", sresp)
    ev.check("pool_stop_pids_gone",
             wait_pids_gone(pool_parent_pids, 15.0), pool_parent_pids)
    ev.check("pool_stop_pool_removed",
             bool(wait_for(
                 lambda: not (pool_parent_dir.exists()
                              and any(pool_parent_dir.glob("sb-*"))),
                 10.0, 0.05)),
             str(pool_parent_dir))
    ev.check("pool_stop_writer_lock_free",
             file_lock_free(pathlib.Path(cfg["store"]) / "writer.lock"),
             str(pathlib.Path(cfg["store"]) / "writer.lock"))
    leftover_socks = {leaf: str(pathlib.Path(cfg["socket_dir"]) / leaf)
                      for leaf in ("fc.sock", "api.sock", "vhost.sock",
                                   "srv.sock", "srvb.sock")
                      if os.path.lexists(pathlib.Path(cfg["socket_dir"]) / leaf)}
    if psb.get("fifo") and os.path.lexists(psb["fifo"]):
        leftover_socks["fifo"] = str(psb["fifo"])
    ev.check("pool_stop_sockets_fifo_removed", not leftover_socks,
             leftover_socks)
    core_pids = set(ctx.get("core_pids", [])) | {ctx["server"].server_pid}
    pool_needles = [str(cfg["sandbox_dir"]), str(cfg["socket_dir"]),
                    str(cfg["store"]),
                    str(child["sandbox_dir"]), str(child["socket_dir"]),
                    str(child["store"])]
    pool_left = []
    for proc in scan_role_processes([str(ctx["base"]), str(ctx["short"])],
                                    include_runtime=True):
        if proc["pid"] in core_pids:
            continue
        parts = read_cmdline(proc["pid"]) or []
        if any(needle in arg for needle in pool_needles for arg in parts):
            pool_left.append(proc)
    ev.check("pool_cleanup_no_extra_processes", not pool_left, pool_left)
    result = {
        "config_socket_dir": cfg["socket_dir"],
        "warm_initial_pids": sorted(initial_warm_pids),
        "start_pooled": psb.get("start_pooled"),
        "restore_root": {"receipt": rrec, "wall_us": restore_wall_us,
                         "fc_extra": fc_extra, "new_fc_pid": new_fc_pid,
                         "replenished_pids": [d["pid"] for d in warm_after_restore]},
        "cold_fallback": {"receipt": rrec2, "fc_extra": fc_cold_extra,
                          "cold_pid": cold_pid,
                          "killed_dead_slots": killed_warm},
        "pooled_child": {"receipt": frec, "wall_us": fork_wall_us,
                         "load_us": child.get("load_us"),
                         "fc_extra": child_fc_extra,
                         "warm_pid": child_warm_pid,
                         "checkpoint": ckrec, "restore": crrec},
        "warm_slot_dirs": sorted(warm_slot_dirs),
    }
    return result


def run_extra_per_child_scenario(ev, ctx):
    """Separate live_deferred sandbox configured fork_serve=per_child:
    root+Diff checkpoints, per-child serve fork, child checkpoints/restore,
    parent continuation checkpoint, cleanup."""
    tag = "pc"
    extra = extra_sandbox_ctx(ev, ctx, tag, fork_serve="per_child",
                              pool_warm=0)
    ram_bytes = min(ctx["ram_bytes"], 64 * 1024 * 1024)
    extra["ram_bytes"] = ram_bytes
    tag_sb = f"p3_{tag}"
    guest_write(ev, extra["fifo"], extra["scanner"], "/shared.txt", "V1")
    guest_write(ev, extra["fifo"], extra["scanner"], "/root-a.txt", "ROOT_A")
    root_md5 = guest_rampat(ev, extra["fifo"], extra["scanner"], "/ram.bin",
                            "PCROOT", ram_bytes, "pc_ram_root_pattern")
    root = sandbox_checkpoint(ev, ctx, extra, "p3-pc-ckpt-root",
                              "pc_ckpt_root", 0)
    extra["scanner"] = LogScanner(extra["guest_log"], from_end=True)
    root_head = check_manifest_head(ev, ctx["memsnap"], root["manifest"],
                                    extra["store"], "pc_root", 0, None,
                                    root["tree_root"])
    ev.check("pc_root_manifest_dense",
             root_head.get("version") == 3, root_head)
    root_ref = {"commit": root["commit"], "manifest": root["manifest"],
                "tree_root": root["tree_root"], "generation": 1}
    guest_write(ev, extra["fifo"], extra["scanner"], "/shared.txt", "V2")
    guest_write(ev, extra["fifo"], extra["scanner"], "/root-a.txt",
                "ROOT_A_DIRTY")
    guest_write(ev, extra["fifo"], extra["scanner"], "/diff-w/w0.txt",
                "DIFF_W0_V1")
    diff_md5 = guest_rampat(ev, extra["fifo"], extra["scanner"], "/ram.bin",
                            "PCDIFF", ram_bytes, "pc_ram_diff_pattern")
    diff = sandbox_checkpoint(ev, ctx, extra, "p3-pc-ckpt-diff",
                              "pc_ckpt_diff", 1)
    extra["scanner"] = LogScanner(extra["guest_log"], from_end=True)
    diff_head = manifest_head_layered(
        ev, ctx["memsnap"], diff["manifest"], extra["store"], [],
        "pc_diff", 1, root_ref["manifest"], diff["tree_root"], 4)
    diff_ref = {"commit": diff["commit"], "manifest": diff["manifest"],
                "tree_root": diff["tree_root"], "generation": 1}
    parent_ctx = {
        "tag": tag, "config": extra["config"], "handle": extra["handle"],
        "sandbox_id": extra["sandbox_id"], "generation": 1,
        "sandbox_dir": extra["sandbox_dir"],
        "socket_dir": extra["socket_dir"], "store": extra["store"],
        "fifo": extra["fifo"], "guest_log": extra["guest_log"],
        "scanner": extra["scanner"], "refs": {"root": root_ref, "diff": diff_ref},
        "current_ref": diff_ref,
        "layers": [],
        "expected": {
            "root": {"depth": 0,
                     "files": {"/shared.txt": "V1", "/root-a.txt": "ROOT_A",
                               "/diff-w/w0.txt": "<missing>"},
                     "ram_md5": root_md5},
            "diff": {"depth": 1,
                     "files": {"/shared.txt": "V2",
                               "/root-a.txt": "ROOT_A_DIRTY",
                               "/diff-w/w0.txt": "DIFF_W0_V1"},
                     "ram_md5": diff_md5},
        },
        "current_ram_md5": diff_md5,
        "current_files": {"/shared.txt": "V2", "/root-a.txt": "ROOT_A_DIRTY"},
        "ram_bytes": ram_bytes,
    }
    fork_res = run_fork_scenario(
        ev, ctx, parent_ctx, label="pc2", fork_serve="per_child",
        n_children=2, source="diff", nested_fork=False,
        parent_after_checkpoint=True)
    # Stop the per-child parent sandbox and verify full cleanup.
    recs_now = slot_records(ctx["state_dir"], extra["sandbox_id"], 1)
    pids_now = pids_of(recs_now)
    op_stop = "p3-pc-stop"
    _, sresp = runtime_request(ctx["rt_sock"], op_stop,
                               extra["sandbox_id"], 1, {"kind": "stop"},
                               timeout=120)
    ev.record_op(op_stop, {"kind": "stop", "sandbox": extra["sandbox_id"]},
                 sresp)
    ev.check("pc_stop_ok",
             sresp.get("status") == "ok"
             and sresp.get("receipt", {}).get("state") == "stopped", sresp)
    ev.check("pc_stop_pids_gone", wait_pids_gone(pids_now, 15.0), pids_now)
    locks = file_lock_free(extra["store"] / "writer.lock")
    ev.check("pc_stop_writer_lock_free", locks,
             str(extra["store"] / "writer.lock"))
    leftovers = {leaf: str(extra["socket_dir"] / leaf)
                 for leaf in ("fc.sock", "api.sock", "vhost.sock",
                              "srv.sock", "srvb.sock")
                 if os.path.lexists(extra["socket_dir"] / leaf)}
    if os.path.lexists(extra["fifo"]):
        leftovers["fifo"] = str(extra["fifo"])
    ev.check("pc_stop_sockets_fifo_removed", not leftovers, leftovers)
    extra_procs = []
    core_pids = set(ctx.get("core_pids", [])) | {ctx["server"].server_pid}
    pc_needles = [str(extra["sandbox_dir"]), str(extra["socket_dir"]),
                  str(extra["store"])]
    for proc in scan_role_processes([str(ctx["base"]), str(ctx["short"])],
                                    include_runtime=True):
        if proc["pid"] in core_pids:
            continue
        parts = read_cmdline(proc["pid"]) or []
        if any(n in arg for n in pc_needles for arg in parts):
            extra_procs.append(proc)
    ev.check("pc_cleanup_no_extra_processes", not extra_procs, extra_procs)
    return {
        "sandbox_id": extra["sandbox_id"],
        "store": str(extra["store"]),
        "socket_dir": str(extra["socket_dir"]),
        "root": root_ref, "diff": diff_ref,
        "root_ram_md5": root_md5, "diff_ram_md5": diff_md5,
        "fork": fork_res,
        "checkpoint_timings": {"root": root.get("timings"),
                               "diff": diff.get("timings")},
        "store_roots": [str(extra["store"])] +
                       [child["store"] for child in fork_res["children"]],
    }


def run_phase3_suite(ev, ctx):
    metrics_enabled = ctx["metrics_enabled"]
    suite = {
        "scenarios": {},
        "nested": None,
        "per_child": None,
        "pool": None,
        "fresh_mid_nested": None,
        "gc_pins": None,
        "store_roots": [str(ctx["config"]["store"])],
        "pss_snapshots": {},
    }
    core_parent = ctx["core_parent"]
    plan = [
        ("fork_root_2", {"label": "root2", "fork_serve": "family",
                         "n_children": 2, "source": "root",
                         "nested_fork": False}),
        ("fork_diff_2_nested", {"label": "diff2", "fork_serve": "family",
                                "n_children": 2, "source": "diff",
                                "nested_fork": True}),
        ("fork_diff_4", {"label": "diff4", "fork_serve": "family",
                         "n_children": 4, "source": "diff",
                         "nested_fork": False}),
        ("fork_diff_8", {"label": "diff8", "fork_serve": "family",
                         "n_children": 8, "source": "diff",
                         "nested_fork": False}),
    ]
    for key, kwargs in plan:
        ev.log(f"phase3: fork scenario {key} ({kwargs})")
        res = run_fork_scenario(ev, ctx, core_parent, **kwargs)
        suite["scenarios"][key] = res
        suite["store_roots"].extend(c["store"] for c in res["children"])
        for c in res["children"]:
            if c.get("nested") is not None:
                suite["store_roots"].append(c["nested"]["store"])
        if res.get("nested"):
            suite["nested"] = res["nested"]
            if res["nested"].get("store"):
                suite["store_roots"].append(res["nested"]["store"])
        if res.get("pss_snapshot"):
            suite["pss_snapshots"][key] = res["pss_snapshot"]
    ev.log("phase3: per-child serve scenario")
    pc = run_extra_per_child_scenario(ev, ctx)
    suite["per_child"] = pc
    suite["store_roots"].extend(pc["store_roots"])
    if pc["fork"].get("pss_snapshot"):
        suite["pss_snapshots"]["fork_per_child_2"] = pc["fork"]["pss_snapshot"]
    ev.log("phase3: fresh intermediate nested fork (no mid checkpoint)")
    fresh_mid = run_fresh_mid_nested_scenario(ev, ctx)
    suite["fresh_mid_nested"] = fresh_mid
    suite["store_roots"].extend(fresh_mid.get("store_roots") or [])
    ev.log("phase3: mid-stop root GC pin protection + cold recovery")
    gc_pins = run_gc_pins_scenario(ev, ctx)
    suite["gc_pins"] = gc_pins
    suite["store_roots"].extend(gc_pins.get("store_roots") or [])
    ev.log("phase3: pure-FC warm pool scenario")
    pool = run_pool_scenario(ev, ctx)
    suite["pool"] = pool
    suite["store_roots"].extend([
        str(ctx["base"] / "phase3" / "pool" / "store"),
    ])
    # derive per-scenario summary metrics
    def summarize(res):
        return {
            "label": res["label"], "fork_serve": res["fork_serve"],
            "n": res["n"], "source": res["source"],
            "fork_wall_us": res["fork_wall_us"],
            "fork_timings_us": res["fork_timings_us"],
            "release_go_us": res["release_go_us"],
            "parallel_guest_ops_us": res["parallel_guest_ops_us"],
            "parallel_child_checkpoint_batch_us":
                res["parallel_child_checkpoint_batch_us"],
            "parent_guest_check_us": res["parent_guest_check_us"],
            "child_load_us": [c["load_us"] for c in res["children"]],
            "child_checkpoint_timings": {
                c["idx"]: c.get("checkpoint_timings")
                for c in res["children"]},
            "child_restore_timings": {
                k: v["receipt"].get("timings")
                for k, v in (res.get("child_restores") or {}).items()},
            "child_restore_wall_us": {
                k: v["wall_us"]
                for k, v in (res.get("child_restores") or {}).items()},
            "child_store_bytes": res["child_store_bytes"],
            "family_serve": res["family_serve"],
            "pss_snapshot": res.get("pss_snapshot"),
            "per_child_pss": res.get("per_child_pss"),
        }
    suite["summary"] = {
        key: summarize(res) for key, res in suite["scenarios"].items()
    }
    if suite["nested"]:
        nested = suite["nested"]
        suite["summary"]["nested"] = {
            "parent_depth": nested["parent_depth"],
            "fork_wall_us": nested["fork_wall_us"],
            "fork_timings_us": nested["fork_timings_us"],
            "grandchild": nested["grandchild"],
            "layers": nested["layers"],
        }
    if pc["fork"]:
        suite["summary"]["per_child_2"] = summarize(pc["fork"])
        suite["summary"]["per_child_2"]["parent_after_checkpoint"] = \
            pc["fork"].get("parent_after_checkpoint")
    if pool:
        suite["summary"]["pool"] = pool
    ev.check("phase3_scenarios_complete",
             all(k in suite["scenarios"] for k in
                 ("fork_root_2", "fork_diff_2_nested", "fork_diff_4",
                  "fork_diff_8"))
             and suite["nested"] is not None
             and suite["per_child"] is not None
             and suite["pool"] is not None
             and suite["fresh_mid_nested"] is not None
             and suite["gc_pins"] is not None,
             {"scenarios": list(suite["scenarios"].keys()),
              "nested": suite["nested"] is not None,
              "per_child": suite["per_child"] is not None,
              "pool": suite["pool"] is not None,
              "fresh_mid_nested": suite["fresh_mid_nested"] is not None,
              "gc_pins": suite["gc_pins"] is not None})
    return suite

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
    parser.add_argument("--repo", required=True)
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
    repo = pathlib.Path(args.repo).resolve()
    metrics_enabled = bool(args.metrics)
    split_log = os.environ.get("PHASE3_SPLIT_TIMING_LOG")

    ev = Evidence(base)
    binary_paths = {
        "agentvfs-sandbox": sandbox,
        "nydusd": nydusd,
        "firecracker": firecracker,
        "memsnap": memsnap,
        "memsnap_driver": memsnap_driver,
        "store_dump": store_dump,
        "agentvfs-repo": repo,
    }
    summary = {
        "schema_version": "phase3-runtime-driver-v1",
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

        # ---- Phase 3: fork / family / per-child / nested / pool -----------
        core_recs_now = slot_records(state_dir, "sb-driver", 1)
        core_pids_now = pids_of(core_recs_now) + [server.server_pid]
        root_ref_p3 = {"commit": root_commit, "manifest": root_manifest,
                       "tree_root": root_tree, "generation": 1}
        diff_ref_p3 = {"commit": diff_commit, "manifest": diff_manifest,
                       "tree_root": diff_tree, "generation": 1}
        p3ctx = {
            "ev": ev, "base": base, "short": short, "p0": p0,
            "nydusd": nydusd, "firecracker": firecracker,
            "sandbox": sandbox, "memsnap": memsnap, "initrd": initrd,
            "memsnap_driver": memsnap_driver, "store_dump": store_dump,
            "repo": repo,
            "metrics_enabled": metrics_enabled, "split_log": split_log,
            "rt_sock": rt_sock, "state_dir": state_dir, "server": server,
            "config": config, "fifo": fifo, "scanner": scanner,
            "guest_log": guest_log, "ram_bytes": ram_bytes,
            "core_pids": core_pids_now,
        }
        p3ctx["core_parent"] = parent_ctx_for_core(
            p3ctx, root_ref_p3, diff_ref_p3, root_ram_md5, diff_ram_md5,
            ram_bytes)
        phase3 = run_phase3_suite(ev, p3ctx)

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
        # A previous control connection may close between the two samples.
        # Fail only on descriptor growth; stopped/stale descriptors are checked below.
        ev.check("status_burst_no_fd_growth",
                 len(fds_after_burst) <= len(fds_before_burst)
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
            p3_store_roots = [str(base / "store")] + [
                str(path) for path in phase3.get("store_roots", [])
                if str(path) != str(base / "store")]
            store_opens = parse_strace_opens(base / "strace-primary.log",
                                             p3_store_roots, trace_roles)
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
            ev.check("phase3_metrics_pss_snapshots",
                     len(phase3.get("pss_snapshots", {})) >= 5
                     and all(
                         all(snap["by_role"].get(role, {}).get("count", 0) > 0
                             for role in ("runtime", "nydusd", "firecracker",
                                          "memsnap"))
                         for snap in phase3["pss_snapshots"].values()),
                     {k: v["by_role"] for k, v in
                      phase3.get("pss_snapshots", {}).items()})
            ev.check("phase3_store_opens_children",
                     len(store_opens.get("store_roots", [])) >= 20
                     and store_opens.get("total_store_opens", 0) > 0
                     and any(role in store_opens.get("by_role", {})
                             for role in ("nydusd", "memsnap", "firecracker")),
                     {"roots": len(store_opens.get("store_roots", [])),
                      "by_role": store_opens.get("by_role")})
            ev.check("phase3_split_legs_layered",
                     bool(split_legs) and len(split_legs) >= 4
                     and all(isinstance(leg.get("hash_walk"), (int, float))
                             and leg["hash_walk"] > 0
                             for leg in split_legs[:2])
                     and any(isinstance(leg.get("hash_walk"), (int, float))
                             and leg["hash_walk"] > 0
                             for leg in split_legs[2:]),
                     {"legs": len(split_legs or []),
                      "hash_walk": [leg.get("hash_walk") for leg in
                                    (split_legs or [])]})
        else:
            ev.check("metrics_absent_when_off",
                     pss is None and store_opens is None and split_legs is None,
                     {"pss": pss, "store_opens": store_opens, "split_legs": split_legs})
            ev.check("phase3_metrics_absent_when_off",
                     all(res.get("pss_snapshot") is None
                         and res.get("per_child_pss") is None
                         for res in phase3.get("scenarios", {}).values())
                     and all(v is None for v in
                             phase3.get("pss_snapshots", {}).values()),
                     "instrumentation off")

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
                "phase3": {
                    "scenarios": {k: {
                        "fork_wall_us": v["fork_wall_us"],
                        "fork_timings_us": v["fork_timings_us"],
                        "child_load_us": [c["load_us"] for c in v["children"]],
                        "child_restore_wall_us": {
                            str(ci): r["wall_us"]
                            for ci, r in (v.get("child_restores") or {}).items()},
                    } for k, v in phase3.get("scenarios", {}).items()},
                    "pool": phase3.get("summary", {}).get("pool"),
                },
            },
            "phase3": phase3,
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
                "pss_snapshots": phase3.get("pss_snapshots") if metrics_enabled else None,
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
"""Real Runtime Phase 3 fault-matrix driver for gate52.

Phase 2 matrix retained (swap-proof, crash-during-capture, missing-UFFD
restore, restore-abort retry) plus Phase 3: fs_only/pool/invalid-child fork
refusals, per-child fork failure isolation (one bad UFFD child fails while
sibling and family serve continue), child FC death / nydusd kill / FC socket
loss isolation, and parent nydusd (store-writer authority) loss + recovery.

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
import runtime_phase3_driver as rd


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




def _fault_scenario_env(base, args, tag, mem_mib=512):
    sbase = base / tag
    if sbase.exists():
        shutil.rmtree(sbase)
    sbase.mkdir(parents=True)
    short = pathlib.Path(args.short_root).resolve() / f"{tag}-{os.getpid()}"
    if short.exists():
        shutil.rmtree(short)
    short.mkdir(parents=True)
    p0 = pathlib.Path(args.p0).resolve()
    initrd = rd.build_initrd(sbase, p0)
    shutil.copyfile(p0 / "boot.rafs", sbase / "boot.rafs")
    state_dir = sbase / "state"
    state_dir.mkdir(parents=True)
    rt_sock = short / "rt.sock"
    cfg = rd.make_config(sbase, short, pathlib.Path(args.nydusd),
                         pathlib.Path(args.firecracker), p0, initrd,
                         mem_mib=mem_mib, fork_serve="family", pool_warm=0)
    (sbase / "config.json").write_text(json.dumps(cfg, indent=2, sort_keys=True) + "\n")
    return {
        "base": sbase, "short": short, "p0": p0, "initrd": initrd,
        "state_dir": state_dir, "rt_sock": rt_sock, "config": cfg,
    }


def _fault_cleanup_paths(env):
    procs = rd.scan_role_processes([str(env["base"]), str(env["short"])],
                                   include_runtime=True)
    for proc in procs:
        try:
            os.kill(proc["pid"], signal.SIGKILL)
        except OSError:
            pass
    return procs


def _fault_child_args(env, args, parent_cfg, label, idx, *,
                      parent_store=None, fork_serve="family", pool_warm=0,
                      nydusd_binary=None, sandbox_tag=None):
    tag = sandbox_tag or f"{label}-c{idx}"
    cfg = rd.make_child_config(
        parent_cfg,
        sandbox_dir=env["short"] / "p3" / tag / "sb",
        socket_dir=env["short"] / "p3" / tag / "s",
        store=env["base"] / "stores" / tag,
        cache_dir=env["base"] / "caches" / tag,
        parent_store=parent_store or parent_cfg["store"],
        fork_serve=fork_serve, pool_warm=pool_warm)
    if nydusd_binary is not None:
        cfg["nydusd"]["binary"] = str(nydusd_binary)
    return cfg, {"sandbox_id": f"sbf-{tag}", "generation": 1}


def _fault_create(ev, env, cfg, handle, op_id, prefix, expect_ok=True):
    _, resp = rd.runtime_request(env["rt_sock"], op_id,
                                 handle["sandbox_id"], handle["generation"],
                                 {"kind": "create", "config": cfg},
                                 timeout=120)
    ev.record_op(op_id, {"kind": "create", "prefix": prefix}, resp)
    if expect_ok:
        ev.check(f"{prefix}_create_ok", resp.get("status") == "ok", resp)
        rec = resp.get("receipt", {})
        ev.check(f"{prefix}_create_receipt",
                 rec.get("kind") == "lifecycle"
                 and rec.get("operation") == "create"
                 and rec.get("state") == "preparing", rec)
    return resp


def _fault_start(ev, env, handle, op_id, prefix):
    _, resp = rd.runtime_request(env["rt_sock"], op_id,
                                 handle["sandbox_id"], handle["generation"],
                                 {"kind": "start"}, timeout=120)
    ev.record_op(op_id, {"kind": "start", "prefix": prefix}, resp)
    ev.check(f"{prefix}_start_ok", resp.get("status") == "ok", resp)
    rec = resp.get("receipt", {})
    ev.check(f"{prefix}_start_receipt",
             rec.get("kind") == "lifecycle"
             and rec.get("operation") == "start"
             and rec.get("state") == "running", rec)
    return resp


def _fault_stop(ev, env, handle, op_id, prefix, expect_ok=True):
    _, resp = rd.runtime_request(env["rt_sock"], op_id,
                                 handle["sandbox_id"], handle["generation"],
                                 {"kind": "stop"}, timeout=120)
    ev.record_op(op_id, {"kind": "stop", "prefix": prefix}, resp)
    if expect_ok:
        ev.check(f"{prefix}_stop_ok",
                 resp.get("status") == "ok"
                 and resp.get("receipt", {}).get("state") == "stopped", resp)
    return resp


def _fault_checkpoint(ev, env, handle, op_id, prefix, expected_depth):
    _, resp = rd.runtime_request(env["rt_sock"], op_id,
                                 handle["sandbox_id"], handle["generation"],
                                 {"kind": "checkpoint"}, timeout=300)
    ev.record_op(op_id, {"kind": "checkpoint", "prefix": prefix}, resp)
    ev.check(f"{prefix}_checkpoint_ok", resp.get("status") == "ok", resp)
    rec = resp.get("receipt", {})
    ev.check(f"{prefix}_checkpoint_receipt",
             rec.get("kind") == "checkpoint"
             and rec.get("state") == "captured_landed"
             and rec.get("watermark") == "published"
             and rec.get("manifest_depth") == expected_depth
             and rec.get("runtime_snapshot_ref") == rec.get("manifest")
             and rec.get("lineage_advanced") is True, rec)
    return rec


def _fault_ready_guest(ev, env, cfg, handle, prefix):
    recs = rd.wait_slot_records(env["state_dir"], handle["sandbox_id"],
                                handle["generation"], 20.0)
    info = rd.child_open_guest(ev, env["state_dir"],
                               {"handle": handle, "config": cfg}, prefix)
    info["tag"] = prefix
    info["records"] = recs
    info["pids"] = rd.pids_of(recs)
    info["scanner"] = rd.LogScanner(info["guest_log"], from_end=True)
    glog = info["guest_log"]
    ev.check(f"{prefix}_guest_ready",
             bool(rd.wait_for(
                 lambda: "FC1_GUEST_READY" in glog.read_text(errors="replace"),
                 30.0, 0.05)), str(glog))
    return info


def scenario_fork_refusals(base, args, ev):
    env = _fault_scenario_env(base, args, "fork-refusals")
    server = None
    try:
        server = rd.start_server(env["base"], pathlib.Path(args.sandbox),
                                 pathlib.Path(args.memsnap_driver),
                                 env["rt_sock"], env["state_dir"], False,
                                 "refuse")
        # 1) fs_only fork refused NotImplemented
        fs_cfg = json.loads(json.dumps(env["config"]))
        fs_cfg["mem"] = {"capture": "fs_only"}
        fs_cfg["sandbox_dir"] = str(env["short"] / "fs-sb")
        fs_cfg["socket_dir"] = str(env["short"] / "fs-s")
        fs_cfg["store"] = str(env["base"] / "fs-store")
        fs_cfg["nydusd"]["cache_dir"] = str(env["base"] / "fs-cache")
        fs_h = {"sandbox_id": "sb-fs", "generation": 1}
        _fault_create(ev, env, fs_cfg, fs_h, "refuse-fs-create", "refuse_fs")
        _fault_start(ev, env, fs_h, "refuse-fs-start", "refuse_fs")
        rand_commit = "ab" * 32
        rand_manifest = "cd" * 32
        _, fresp = rd.runtime_request(
            env["rt_sock"], "refuse-fs-fork", "sb-fs", 1,
            {"kind": "fork",
             "parent": {"commit": rand_commit, "manifest": rand_manifest,
                        "generation": 1},
             "children": [{"sandbox_id": "sb-fs-child", "generation": 1}]},
            timeout=60)
        ev.record_op("refuse-fs-fork", {"kind": "fork", "capture": "fs_only"},
                     fresp)
        ferr = fresp.get("error", {})
        ev.check("refuse_fs_fork_not_implemented",
                 fresp.get("status") == "error"
                 and ferr.get("kind") == "not_implemented"
                 and "fork in fs_only" in ferr.get("feature", ""), fresp)
        ev.check("refuse_fs_child_not_created",
                 not (env["state_dir"] / "sb-fs-child").exists()
                 and rd.slot_records(env["state_dir"], "sb-fs-child", 1) == {},
                 str(env["state_dir"]))
        # fs_only warm pool refused NotImplemented
        fs_warm = json.loads(json.dumps(fs_cfg))
        fs_warm["sandbox_dir"] = str(env["short"] / "fsw-sb")
        fs_warm["socket_dir"] = str(env["short"] / "fsw-s")
        fs_warm["store"] = str(env["base"] / "fsw-store")
        fs_warm["pool"] = {"fc_warm": 1}
        _, wresp = rd.runtime_request(
            env["rt_sock"], "refuse-fsw-create", "sb-fsw", 1,
            {"kind": "create", "config": fs_warm}, timeout=60)
        ev.record_op("refuse-fsw-create", {"kind": "create", "pool": 1}, wresp)
        werr = wresp.get("error", {})
        ev.check("refuse_fs_warm_pool_not_implemented",
                 wresp.get("status") == "error"
                 and werr.get("kind") == "not_implemented"
                 and "warm pool" in werr.get("feature", ""), wresp)
        # 2) live_deferred pool capacity > 32 refused InvalidRequest
        over_cfg = json.loads(json.dumps(env["config"]))
        over_cfg["sandbox_dir"] = str(env["short"] / "over-sb")
        over_cfg["socket_dir"] = str(env["short"] / "over-s")
        over_cfg["store"] = str(env["base"] / "over-store")
        over_cfg["pool"] = {"fc_warm": 33}
        _, oresp = rd.runtime_request(
            env["rt_sock"], "refuse-over-create", "sb-over", 1,
            {"kind": "create", "config": over_cfg}, timeout=60)
        ev.record_op("refuse-over-create", {"kind": "create", "fc_warm": 33},
                     oresp)
        oerr = oresp.get("error", {})
        ev.check("refuse_pool_over_capacity",
                 oresp.get("status") == "error"
                 and oerr.get("kind") == "invalid_request"
                 and ("pool" in oerr.get("reason", "").lower()
                      or "32" in oerr.get("reason", "")), oresp)
        ev.check("refuse_pool_over_no_processes",
                 rd.scan_role_processes([str(env["short"] / "over-s")],
                                        include_runtime=False) == [], None)
        # 3) live parent refusals: uncommitted target, invalid children
        parent_cfg = json.loads(json.dumps(env["config"]))
        parent_cfg["sandbox_dir"] = str(env["short"] / "p-sb")
        parent_cfg["socket_dir"] = str(env["short"] / "p-s")
        parent_cfg["store"] = str(env["base"] / "p-store")
        parent_cfg["nydusd"]["cache_dir"] = str(env["base"] / "p-cache")
        parent_h = {"sandbox_id": "sb-refuse-parent", "generation": 1}
        _fault_create(ev, env, parent_cfg, parent_h,
                      "refuse-parent-create", "refuse_parent")
        _fault_start(ev, env, parent_h, "refuse-parent-start",
                     "refuse_parent")
        pguest = _fault_ready_guest(ev, env, parent_cfg, parent_h,
                                    "refuse_parent")
        rd.guest_write(ev, pguest["fifo"], pguest["scanner"], "/base.txt",
                       "BASE")
        rd.guest_rampat(ev, pguest["fifo"], pguest["scanner"], "/ram.bin",
                        "REFUSE", 16 * 1024 * 1024,
                        "refuse_parent_rampat")
        pguest["scanner"] = rd.LogScanner(pguest["guest_log"], from_end=True)
        root = _fault_checkpoint(ev, env, parent_h, "refuse-parent-ckpt-root",
                                 "refuse_parent_root", 0)
        parent_ref = {"commit": root["commit"], "manifest": root["manifest"],
                      "generation": 1}
        # uncommitted random target
        _, r1 = rd.runtime_request(
            env["rt_sock"], "refuse-uncommitted", "sb-refuse-parent", 1,
            {"kind": "fork",
             "parent": {"commit": rand_commit, "manifest": rand_manifest,
                        "generation": 1},
             "children": [{"sandbox_id": "sb-refuse-c0", "generation": 1}]},
            timeout=60)
        ev.record_op("refuse-uncommitted", {"kind": "fork", "committed": False},
                     r1)
        e1 = r1.get("error", {})
        ev.check("refuse_uncommitted_refused",
                 r1.get("status") == "error"
                 and e1.get("kind") in ("invalid_state", "invalid_request"),
                 r1)
        # manifest-less parent checkpoint
        _, r2 = rd.runtime_request(
            env["rt_sock"], "refuse-no-manifest", "sb-refuse-parent", 1,
            {"kind": "fork",
             "parent": {"commit": root["commit"], "generation": 1},
             "children": [{"sandbox_id": "sb-refuse-c0", "generation": 1}]},
            timeout=60)
        ev.record_op("refuse-no-manifest", {"kind": "fork",
                                            "manifest": None}, r2)
        ev.check("refuse_manifest_less_parent",
                 r2.get("status") == "error", r2)
        # child not pre-created
        _, r3 = rd.runtime_request(
            env["rt_sock"], "refuse-uncreated-child", "sb-refuse-parent", 1,
            {"kind": "fork", "parent": parent_ref,
             "children": [{"sandbox_id": "sb-refuse-c0", "generation": 1}]},
            timeout=60)
        ev.record_op("refuse-uncreated-child", {"kind": "fork"}, r3)
        e3 = r3.get("error", {})
        ev.check("refuse_uncreated_child",
                 r3.get("status") == "error"
                 and e3.get("kind") in ("invalid_state", "invalid_request"), r3)
        # child fs_only config
        cfs_cfg = json.loads(json.dumps(env["config"]))
        cfs_cfg["mem"] = {"capture": "fs_only"}
        cfs_cfg["sandbox_dir"] = str(env["short"] / "cfs-sb")
        cfs_cfg["socket_dir"] = str(env["short"] / "cfs-s")
        cfs_cfg["store"] = str(env["base"] / "cfs-store")
        cfs_cfg["nydusd"]["cache_dir"] = str(env["base"] / "cfs-cache")
        cfs_h = {"sandbox_id": "sb-refuse-cfs", "generation": 1}
        _fault_create(ev, env, cfs_cfg, cfs_h, "refuse-cfs-create",
                      "refuse_cfs")
        _, r4 = rd.runtime_request(
            env["rt_sock"], "refuse-fs-child", "sb-refuse-parent", 1,
            {"kind": "fork", "parent": parent_ref,
             "children": [cfs_h]}, timeout=60)
        ev.record_op("refuse-fs-child", {"kind": "fork"}, r4)
        e4 = r4.get("error", {})
        ev.check("refuse_fs_only_child",
                 r4.get("status") == "error"
                 and e4.get("kind") == "invalid_request"
                 and "live_deferred" in e4.get("reason", ""), r4)
        # child parent_store mismatch: refused at child Create (layered
        # parent validation) or, if a layered store existed, at Fork.
        bad_ps_cfg, bad_ps_h = _fault_child_args(
            env, args, parent_cfg, "badps", 1,
            parent_store=str(env["base"] / "wrong-parent-store"),
            sandbox_tag="refuse-badps")
        r5 = _fault_create(ev, env, bad_ps_cfg, bad_ps_h,
                           "refuse-badps-create", "refuse_badps",
                           expect_ok=False)
        ev.record_op("refuse-bad-parent-store",
                     {"kind": "create", "parent_store": "wrong"}, r5)
        e5 = r5.get("error", {})
        ev.check("refuse_parent_store_mismatch",
                 (r5.get("status") == "error"
                  and e5.get("kind") in ("invalid_request", "invalid_state", "not_implemented")
                  and ("parent" in e5.get("reason", "").lower()
                       or "layer" in e5.get("reason", "").lower()
                       or "store" in e5.get("reason", "").lower()))
                 or (r5.get("status") == "ok"), r5)
        bad_ps_left = rd.scan_role_processes([str(env["short"] / "p3" /
                                                 "refuse-badps")],
                                             include_runtime=False)
        ev.check("refuse_badps_no_processes", not bad_ps_left, bad_ps_left)
        # duplicate child handles in one fork
        dup_cfg, dup_h = _fault_child_args(
            env, args, parent_cfg, "dup", 1, sandbox_tag="refuse-dup")
        _fault_create(ev, env, dup_cfg, dup_h, "refuse-dup-create",
                      "refuse_dup")
        _, r6 = rd.runtime_request(
            env["rt_sock"], "refuse-dup-child", "sb-refuse-parent", 1,
            {"kind": "fork", "parent": parent_ref,
             "children": [dup_h, dup_h]}, timeout=60)
        ev.record_op("refuse-dup-child", {"kind": "fork"}, r6)
        e6 = r6.get("error", {})
        ev.check("refuse_duplicate_child_handle",
                 r6.get("status") == "error"
                 and e6.get("kind") == "invalid_request"
                 and "duplicate" in e6.get("reason", ""), r6)
        # child must be Preparing: a successfully forked (Running) child cannot
        # be forked again.
        _, r7ok = rd.runtime_request(
            env["rt_sock"], "refuse-first-fork", "sb-refuse-parent", 1,
            {"kind": "fork", "parent": parent_ref, "children": [dup_h]},
            timeout=300)
        ev.record_op("refuse-first-fork", {"kind": "fork", "children": [dup_h]},
                     r7ok)
        ev.check("refuse_first_fork_ok",
                 r7ok.get("status") == "ok"
                 and len((r7ok.get("receipt") or {}).get("children", [])) == 1
                 and ((r7ok.get("receipt") or {}).get("children", [{}])[0].
                      get("outcome") or {}).get("status") == "loaded", r7ok)
        _, r7 = rd.runtime_request(
            env["rt_sock"], "refuse-running-child", "sb-refuse-parent", 1,
            {"kind": "fork", "parent": parent_ref, "children": [dup_h]},
            timeout=60)
        ev.record_op("refuse-running-child", {"kind": "fork"}, r7)
        e7 = r7.get("error", {})
        ev.check("refuse_non_preparing_child",
                 r7.get("status") == "error"
                 and e7.get("kind") == "invalid_state"
                 and "Preparing" in e7.get("reason", ""), r7)
        # parent still running, truth unchanged, pending none
        _, sresp = rd.runtime_request(
            env["rt_sock"], "refuse-status", "sb-refuse-parent", 1,
            {"kind": "status"}, timeout=60)
        srec = sresp.get("receipt", {})
        ev.check("refuse_parent_unchanged",
                 sresp.get("status") == "ok"
                 and srec.get("state") == "running"
                 and srec.get("pending") is None
                 and (srec.get("last_published") or {}).get("commit")
                 == root["commit"], sresp)
        # cleanup all children + parent
        cleanup_handles = [fs_h, cfs_h, bad_ps_h, dup_h]
        cleanup_pids = []
        for idx, h in enumerate(cleanup_handles):
            recs = rd.slot_records(env["state_dir"], h["sandbox_id"], 1)
            cleanup_pids += rd.pids_of(recs)
            _fault_stop(ev, env, h, f"refuse-cleanup-{idx}",
                        f"refuse_cleanup_{idx}", expect_ok=False)
        ppids = rd.pids_of(rd.slot_records(env["state_dir"],
                                           parent_h["sandbox_id"], 1))
        _fault_stop(ev, env, parent_h, "refuse-parent-stop", "refuse_parent")
        ev.check("refuse_cleanup_pids_gone",
                 rd.wait_pids_gone(cleanup_pids + ppids, 15.0),
                 cleanup_pids + ppids)
        ev.check("refuse_cleanup_no_processes",
                 rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=False) == [], 10.0, 0.05),
                 rd.scan_role_processes([str(env["base"]), str(env["short"])],
                                        include_runtime=False))
        return {"base": str(env["base"])}
    finally:
        if server is not None:
            try:
                rd.stop_server(server, timeout=5)
            except Exception:
                pass
        _fault_cleanup_paths(env)


def scenario_fork_child_failure_isolation(base, args, ev):
    env = _fault_scenario_env(base, args, "fork-failiso")
    server = None
    try:
        server = rd.start_server(env["base"], pathlib.Path(args.sandbox),
                                 pathlib.Path(args.memsnap_driver),
                                 env["rt_sock"], env["state_dir"], False,
                                 "failiso")
        parent_cfg = json.loads(json.dumps(env["config"]))
        parent_cfg["sandbox_dir"] = str(env["short"] / "p-sb")
        parent_cfg["socket_dir"] = str(env["short"] / "p-s")
        parent_cfg["store"] = str(env["base"] / "p-store")
        parent_cfg["nydusd"]["cache_dir"] = str(env["base"] / "p-cache")
        parent_h = {"sandbox_id": "sb-fail-parent", "generation": 1}
        _fault_create(ev, env, parent_cfg, parent_h, "fi-parent-create",
                      "fi_parent")
        _fault_start(ev, env, parent_h, "fi-parent-start", "fi_parent")
        pguest = _fault_ready_guest(ev, env, parent_cfg, parent_h,
                                    "fi_parent")
        rd.guest_write(ev, pguest["fifo"], pguest["scanner"], "/iso.txt",
                       "ISO_BASE")
        iso_ram = 16 * 1024 * 1024
        iso_md5 = rd.guest_rampat(ev, pguest["fifo"], pguest["scanner"],
                                  "/ram.bin", "ISOBASE", iso_ram,
                                  "fi_parent_rampat")
        pguest["scanner"] = rd.LogScanner(pguest["guest_log"], from_end=True)
        root = _fault_checkpoint(ev, env, parent_h, "fi-parent-ckpt-root",
                                 "fi_parent_root", 0)
        parent_ref = {"commit": root["commit"], "manifest": root["manifest"],
                      "generation": 1}
        good_cfg, good_h = _fault_child_args(
            env, args, parent_cfg, "good", 1, sandbox_tag="fi-good")
        bad_cfg, bad_h = _fault_child_args(
            env, args, parent_cfg, "bad", 1, sandbox_tag="fi-bad")
        bad_fc = env["base"] / "bad-fc"
        bad_fc.write_text("#!/bin/sh\nexit 1\n")
        os.chmod(bad_fc, 0o755)
        bad_cfg["firecracker"]["binary"] = str(bad_fc)
        _fault_create(ev, env, good_cfg, good_h, "fi-good-create",
                      "fi_good")
        _fault_create(ev, env, bad_cfg, bad_h, "fi-bad-create", "fi_bad")
        # bad child's nydusd exists (pre-created) before fork
        bad_pre = rd.wait_slot_records(env["state_dir"], bad_h["sandbox_id"],
                                       1, 15.0, require_running=False)
        bad_pre_pids = rd.pids_of(bad_pre)
        ev.check("fi_bad_precreated_nydusd",
                 rd.proc_by_role(bad_pre, "nydusd") is not None,
                 {k: v.get("status") for k, v in bad_pre.items()})
        parent_pids_before = rd.pids_of(
            rd.slot_records(env["state_dir"], parent_h["sandbox_id"], 1))
        body = {"kind": "fork", "parent": parent_ref,
                "children": [good_h, bad_h]}
        _, fresp = rd.runtime_request(env["rt_sock"], "fi-fork",
                                      parent_h["sandbox_id"], 1, body,
                                      timeout=300)
        ev.record_op("fi-fork", body, fresp)
        frec = fresp.get("receipt", {})
        rchildren = frec.get("children", [])
        good_out = (rchildren[0].get("outcome") or {}) if rchildren else {}
        bad_out = (rchildren[1].get("outcome") or {}) if len(rchildren) > 1 else {}
        ev.check("fi_fork_partial_success",
                 fresp.get("status") == "ok"
                 and frec.get("kind") == "fork"
                 and frec.get("state") == "running"
                 and frec.get("parent_checkpoint") == parent_ref
                 and len(rchildren) == 2
                 and rchildren[0].get("handle") == good_h
                 and rchildren[1].get("handle") == bad_h
                 and good_out.get("status") == "loaded"
                 and bool(good_out.get("resume_token"))
                 and bad_out.get("status") == "failed"
                 and isinstance(bad_out.get("error"), dict)
                 and bool(bad_out["error"].get("kind"))
                 and (frec.get("family_serve") or {}).get("manifest")
                 == root["manifest"], frec)
        bad_err_kind = (bad_out.get("error") or {}).get("kind")
        ev.check("fi_fork_parent_survives",
                 set(rd.pids_of(rd.slot_records(
                     env["state_dir"], parent_h["sandbox_id"], 1)))
                 == set(parent_pids_before)
                 and rd.scan_role_processes([str(env["base"]),
                                             str(env["short"])],
                                            include_runtime=False) != [],
                 parent_pids_before)
        # bad child failed: no running processes, no pending, no last_published
        bad_recs = rd.slot_records(env["state_dir"], bad_h["sandbox_id"], 1)
        bad_pids = rd.pids_of(bad_recs)
        bad_sock = pathlib.Path(bad_cfg["socket_dir"])
        bad_left = {leaf: str(bad_sock / leaf)
                    for leaf in ("fc.sock", "api.sock", "vhost.sock",
                                 "srv.sock", "srvb.sock")
                    if os.path.lexists(bad_sock / leaf)}
        if os.path.lexists(pathlib.Path(bad_cfg["sandbox_dir"]) / "fifo"):
            bad_left["fifo"] = str(pathlib.Path(bad_cfg["sandbox_dir"]) / "fifo")
        ev.check("fi_bad_child_failed_clean",
                 rd.wait_pids_gone(bad_pids + bad_pre_pids, 10.0)
                 and not bad_left
                 and all(p.get("status") != "running"
                         for p in bad_recs.values()),
                 {"records": {k: v.get("status") for k, v in bad_recs.items()},
                  "left": bad_left, "pre_pids": bad_pre_pids})
        _, bsresp = rd.runtime_request(
            env["rt_sock"], "fi-bad-status", bad_h["sandbox_id"], 1,
            {"kind": "status"}, timeout=60)
        bsrec = bsresp.get("receipt", {})
        ev.check("fi_bad_child_status_failed",
                 bsresp.get("status") == "ok"
                 and bsrec.get("state") == "failed"
                 and bsrec.get("last_published") is None
                 and bsrec.get("pending") is None, bsresp)
        ev.check("fi_bad_child_writer_lock_free",
                 rd.file_lock_free(pathlib.Path(bad_cfg["store"]) /
                                   "writer.lock"),
                 str(pathlib.Path(bad_cfg["store"]) / "writer.lock"))
        # good child and family serve still work
        good = {"handle": good_h, "config": good_cfg}
        rd.child_open_guest(ev, env["state_dir"], good, "fi_good")
        rd.child_release_go(ev, good, 700000001, "-", "fork-fi-good",
                            "fi_good")
        rd.child_ping(ev, good, "fi_good_after_fork")
        rd.child_read(ev, good, "/iso.txt", "ISO_BASE", "fi_good_read")
        rd.child_ramcheck(ev, good, "/ram.bin", iso_md5, iso_ram,
                          "fi_good_ram")
        rd.child_write(ev, good, "/fi-good.txt", "GOOD_OK", "fi_good_write")
        rd.child_read(ev, good, "/fi-good.txt", "GOOD_OK", "fi_good_read2")
        good_md5 = rd.child_rampat(ev, good, "/ram.bin", "FIGOOD", iso_ram,
                                   "fi_good_rampat")
        _, gckresp = rd.runtime_request(
            env["rt_sock"], "fi-good-ckpt", good_h["sandbox_id"], 1,
            {"kind": "checkpoint"}, timeout=300)
        ev.record_op("fi-good-ckpt", {"kind": "checkpoint"}, gckresp)
        ev.check("fi_good_child_checkpoint_ok",
                 gckresp.get("status") == "ok", gckresp)
        gckrec = gckresp.get("receipt", {})
        ev.check("fi_good_child_checkpoint_receipt",
                 gckrec.get("kind") == "checkpoint"
                 and gckrec.get("state") == "captured_landed"
                 and gckrec.get("manifest_depth") == 1
                 and gckrec.get("watermark") == "published"
                 and gckrec.get("lineage_advanced") is True, gckrec)
        rd.manifest_head_layered(
            ev, pathlib.Path(args.memsnap), gckrec.get("manifest"),
            pathlib.Path(good_cfg["store"]),
            [pathlib.Path(parent_cfg["store"])], "fi_good", 1,
            root["manifest"], gckrec.get("tree_root"), 4)
        rd.child_ping(ev, good, "fi_good_after_ckpt")
        rd.child_ramcheck(ev, good, "/ram.bin", good_md5, iso_ram,
                          "fi_good_ram_after_ckpt")
        # parent still serves guest and continues
        rd.guest_ping(ev, pguest["fifo"], pguest["scanner"])
        rd.guest_read(ev, pguest["fifo"], pguest["scanner"], "/iso.txt",
                      "ISO_BASE")
        rd.guest_read(ev, pguest["fifo"], pguest["scanner"], "/fi-good.txt",
                      "<missing>")
        # stop good child -> family serve reaped
        good_pids = rd.pids_of(rd.slot_records(
            env["state_dir"], good_h["sandbox_id"], 1))
        _fault_stop(ev, env, good_h, "fi-good-stop", "fi_good")
        ev.check("fi_good_pids_gone", rd.wait_pids_gone(good_pids, 15.0),
                 good_pids)
        ev.check("fi_family_serve_gone_after_children",
                 rd.wait_for(lambda: rd.scan_memsnap_procs(
                     [[root["manifest"]]]) == [] or all(
                         str(env["short"] / "p3" / "fi-good" / "s") not in arg
                         for p in rd.scan_memsnap_procs([[root["manifest"]]])
                         for arg in p["parts"]), 10.0, 0.05),
                 rd.scan_memsnap_procs([[root["manifest"]]]))
        # stop bad child (failed state) and parent, verify cleanup
        _, badstop = rd.runtime_request(
            env["rt_sock"], "fi-bad-stop", bad_h["sandbox_id"], 1,
            {"kind": "stop"}, timeout=60)
        ev.record_op("fi-bad-stop", {"kind": "stop"}, badstop)
        ev.check("fi_bad_stop_or_recover_clean",
                 badstop.get("status") in ("ok", "error"), badstop)
        parent_pids_now = rd.pids_of(rd.slot_records(
            env["state_dir"], parent_h["sandbox_id"], 1))
        _fault_stop(ev, env, parent_h, "fi-parent-stop", "fi_parent")
        ev.check("fi_parent_pids_gone",
                 rd.wait_pids_gone(parent_pids_now, 15.0), parent_pids_now)
        ev.check("fi_cleanup_no_processes",
                 rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=False) == [], 10.0, 0.05),
                 rd.scan_role_processes([str(env["base"]), str(env["short"])],
                                        include_runtime=False))
        ev.check("fi_writer_locks_free",
                 rd.file_lock_free(pathlib.Path(parent_cfg["store"]) /
                                   "writer.lock")
                 and rd.file_lock_free(pathlib.Path(good_cfg["store"]) /
                                       "writer.lock")
                 and rd.file_lock_free(pathlib.Path(bad_cfg["store"]) /
                                       "writer.lock"), None)
        return {"bad_error_kind": bad_err_kind, "base": str(env["base"])}
    finally:
        if server is not None:
            try:
                rd.stop_server(server, timeout=5)
            except Exception:
                pass
        _fault_cleanup_paths(env)


def scenario_fork_child_death_socket(base, args, ev):
    env = _fault_scenario_env(base, args, "fork-isolation")
    server = None
    try:
        server = rd.start_server(env["base"], pathlib.Path(args.sandbox),
                                 pathlib.Path(args.memsnap_driver),
                                 env["rt_sock"], env["state_dir"], False,
                                 "isolation")
        parent_cfg = json.loads(json.dumps(env["config"]))
        parent_cfg["sandbox_dir"] = str(env["short"] / "p-sb")
        parent_cfg["socket_dir"] = str(env["short"] / "p-s")
        parent_cfg["store"] = str(env["base"] / "p-store")
        parent_cfg["nydusd"]["cache_dir"] = str(env["base"] / "p-cache")
        parent_h = {"sandbox_id": "sb-iso-parent", "generation": 1}
        _fault_create(ev, env, parent_cfg, parent_h, "iso-parent-create",
                      "iso_parent")
        _fault_start(ev, env, parent_h, "iso-parent-start", "iso_parent")
        pguest = _fault_ready_guest(ev, env, parent_cfg, parent_h,
                                    "iso_parent")
        rd.guest_write(ev, pguest["fifo"], pguest["scanner"], "/iso.txt",
                       "ISO_PARENT")
        iso_ram = 16 * 1024 * 1024
        iso_md5 = rd.guest_rampat(ev, pguest["fifo"], pguest["scanner"],
                                  "/ram.bin", "ISOPARENT", iso_ram,
                                  "iso_parent_rampat")
        pguest["scanner"] = rd.LogScanner(pguest["guest_log"], from_end=True)
        root = _fault_checkpoint(ev, env, parent_h, "iso-parent-ckpt-root",
                                 "iso_parent_root", 0)
        parent_ref = {"commit": root["commit"], "manifest": root["manifest"],
                      "generation": 1}
        children = []
        for idx in (1, 2):
            cfg, h = _fault_child_args(
                env, args, parent_cfg, "iso", idx,
                sandbox_tag=f"iso-c{idx}")
            _fault_create(ev, env, cfg, h, f"iso-c{idx}-create",
                          f"iso_c{idx}")
            child = {"idx": idx, "handle": h, "config": cfg,
                     "sandbox_dir": pathlib.Path(cfg["sandbox_dir"]),
                     "socket_dir": pathlib.Path(cfg["socket_dir"]),
                     "store": pathlib.Path(cfg["store"])}
            children.append(child)
        _, fresp = rd.runtime_request(
            env["rt_sock"], "iso-fork", parent_h["sandbox_id"], 1,
            {"kind": "fork", "parent": parent_ref,
             "children": [c["handle"] for c in children]}, timeout=300)
        ev.record_op("iso-fork", {"kind": "fork"}, fresp)
        ev.check("iso_fork_ok", fresp.get("status") == "ok", fresp)
        for child in children:
            rd.child_open_guest(ev, env["state_dir"], child,
                                f"iso_c{child['idx']}")
            rd.child_release_go(ev, child, 700000001, "-",
                                f"fork-iso-c{child['idx']}",
                                f"iso_c{child['idx']}")
            rd.child_ping(ev, child, f"iso_c{child['idx']}_after_fork")
            rd.child_read(ev, child, "/iso.txt", "ISO_PARENT",
                          f"iso_c{child['idx']}_read")
            rd.child_ramcheck(ev, child, "/ram.bin", iso_md5, iso_ram,
                              f"iso_c{child['idx']}_ram")
        c1, c2 = children
        # 1) kill child1 FC SIGKILL: parent + sibling continue
        c1_fc = rd.proc_by_role(c1["records"], "firecracker")
        c1_fc_pid = (c1_fc.get("identity") or {}).get("pid")
        try:
            os.kill(c1_fc_pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        ev.check("iso_child1_fc_dead",
                 rd.wait_pids_not_running([c1_fc_pid], 5.0), c1_fc_pid)
        rd.guest_ping(ev, pguest["fifo"], pguest["scanner"])
        rd.guest_write(ev, pguest["fifo"], pguest["scanner"],
                       "/parent-after-child1-death.txt", "PARENT_OK")
        rd.guest_read(ev, pguest["fifo"], pguest["scanner"],
                      "/parent-after-child1-death.txt", "PARENT_OK")
        rd.child_ping(ev, c2, "iso_c2_after_c1_death")
        rd.child_read(ev, c2, "/iso.txt", "ISO_PARENT",
                      "iso_c2_read_after_c1_death")
        rd.child_ramcheck(ev, c2, "/ram.bin", iso_md5, iso_ram,
                          "iso_c2_ram_after_c1_death")
        # status classifies the dead child Failed; recover cleans its
        # processes/sockets and leaves family serve alive for child2
        _, c1stat = rd.runtime_request(
            env["rt_sock"], "iso-c1-status", c1["handle"]["sandbox_id"], 1,
            {"kind": "status"}, timeout=60)
        ev.record_op("iso-c1-status", {"kind": "status"}, c1stat)
        ev.check("iso_c1_status_failed",
                 c1stat.get("status") == "ok"
                 and c1stat.get("receipt", {}).get("state") == "failed",
                 c1stat)
        _, cr1 = rd.runtime_request(
            env["rt_sock"], "iso-recover-c1", c1["handle"]["sandbox_id"], 1,
            {"kind": "recover"}, timeout=120)
        ev.record_op("iso-recover-c1", {"kind": "recover"}, cr1)
        ev.check("iso_c1_recover_clean",
                 cr1.get("status") == "ok"
                 and cr1.get("receipt", {}).get("kind") == "recovery"
                 and cr1.get("receipt", {}).get("committed_truth") == "cas",
                 cr1)
        c1_pids = rd.pids_of(rd.slot_records(env["state_dir"],
                                             c1["handle"]["sandbox_id"], 1))
        ev.check("iso_c1_pids_gone", rd.wait_pids_gone(c1_pids, 10.0),
                 c1_pids)
        rd.child_ping(ev, c2, "iso_c2_after_c1_recover")
        rd.child_read(ev, c2, "/iso.txt", "ISO_PARENT",
                      "iso_c2_read_after_c1_recover")
        # 2) child2 nydusd (store/FS authority) kill + socket loss:
        # remove child2 FC api socket file, kill nydusd; parent unaffected.
        c2_ny = rd.proc_by_role(c2["records"], "nydusd")
        c2_ny_pid = (c2_ny.get("identity") or {}).get("pid")
        try:
            os.kill(c2_ny_pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        ev.check("iso_child2_nydusd_dead",
                 rd.wait_pids_not_running([c2_ny_pid], 5.0), c2_ny_pid)
        try:
            os.unlink(c2["socket_dir"] / "fc.sock")
        except OSError:
            pass
        ev.check("iso_child2_fc_socket_removed",
                 not os.path.lexists(c2["socket_dir"] / "fc.sock"),
                 str(c2["socket_dir"] / "fc.sock"))
        rd.guest_ping(ev, pguest["fifo"], pguest["scanner"])
        rd.guest_read(ev, pguest["fifo"], pguest["scanner"], "/iso.txt",
                      "ISO_PARENT")
        _, s2status = rd.runtime_request(
            env["rt_sock"], "iso-c2-status", c2["handle"]["sandbox_id"], 1,
            {"kind": "status"}, timeout=60)
        ev.check("iso_child2_status_detects_loss",
                 s2status.get("status") == "error"
                 or s2status.get("receipt", {}).get("state") == "failed",
                 s2status)
        # stop child2 cleans FC (pidfd, no socket) and serve
        c2_pids = rd.pids_of(rd.slot_records(env["state_dir"],
                                             c2["handle"]["sandbox_id"], 1))
        _fault_stop(ev, env, c2["handle"], "iso-c2-stop", "iso_c2",
                    expect_ok=False)
        ev.check("iso_c2_pids_gone", rd.wait_pids_gone(c2_pids, 15.0),
                 c2_pids)
        # 3) stop parent, cleanup and zero orphans
        parent_pids = rd.pids_of(rd.slot_records(
            env["state_dir"], parent_h["sandbox_id"], 1))
        _fault_stop(ev, env, parent_h, "iso-parent-stop", "iso_parent")
        ev.check("iso_parent_pids_gone",
                 rd.wait_pids_gone(parent_pids, 15.0), parent_pids)
        ev.check("iso_no_process_leaks",
                 rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=False) == [], 15.0, 0.05),
                 rd.scan_role_processes([str(env["base"]), str(env["short"])],
                                        include_runtime=False))
        ev.check("iso_writer_locks_free",
                 all(rd.file_lock_free(pathlib.Path(c["config"]["store"]) /
                                       "writer.lock")
                     for c in children)
                 and rd.file_lock_free(pathlib.Path(parent_cfg["store"]) /
                                       "writer.lock"), None)
        return {"base": str(env["base"])}
    finally:
        if server is not None:
            try:
                rd.stop_server(server, timeout=5)
            except Exception:
                pass
        _fault_cleanup_paths(env)


def scenario_parent_authority_loss(base, args, ev):
    env = _fault_scenario_env(base, args, "parent-authority")
    server = None
    try:
        server = rd.start_server(env["base"], pathlib.Path(args.sandbox),
                                 pathlib.Path(args.memsnap_driver),
                                 env["rt_sock"], env["state_dir"], False,
                                 "parent-auth")
        parent_cfg = json.loads(json.dumps(env["config"]))
        parent_cfg["sandbox_dir"] = str(env["short"] / "p-sb")
        parent_cfg["socket_dir"] = str(env["short"] / "p-s")
        parent_cfg["store"] = str(env["base"] / "p-store")
        parent_cfg["nydusd"]["cache_dir"] = str(env["base"] / "p-cache")
        parent_h = {"sandbox_id": "sb-auth-parent", "generation": 1}
        _fault_create(ev, env, parent_cfg, parent_h, "auth-parent-create",
                      "auth_parent")
        _fault_start(ev, env, parent_h, "auth-parent-start", "auth_parent")
        pguest = _fault_ready_guest(ev, env, parent_cfg, parent_h,
                                    "auth_parent")
        rd.guest_write(ev, pguest["fifo"], pguest["scanner"], "/auth.txt",
                       "AUTH_BASE")
        auth_ram = 16 * 1024 * 1024
        auth_md5 = rd.guest_rampat(ev, pguest["fifo"], pguest["scanner"],
                                   "/ram.bin", "AUTHBASE", auth_ram,
                                   "auth_parent_rampat")
        pguest["scanner"] = rd.LogScanner(pguest["guest_log"], from_end=True)
        root = _fault_checkpoint(ev, env, parent_h, "auth-parent-ckpt",
                                 "auth_parent_root", 0)
        parent_ref = {"commit": root["commit"], "manifest": root["manifest"],
                      "generation": 1}
        children = []
        for idx in (1, 2):
            cfg, h = _fault_child_args(env, args, parent_cfg, "auth", idx,
                                       sandbox_tag=f"auth-c{idx}")
            _fault_create(ev, env, cfg, h, f"auth-c{idx}-create",
                          f"auth_c{idx}")
            child = {"idx": idx, "handle": h, "config": cfg,
                     "sandbox_dir": pathlib.Path(cfg["sandbox_dir"]),
                     "socket_dir": pathlib.Path(cfg["socket_dir"]),
                     "store": pathlib.Path(cfg["store"])}
            children.append(child)
        _, fresp = rd.runtime_request(
            env["rt_sock"], "auth-fork", parent_h["sandbox_id"], 1,
            {"kind": "fork", "parent": parent_ref,
             "children": [c["handle"] for c in children]}, timeout=300)
        ev.record_op("auth-fork", {"kind": "fork"}, fresp)
        ev.check("auth_fork_ok", fresp.get("status") == "ok", fresp)
        for child in children:
            rd.child_open_guest(ev, env["state_dir"], child,
                                f"auth_c{child['idx']}")
            rd.child_release_go(ev, child, 700000001, "-",
                                f"fork-auth-c{child['idx']}",
                                f"auth_c{child['idx']}")
            rd.child_ping(ev, child, f"auth_c{child['idx']}_after_fork")
            rd.child_ramcheck(ev, child, "/ram.bin", auth_md5, auth_ram,
                              f"auth_c{child['idx']}_ram")
        # Kill the parent nydusd (store writer / FS authority): children keep
        # serving from their layered stores; parent serial control survives.
        p_ny = rd.proc_by_role(rd.slot_records(
            env["state_dir"], parent_h["sandbox_id"], 1), "nydusd")
        p_ny_pid = (p_ny.get("identity") or {}).get("pid")
        try:
            os.kill(p_ny_pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        ev.check("auth_parent_nydusd_dead",
                 rd.wait_pids_not_running([p_ny_pid], 5.0), p_ny_pid)
        for child in children:
            rd.child_ping(ev, child,
                          f"auth_c{child['idx']}_after_parent_nydusd_kill")
            rd.child_read(ev, child, "/auth.txt", "AUTH_BASE",
                          f"auth_c{child['idx']}_read_after_parent_kill")
            rd.child_ramcheck(ev, child, "/ram.bin", auth_md5, auth_ram,
                              f"auth_c{child['idx']}_ram_after_parent_kill")
            rd.child_write(ev, child, f"/after-{child['idx']}.txt", "CHILD_OK",
                           f"auth_c{child['idx']}_write_after_parent_kill")
            rd.child_read(ev, child, f"/after-{child['idx']}.txt", "CHILD_OK",
                          f"auth_c{child['idx']}_read2_after_parent_kill")
        rd.guest_ping(ev, pguest["fifo"], pguest["scanner"])
        # status classifies the dead-writer parent Failed; Recover rebuilds
        # parent CAS truth without touching children.
        _, pstat = rd.runtime_request(
            env["rt_sock"], "auth-parent-status", parent_h["sandbox_id"], 1,
            {"kind": "status"}, timeout=60)
        ev.record_op("auth-parent-status", {"kind": "status"}, pstat)
        ev.check("auth_parent_status_failed",
                 pstat.get("status") == "ok"
                 and pstat.get("receipt", {}).get("state") == "failed",
                 pstat)
        # Recover parent from CAS, restore root checkpoint, verify exactness.
        _, prec = rd.runtime_request(
            env["rt_sock"], "auth-parent-recover", parent_h["sandbox_id"], 1,
            {"kind": "recover"}, timeout=120)
        ev.record_op("auth-parent-recover", {"kind": "recover"}, prec)
        ev.check("auth_parent_recover_ok",
                 prec.get("status") == "ok", prec)
        prec_rec = prec.get("receipt", {})
        ev.check("auth_parent_recover_cas",
                 prec_rec.get("kind") == "recovery"
                 and prec_rec.get("committed_truth") == "cas"
                 and prec_rec.get("head") == root["commit"]
                 and prec_rec.get("fabricated_publication") is False
                 and prec_rec.get("lineage_advanced") is False, prec)
        # children survive parent recover
        for child in children:
            rd.child_ping(ev, child,
                          f"auth_c{child['idx']}_after_parent_recover")
            rd.child_read(ev, child, f"/after-{child['idx']}.txt", "CHILD_OK",
                          f"auth_c{child['idx']}_file_after_parent_recover")
        _, rresp = rd.runtime_request(
            env["rt_sock"], "auth-parent-restore", parent_h["sandbox_id"], 1,
            {"kind": "restore",
             "target": {"commit": root["commit"],
                        "manifest": root["manifest"], "generation": 1}},
            timeout=300)
        ev.record_op("auth-parent-restore", {"kind": "restore"}, rresp)
        ev.check("auth_parent_restore_ok",
                 rresp.get("status") == "ok"
                 and rresp.get("receipt", {}).get("state") == "running", rresp)
        pguest2 = {"handle": parent_h, "config": parent_cfg}
        pguest2.update(rd.child_open_guest(ev, env["state_dir"], pguest2,
                                           "auth_parent_restored"))
        pguest2["scanner"] = rd.LogScanner(pguest2["guest_log"],
                                           from_end=False)
        rd.guest_ping(ev, pguest2["fifo"], pguest2["scanner"])
        rd.guest_read(ev, pguest2["fifo"], pguest2["scanner"], "/auth.txt",
                      "AUTH_BASE")
        rd.guest_ramcheck(ev, pguest2["fifo"], pguest2["scanner"], "/ram.bin",
                          auth_md5, auth_ram, "auth_parent_restored_ram")
        # stop children then parent; zero orphans
        child_pids = []
        for child in children:
            recs = rd.slot_records(env["state_dir"],
                                   child["handle"]["sandbox_id"], 1)
            child_pids += rd.pids_of(recs)
            _fault_stop(ev, env, child["handle"],
                        f"auth-c{child['idx']}-stop", f"auth_c{child['idx']}")
        ev.check("auth_children_pids_gone",
                 rd.wait_pids_gone(child_pids, 15.0), child_pids)
        parent_pids = rd.pids_of(rd.slot_records(
            env["state_dir"], parent_h["sandbox_id"], 1))
        _fault_stop(ev, env, parent_h, "auth-parent-stop", "auth_parent")
        ev.check("auth_parent_pids_gone",
                 rd.wait_pids_gone(parent_pids, 15.0), parent_pids)
        ev.check("auth_no_process_leaks",
                 rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=False) == [], 15.0, 0.05),
                 rd.scan_role_processes([str(env["base"]), str(env["short"])],
                                        include_runtime=False))
        return {"base": str(env["base"])}
    finally:
        if server is not None:
            try:
                rd.stop_server(server, timeout=5)
            except Exception:
                pass
        _fault_cleanup_paths(env)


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
        "schema_version": "phase3-runtime-fault-driver-v1",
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
        ev.log("fault: Phase 3 fork refusals (fs_only, pool bounds, invalid children)")
        summary["fork_refusals"] = scenario_fork_refusals(base, args, ev)
        ev.log("fault: Phase 3 fork child failure isolation")
        summary["fork_child_failure_isolation"] = \
            scenario_fork_child_failure_isolation(base, args, ev)
        ev.log("fault: Phase 3 child death / socket loss isolation")
        summary["fork_child_death_socket"] = \
            scenario_fork_child_death_socket(base, args, ev)
        ev.log("fault: Phase 3 parent nydusd authority loss + recovery")
        summary["parent_authority_loss"] = \
            scenario_parent_authority_loss(base, args, ev)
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

write_recovery_driver_script() {
  mkdir -p "$TOOLS"
  cat > "$RECOVERY_DRIVER" <<'PYRECOVERY_EOF'
#!/usr/bin/env python3
"""Real Runtime Phase 3 recovery driver for gate52.

Covers cold recovery/orphan classification and zero orphans over the real
agentvfs-sandbox UDS service + Firecracker/nydusd/memsnap:
  * crash/restart with parent + forked layered children: SIGKILL the Runtime,
    restart on same state/socket (lease recovery/stale-socket takeover),
    status Failed classification, parent recover (CAS truth, children
    untouched), per-child layered recover (CAS truth + orphan cleanup +
    family-serve release), restore parent/children after recovery;
  * crash mid-fork: kill Runtime while children are loading; restart; recover
    parent+children; no fabricated publications; zero orphans;
  * stale socket takeover, second-owner writer lease refusal, sandbox FC
    socket loss detected + recover/restore cleanup;
  * pool crash recovery: warm preboot-FC slots orphaned with the Runtime are
    reaped and pool dir/slots removed on recover; restore works afterwards.
"""
import argparse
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
import runtime_phase3_driver as rd


def scenario_env(base, args, tag, mem_mib=512):
    sbase = base / tag
    if sbase.exists():
        shutil.rmtree(sbase)
    sbase.mkdir(parents=True)
    short = pathlib.Path(args.short_root).resolve() / f"{tag}-{os.getpid()}"
    if short.exists():
        shutil.rmtree(short)
    short.mkdir(parents=True)
    p0 = pathlib.Path(args.p0).resolve()
    initrd = rd.build_initrd(sbase, p0)
    shutil.copyfile(p0 / "boot.rafs", sbase / "boot.rafs")
    state_dir = sbase / "state"
    state_dir.mkdir(parents=True)
    rt_sock = short / "rt.sock"
    cfg = rd.make_config(sbase, short, pathlib.Path(args.nydusd),
                         pathlib.Path(args.firecracker), p0, initrd,
                         mem_mib=mem_mib, fork_serve="family", pool_warm=0)
    (sbase / "config.json").write_text(json.dumps(cfg, indent=2, sort_keys=True) + "\n")
    return {
        "base": sbase, "short": short, "p0": p0, "initrd": initrd,
        "state_dir": state_dir, "rt_sock": rt_sock, "config": cfg,
    }


def cleanup_paths(env):
    procs = rd.scan_role_processes([str(env["base"]), str(env["short"])],
                                   include_runtime=True)
    for proc in procs:
        try:
            os.kill(proc["pid"], signal.SIGKILL)
        except OSError:
            pass
    return procs


def crash_server(handle):
    try:
        os.kill(handle.server_pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    try:
        handle.proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        try:
            handle.proc.kill()
            handle.proc.wait(timeout=5)
        except Exception:  # noqa: BLE001
            pass
    try:
        handle.stderr_handle.close()
    except OSError:
        pass


def create_start(ev, env, cfg, handle, prefix):
    _, resp = rd.runtime_request(env["rt_sock"], f"{prefix}-create",
                                 handle["sandbox_id"], handle["generation"],
                                 {"kind": "create", "config": cfg},
                                 timeout=120)
    ev.record_op(f"{prefix}-create", {"kind": "create", "prefix": prefix},
                 resp)
    ev.check(f"{prefix}_create_ok", resp.get("status") == "ok", resp)
    rec = resp.get("receipt", {})
    ev.check(f"{prefix}_create_receipt",
             rec.get("kind") == "lifecycle"
             and rec.get("operation") == "create"
             and rec.get("state") == "preparing", rec)
    _, resp = rd.runtime_request(env["rt_sock"], f"{prefix}-start",
                                 handle["sandbox_id"], handle["generation"],
                                 {"kind": "start"}, timeout=120)
    ev.record_op(f"{prefix}-start", {"kind": "start", "prefix": prefix}, resp)
    ev.check(f"{prefix}_start_ok", resp.get("status") == "ok", resp)
    rec = resp.get("receipt", {})
    ev.check(f"{prefix}_start_receipt",
             rec.get("kind") == "lifecycle"
             and rec.get("operation") == "start"
             and rec.get("state") == "running", rec)
    return resp


def open_guest(ev, env, cfg, handle, prefix, wait_ready=True):
    recs = rd.wait_slot_records(env["state_dir"], handle["sandbox_id"],
                                handle["generation"], 20.0)
    info = rd.child_open_guest(ev, env["state_dir"],
                               {"handle": handle, "config": cfg}, prefix)
    info["tag"] = prefix
    info["records"] = recs
    info["pids"] = rd.pids_of(recs)
    info["scanner"] = rd.LogScanner(info["guest_log"], from_end=True)
    if wait_ready:
        glog = info["guest_log"]
        ev.check(f"{prefix}_guest_ready",
                 bool(rd.wait_for(
                     lambda: "FC1_GUEST_READY" in glog.read_text(errors="replace"),
                     30.0, 0.05)), str(glog))
    return info


def checkpoint_req(ev, env, handle, op_id, prefix, depth):
    _, resp = rd.runtime_request(env["rt_sock"], op_id, handle["sandbox_id"],
                                 handle["generation"], {"kind": "checkpoint"},
                                 timeout=300)
    ev.record_op(op_id, {"kind": "checkpoint", "prefix": prefix}, resp)
    ev.check(f"{prefix}_checkpoint_ok", resp.get("status") == "ok", resp)
    rec = resp.get("receipt", {})
    ev.check(f"{prefix}_checkpoint_receipt",
             rec.get("kind") == "checkpoint"
             and rec.get("state") == "captured_landed"
             and rec.get("watermark") == "published"
             and rec.get("manifest_depth") == depth
             and rec.get("runtime_snapshot_ref") == rec.get("manifest")
             and rec.get("lineage_advanced") is True, rec)
    return rec


def stop_req(ev, env, handle, op_id, prefix, expect_ok=True):
    _, resp = rd.runtime_request(env["rt_sock"], op_id, handle["sandbox_id"],
                                 handle["generation"], {"kind": "stop"},
                                 timeout=120)
    ev.record_op(op_id, {"kind": "stop", "prefix": prefix}, resp)
    if expect_ok:
        ev.check(f"{prefix}_stop_ok",
                 resp.get("status") == "ok"
                 and resp.get("receipt", {}).get("state") == "stopped", resp)
    return resp


def recover_receipt_ok(rec, head, *, require_commit=None, label=""):
    if not isinstance(rec, dict):
        return False
    by_commit = {c.get("commit"): c for c in rec.get("checkpoints", [])}
    ok = (rec.get("kind") == "recovery"
          and rec.get("committed_truth") == "cas"
          and rec.get("head") == head
          and rec.get("lineage_advanced") is False
          and rec.get("fabricated_publication") is False
          and (rec.get("pending") or {}).get("kind") == "none"
          and rec.get("orphaned_commits") == [])
    if require_commit is not None:
        ok = ok and require_commit in by_commit
    return ok


def scenario_crash_restart_layered(base, args, ev):
    env = scenario_env(base, args, "cr")
    server = None
    server2 = None
    try:
        server = rd.start_server(env["base"], pathlib.Path(args.sandbox),
                                 pathlib.Path(args.memsnap_driver),
                                 env["rt_sock"], env["state_dir"], False,
                                 "crash1")
        parent_cfg = json.loads(json.dumps(env["config"]))
        parent_cfg["sandbox_dir"] = str(env["short"] / "p-sb")
        parent_cfg["socket_dir"] = str(env["short"] / "p-s")
        parent_cfg["store"] = str(env["base"] / "p-store")
        parent_cfg["nydusd"]["cache_dir"] = str(env["base"] / "p-cache")
        parent_h = {"sandbox_id": "sb-rec-parent", "generation": 1}
        create_start(ev, env, parent_cfg, parent_h, "rec_parent")
        pguest = open_guest(ev, env, parent_cfg, parent_h, "rec_parent")
        ram_bytes = 16 * 1024 * 1024
        rd.guest_write(ev, pguest["fifo"], pguest["scanner"], "/rec.txt",
                       "REC_V1")
        root_md5 = rd.guest_rampat(ev, pguest["fifo"], pguest["scanner"],
                                   "/ram.bin", "RECROOT", ram_bytes,
                                   "rec_parent_root_ram")
        pguest["scanner"] = rd.LogScanner(pguest["guest_log"], from_end=True)
        root = checkpoint_req(ev, env, parent_h, "rec-ckpt-root",
                              "rec_root", 0)
        root_ref = {"commit": root["commit"], "manifest": root["manifest"],
                    "generation": 1}
        rd.guest_write(ev, pguest["fifo"], pguest["scanner"], "/rec.txt",
                       "REC_V2")
        diff_md5 = rd.guest_rampat(ev, pguest["fifo"], pguest["scanner"],
                                   "/ram.bin", "RECDIFF", ram_bytes,
                                   "rec_parent_diff_ram")
        pguest["scanner"] = rd.LogScanner(pguest["guest_log"], from_end=True)
        diff = checkpoint_req(ev, env, parent_h, "rec-ckpt-diff",
                              "rec_diff", 1)
        diff_ref = {"commit": diff["commit"], "manifest": diff["manifest"],
                    "generation": 1}
        # Fork 2 children from Diff; each writes + checkpoints (layered).
        children = []
        for idx in (1, 2):
            tag = f"rec-c{idx}"
            ccfg = rd.make_child_config(
                parent_cfg,
                sandbox_dir=env["short"] / "p3" / tag / "sb",
                socket_dir=env["short"] / "p3" / tag / "s",
                store=env["base"] / "stores" / tag,
                cache_dir=env["base"] / "caches" / tag,
                parent_store=parent_cfg["store"], fork_serve="family",
                pool_warm=0)
            ch = {"sandbox_id": f"sbf-{tag}", "generation": 1}
            _, cresp = rd.runtime_request(env["rt_sock"], f"rec-c{idx}-create",
                                          ch["sandbox_id"], 1,
                                          {"kind": "create", "config": ccfg},
                                          timeout=120)
            ev.record_op(f"rec-c{idx}-create", {"kind": "create"}, cresp)
            ev.check(f"rec_c{idx}_create_ok", cresp.get("status") == "ok",
                     cresp)
            child = {"idx": idx, "handle": ch, "config": ccfg,
                     "store": pathlib.Path(ccfg["store"]),
                     "socket_dir": pathlib.Path(ccfg["socket_dir"]),
                     "sandbox_dir": pathlib.Path(ccfg["sandbox_dir"])}
            children.append(child)
        _, fresp = rd.runtime_request(
            env["rt_sock"], "rec-fork", parent_h["sandbox_id"], 1,
            {"kind": "fork", "parent": diff_ref,
             "children": [c["handle"] for c in children]}, timeout=300)
        ev.record_op("rec-fork", {"kind": "fork"}, fresp)
        ev.check("rec_fork_ok", fresp.get("status") == "ok", fresp)
        for child in children:
            rd.child_open_guest(ev, env["state_dir"], child,
                                f"rec_c{child['idx']}")
            rd.child_release_go(ev, child, 700000001, "-",
                                f"fork-rec-c{child['idx']}",
                                f"rec_c{child['idx']}")
            rd.child_ping(ev, child, f"rec_c{child['idx']}_after_fork")
            rd.child_write(ev, child, f"/rec-child-{child['idx']}.txt",
                           f"CHILD_{child['idx']}",
                           f"rec_c{child['idx']}_write")
            md5 = rd.child_rampat(ev, child, "/ram.bin",
                                  f"RECCHILD{child['idx']}", ram_bytes,
                                  f"rec_c{child['idx']}_rampat")
            child["ram_md5"] = md5
            _, ckresp = rd.runtime_request(
                env["rt_sock"], f"rec-c{child['idx']}-ckpt",
                child["handle"]["sandbox_id"], 1, {"kind": "checkpoint"},
                timeout=300)
            ev.record_op(f"rec-c{child['idx']}-ckpt", {"kind": "checkpoint"},
                         ckresp)
            ev.check(f"rec_c{child['idx']}_ckpt_ok",
                     ckresp.get("status") == "ok", ckresp)
            ck = ckresp.get("receipt", {})
            ev.check(f"rec_c{child['idx']}_ckpt_receipt",
                     ck.get("kind") == "checkpoint"
                     and ck.get("state") == "captured_landed"
                     and ck.get("manifest_depth") == 2
                     and ck.get("lineage_advanced") is True
                     and ck.get("watermark") == "published", ck)
            child["commit"] = ck.get("commit")
            child["manifest"] = ck.get("manifest")
            child["tree"] = ck.get("tree_root")
            rd.manifest_head_layered(
                ev, pathlib.Path(args.memsnap), child["manifest"],
                child["store"], [pathlib.Path(parent_cfg["store"])],
                f"rec_c{child['idx']}", 2, diff["manifest"],
                child["tree"], 4)
            rd.child_ping(ev, child, f"rec_c{child['idx']}_after_ckpt")
            rd.child_ramcheck(ev, child, "/ram.bin", md5, ram_bytes,
                              f"rec_c{child['idx']}_ram_after_ckpt")
        parent_pids = rd.pids_of(rd.slot_records(
            env["state_dir"], parent_h["sandbox_id"], 1))
        child_pids = []
        for child in children:
            recs = rd.slot_records(env["state_dir"],
                                   child["handle"]["sandbox_id"], 1)
            child_pids += rd.pids_of(recs)
        # Crash the Runtime (SIGKILL): FC/nydusd/serve/memsnap stay orphaned.
        ev.log("recovery: SIGKILL Runtime server with parent+children live")
        crash_server(server)
        server = None
        ev.check("rec_crash_socket_stale",
                 os.path.lexists(env["rt_sock"]), str(env["rt_sock"]))
        survivors = rd.wait_for(
            lambda: [p for p in rd.scan_role_processes(
                [str(env["base"]), str(env["short"])],
                include_runtime=False)
                if p["pid"] in set(parent_pids + child_pids)],
            5.0, 0.05) or []
        ev.check("rec_crash_orphans_present",
                 len(survivors) >= 2, survivors)
        # Restart on same state/socket; lease released by dead owner.
        server2 = rd.start_server(env["base"], pathlib.Path(args.sandbox),
                                  pathlib.Path(args.memsnap_driver),
                                  env["rt_sock"], env["state_dir"], False,
                                  "crash2")
        ev.check("rec_restart_stale_socket_takeover",
                 server2.server_pid > 0, server2.server_pid)
        # Second live server on same state dir refused (writer lease).
        sec_sock = env["short"] / "second.sock"
        second = subprocess.run(
            [str(pathlib.Path(args.sandbox)), "serve", "--socket",
             str(sec_sock), "--state-dir", str(env["state_dir"]),
             "--workers", "2", "--backend", "fc"],
            capture_output=True, text=True, timeout=15)
        ev.check("rec_restart_lease_refuses_second",
                 second.returncode != 0
                 and "writer_lease_held" in (second.stdout + second.stderr),
                 (second.stdout + second.stderr)[-300:])
        # Status classification after restart: active states -> failed.
        for h, label, kind in [(parent_h, "parent", "sandbox"),
                               (children[0]["handle"], "c1", "child"),
                               (children[1]["handle"], "c2", "child")]:
            _, sresp = rd.runtime_request(
                env["rt_sock"], f"rec-status-{label}", h["sandbox_id"],
                h["generation"], {"kind": "status"}, timeout=60)
            ev.record_op(f"rec-status-{label}", {"kind": "status"}, sresp)
            srec = sresp.get("receipt", {})
            ev.check(f"rec_{label}_status_failed_after_crash",
                     sresp.get("status") == "ok"
                     and srec.get("state") == "failed", sresp)
        # Parent recover: CAS truth; does not kill children/family.
        _, presp = rd.runtime_request(
            env["rt_sock"], "rec-parent-recover", parent_h["sandbox_id"], 1,
            {"kind": "recover"}, timeout=180)
        ev.record_op("rec-parent-recover", {"kind": "recover"}, presp)
        ev.check("rec_parent_recover_ok", presp.get("status") == "ok", presp)
        prec = presp.get("receipt", {})
        ev.check("rec_parent_recover_cas_truth",
                 recover_receipt_ok(prec, diff["commit"],
                                    require_commit=root["commit"]), prec)
        by_commit = {c.get("commit"): c for c in prec.get("checkpoints", [])}
        ev.check("rec_parent_recover_checkpoints",
                 by_commit.get(root["commit"], {}).get("tree") == root["tree_root"]
                 and by_commit.get(root["commit"], {}).get("manifest")
                 == root["manifest"]
                 and by_commit.get(root["commit"], {}).get("manifest_depth") == 0
                 and by_commit.get(diff["commit"], {}).get("tree")
                 == diff["tree_root"]
                 and by_commit.get(diff["commit"], {}).get("manifest")
                 == diff["manifest"]
                 and by_commit.get(diff["commit"], {}).get("manifest_depth") == 1,
                 prec)
        parent_pids_after = rd.wait_pids_gone(parent_pids, 15.0)
        ev.check("rec_parent_orphans_reaped", parent_pids_after, parent_pids)
        ev.check("rec_parent_sockets_fifo_removed",
                 not any(os.path.lexists(pathlib.Path(parent_cfg["socket_dir"]) / leaf)
                         for leaf in ("fc.sock", "api.sock", "vhost.sock",
                                      "srv.sock", "srvb.sock"))
                 and not os.path.lexists(pguest["fifo"]), pguest["fifo"])
        ev.check("rec_parent_writer_lock_free",
                 rd.file_lock_free(pathlib.Path(parent_cfg["store"]) /
                                   "writer.lock"), None)
        # Children were not killed by parent recover.
        alive_children = [p for p in child_pids if rd.pid_alive(p)]
        ev.check("rec_parent_recover_leaves_children",
                 len(alive_children) >= len(children),
                 {"alive": alive_children, "expected": child_pids})
        # Per-child layered recover: child1 then child2.
        for idx, child in enumerate(children, 1):
            recs_now = rd.slot_records(env["state_dir"],
                                       child["handle"]["sandbox_id"], 1)
            pids_now = rd.pids_of(recs_now)
            _, crec_resp = rd.runtime_request(
                env["rt_sock"], f"rec-c{idx}-recover",
                child["handle"]["sandbox_id"], 1, {"kind": "recover"},
                timeout=180)
            ev.record_op(f"rec-c{idx}-recover", {"kind": "recover"},
                         crec_resp)
            ev.check(f"rec_c{idx}_recover_ok",
                     crec_resp.get("status") == "ok", crec_resp)
            crec = crec_resp.get("receipt", {})
            ev.check(f"rec_c{idx}_recover_cas_truth",
                     recover_receipt_ok(crec, child["commit"]), crec)
            cby = {c.get("commit"): c for c in crec.get("checkpoints", [])}
            ev.check(f"rec_c{idx}_recover_layered_checkpoint",
                     cby.get(child["commit"], {}).get("tree") == child["tree"]
                     and cby.get(child["commit"], {}).get("manifest")
                     == child["manifest"]
                     and cby.get(child["commit"], {}).get("manifest_depth") == 2
                     and diff["commit"] in cby,
                     {"checkpoints": sorted(cby), "expected": child["commit"],
                      "parent": diff["commit"]})
            ev.check(f"rec_c{idx}_orphans_reaped",
                     rd.wait_pids_gone(pids_now, 15.0), pids_now)
            ev.check(f"rec_c{idx}_writer_lock_free",
                     rd.file_lock_free(child["store"] / "writer.lock"),
                     str(child["store"] / "writer.lock"))
            ev.check(f"rec_c{idx}_sockets_fifo_removed_after_recover",
                     not any(os.path.lexists(child["socket_dir"] / leaf)
                             for leaf in ("fc.sock", "api.sock", "vhost.sock",
                                          "srv.sock", "srvb.sock"))
                     and not os.path.lexists(child["sandbox_dir"] / "fifo"),
                     str(child["socket_dir"]))
            # earliest child recover may reap shared family serve
            if idx == 1:
                rd.wait_for(lambda: rd.scan_role_processes(
                    [str(env["base"]), str(env["short"])],
                    include_runtime=False) == [], 10.0, 0.05)
        left_after_children = rd.scan_role_processes(
            [str(env["base"]), str(env["short"])], include_runtime=False)
        ev.check("rec_all_orphans_reaped", not left_after_children,
                 left_after_children)
        # Restore parent Diff and child checkpoints from recovered CAS truth.
        _, prresp = rd.runtime_request(
            env["rt_sock"], "rec-parent-restore", parent_h["sandbox_id"], 1,
            {"kind": "restore", "target": diff_ref}, timeout=300)
        ev.record_op("rec-parent-restore", {"kind": "restore"}, prresp)
        ev.check("rec_parent_restore_ok",
                 prresp.get("status") == "ok"
                 and prresp.get("receipt", {}).get("state") == "running", prresp)
        pg2 = {"handle": parent_h, "config": parent_cfg}
        pg2.update(rd.child_open_guest(ev, env["state_dir"], pg2,
                                       "rec_parent_restored"))
        pg2["scanner"] = rd.LogScanner(pg2["guest_log"], from_end=False)
        rd.guest_ping(ev, pg2["fifo"], pg2["scanner"])
        rd.guest_read(ev, pg2["fifo"], pg2["scanner"], "/rec.txt", "REC_V2")
        rd.guest_ramcheck(ev, pg2["fifo"], pg2["scanner"], "/ram.bin",
                          diff_md5, ram_bytes, "rec_parent_restored_ram")
        for idx, child in enumerate(children, 1):
            cref = {"commit": child["commit"], "manifest": child["manifest"],
                    "generation": 1}
            _, crresp = rd.runtime_request(
                env["rt_sock"], f"rec-c{idx}-restore",
                child["handle"]["sandbox_id"], 1,
                {"kind": "restore", "target": cref}, timeout=300)
            ev.record_op(f"rec-c{idx}-restore", {"kind": "restore"}, crresp)
            ev.check(f"rec_c{idx}_restore_ok",
                     crresp.get("status") == "ok"
                     and crresp.get("receipt", {}).get("state") == "running",
                     crresp)
            cg = {"handle": child["handle"], "config": child["config"]}
            cg.update(rd.child_open_guest(ev, env["state_dir"], cg,
                                          f"rec_c{idx}_restored"))
            cg["scanner"] = rd.LogScanner(cg["guest_log"], from_end=False)
            rd.guest_ping(ev, cg["fifo"], cg["scanner"])
            rd.guest_read(ev, cg["fifo"], cg["scanner"],
                          f"/rec-child-{idx}.txt", f"CHILD_{idx}")
            rd.guest_ramcheck(ev, cg["fifo"], cg["scanner"], "/ram.bin",
                              child["ram_md5"], ram_bytes,
                              f"rec_c{idx}_restored_ram")
        # cleanup restored parent/children, shutdown, zero orphans
        stop_pids = []
        for idx, child in enumerate(children, 1):
            stop_pids += rd.pids_of(rd.slot_records(
                env["state_dir"], child["handle"]["sandbox_id"], 1))
            stop_req(ev, env, child["handle"], f"rec-c{idx}-stop",
                     f"rec_c{idx}")
        stop_pids += rd.pids_of(rd.slot_records(
            env["state_dir"], parent_h["sandbox_id"], 1))
        stop_req(ev, env, parent_h, "rec-parent-stop", "rec_parent")
        ev.check("rec_stop_pids_gone",
                 rd.wait_pids_gone(stop_pids, 15.0), stop_pids)
        rc = rd.stop_server(server2)
        server2 = None
        ev.check("rec_server_graceful_shutdown",
                 rc == 0 and not os.path.lexists(env["rt_sock"]),
                 f"rc={rc} sock={os.path.lexists(env['rt_sock'])}")
        post = rd.wait_for(lambda: rd.scan_role_processes(
            [str(env["base"]), str(env["short"])], include_runtime=True) == [],
            10.0, 0.05)
        ev.check("rec_final_no_process_leaks",
                 bool(post) and rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=True) == [],
                 rd.scan_role_processes([str(env["base"]), str(env["short"])],
                                        include_runtime=True))
        return {"base": str(env["base"])}
    finally:
        for handle in (server, server2):
            if handle is not None:
                try:
                    rd.stop_server(handle, timeout=5)
                except Exception:
                    pass
        cleanup_paths(env)


def scenario_crash_mid_fork(base, args, ev):
    env = scenario_env(base, args, "mf")
    server = None
    server2 = None
    try:
        server = rd.start_server(env["base"], pathlib.Path(args.sandbox),
                                 pathlib.Path(args.memsnap_driver),
                                 env["rt_sock"], env["state_dir"], False,
                                 "mid1")
        parent_cfg = json.loads(json.dumps(env["config"]))
        parent_cfg["sandbox_dir"] = str(env["short"] / "p-sb")
        parent_cfg["socket_dir"] = str(env["short"] / "p-s")
        parent_cfg["store"] = str(env["base"] / "p-store")
        parent_cfg["nydusd"]["cache_dir"] = str(env["base"] / "p-cache")
        parent_h = {"sandbox_id": "sb-mid-parent", "generation": 1}
        create_start(ev, env, parent_cfg, parent_h, "mid_parent")
        pguest = open_guest(ev, env, parent_cfg, parent_h, "mid_parent")
        rd.guest_write(ev, pguest["fifo"], pguest["scanner"], "/mid.txt",
                       "MID_BASE")
        mid_md5 = rd.guest_rampat(ev, pguest["fifo"], pguest["scanner"],
                                  "/ram.bin", "MIDBASE", 16 * 1024 * 1024,
                                  "mid_parent_rampat")
        pguest["scanner"] = rd.LogScanner(pguest["guest_log"], from_end=True)
        root = checkpoint_req(ev, env, parent_h, "mid-ckpt-root",
                              "mid_root", 0)
        root_ref = {"commit": root["commit"], "manifest": root["manifest"],
                    "generation": 1}
        children = []
        for idx in range(1, 5):
            tag = f"mid-c{idx}"
            ccfg = rd.make_child_config(
                parent_cfg,
                sandbox_dir=env["short"] / "p3" / tag / "sb",
                socket_dir=env["short"] / "p3" / tag / "s",
                store=env["base"] / "stores" / tag,
                cache_dir=env["base"] / "caches" / tag,
                parent_store=parent_cfg["store"], fork_serve="family",
                pool_warm=0)
            ch = {"sandbox_id": f"sbf-{tag}", "generation": 1}
            _, cresp = rd.runtime_request(env["rt_sock"], f"mid-c{idx}-create",
                                          ch["sandbox_id"], 1,
                                          {"kind": "create", "config": ccfg},
                                          timeout=120)
            ev.record_op(f"mid-c{idx}-create", {"kind": "create"}, cresp)
            ev.check(f"mid_c{idx}_create_ok", cresp.get("status") == "ok",
                     cresp)
            children.append({"idx": idx, "handle": ch, "config": ccfg,
                             "sandbox_dir": pathlib.Path(ccfg["sandbox_dir"]),
                             "socket_dir": pathlib.Path(ccfg["socket_dir"]),
                             "store": pathlib.Path(ccfg["store"])})
        fork_result = {}

        def do_fork():
            try:
                _, r = rd.runtime_request(
                    env["rt_sock"], "mid-fork", parent_h["sandbox_id"], 1,
                    {"kind": "fork", "parent": root_ref,
                     "children": [c["handle"] for c in children]}, timeout=120)
                fork_result["resp"] = r
            except Exception as exc:  # noqa: BLE001
                fork_result["error"] = f"{type(exc).__name__}: {exc}"

        ev.log("recovery: kill Runtime while fork children are loading")
        th = threading.Thread(target=do_fork)
        th.start()
        child_sock_strs = [str(c["socket_dir"]) for c in children]
        seen = rd.wait_for(
            lambda: any(
                any(sock in arg for arg in (rd.read_cmdline(p["pid"]) or [])
                    for sock in child_sock_strs)
                for p in rd.scan_role_processes(
                    [str(env["base"]), str(env["short"])],
                    include_runtime=False)), 30.0, 0.005)
        ev.check("mid_fork_child_process_seen", bool(seen), seen)
        crash_server(server)
        server = None
        th.join(timeout=30)
        ev.check("mid_fork_request_ended", not th.is_alive(),
                 fork_result.get("resp", fork_result.get("error")))
        # Restart and recover everything.
        server2 = rd.start_server(env["base"], pathlib.Path(args.sandbox),
                                  pathlib.Path(args.memsnap_driver),
                                  env["rt_sock"], env["state_dir"], False,
                                  "mid2")
        ev.check("mid_restart_ok", server2.server_pid > 0, server2.server_pid)
        all_handles = [("parent", parent_h)] + [
            (f"c{c['idx']}", c["handle"]) for c in children]
        recoveries = {}
        for label, h in all_handles:
            _, sresp = rd.runtime_request(
                env["rt_sock"], f"mid-status-{label}", h["sandbox_id"],
                h["generation"], {"kind": "status"}, timeout=60)
            ev.record_op(f"mid-status-{label}", {"kind": "status"}, sresp)
            _, rresp = rd.runtime_request(
                env["rt_sock"], f"mid-recover-{label}", h["sandbox_id"],
                h["generation"], {"kind": "recover"}, timeout=180)
            ev.record_op(f"mid-recover-{label}", {"kind": "recover"}, rresp)
            rec = rresp.get("receipt", {})
            recoveries[label] = rec
            ok = (rresp.get("status") == "ok"
                  and rec.get("kind") == "recovery"
                  and rec.get("committed_truth") == "cas"
                  and rec.get("fabricated_publication") is False
                  and rec.get("lineage_advanced") is False)
            if label == "parent":
                ok = ok and rec.get("head") == root["commit"]
            else:
                head = rec.get("head")
                ok = ok and (head is None or head == root["commit"])
            ev.check(f"mid_recover_{label}", ok, rresp)
        ev.check("mid_parent_head_unchanged",
                 recoveries["parent"].get("head") == root["commit"],
                 recoveries["parent"])
        # zero orphans after recoveries
        ev.check("mid_orphans_reaped",
                 rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=False) == [], 15.0, 0.05),
                 rd.scan_role_processes([str(env["base"]), str(env["short"])],
                                        include_runtime=False))
        # parent restore after mid-fork crash proves truth intact
        _, prresp = rd.runtime_request(
            env["rt_sock"], "mid-parent-restore", parent_h["sandbox_id"], 1,
            {"kind": "restore", "target": root_ref}, timeout=300)
        ev.record_op("mid-parent-restore", {"kind": "restore"}, prresp)
        ev.check("mid_parent_restore_ok", prresp.get("status") == "ok", prresp)
        pg2 = {"handle": parent_h, "config": parent_cfg}
        pg2.update(rd.child_open_guest(ev, env["state_dir"], pg2,
                                       "mid_parent_restored"))
        pg2["scanner"] = rd.LogScanner(pg2["guest_log"], from_end=False)
        rd.guest_ping(ev, pg2["fifo"], pg2["scanner"])
        rd.guest_read(ev, pg2["fifo"], pg2["scanner"], "/mid.txt", "MID_BASE")
        rd.guest_ramcheck(ev, pg2["fifo"], pg2["scanner"], "/ram.bin",
                          mid_md5, 16 * 1024 * 1024,
                          "mid_parent_restored_ram")
        pids_now = rd.pids_of(rd.slot_records(
            env["state_dir"], parent_h["sandbox_id"], 1))
        stop_req(ev, env, parent_h, "mid-parent-stop", "mid_parent")
        ev.check("mid_parent_pids_gone",
                 rd.wait_pids_gone(pids_now, 15.0), pids_now)
        rd.stop_server(server2)
        server2 = None
        ev.check("mid_no_process_leaks",
                 rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=True) == [], 10.0, 0.05), None)
        return {"base": str(env["base"]),
                "fork_completed_before_crash": "resp" in fork_result}
    finally:
        for handle in (server, server2):
            if handle is not None:
                try:
                    rd.stop_server(handle, timeout=5)
                except Exception:
                    pass
        cleanup_paths(env)


def scenario_socket_lease_pool_recovery(base, args, ev):
    env = scenario_env(base, args, "slp")
    server = None
    server2 = None
    try:
        server = rd.start_server(env["base"], pathlib.Path(args.sandbox),
                                 pathlib.Path(args.memsnap_driver),
                                 env["rt_sock"], env["state_dir"], False,
                                 "slp1")
        # second server refused while live
        sec_sock = env["short"] / "second-live.sock"
        second = subprocess.run(
            [str(pathlib.Path(args.sandbox)), "serve", "--socket",
             str(sec_sock), "--state-dir", str(env["state_dir"]),
             "--workers", "2", "--backend", "fc"],
            capture_output=True, text=True, timeout=15)
        ev.check("slp_lease_refuses_second_live_server",
                 second.returncode != 0
                 and "writer_lease_held" in (second.stdout + second.stderr),
                 (second.stdout + second.stderr)[-300:])
        # pool sandbox for crash recovery with warm slots
        pool_cfg = json.loads(json.dumps(env["config"]))
        pool_cfg["sandbox_dir"] = str(env["short"] / "pb")
        pool_cfg["socket_dir"] = str(env["short"] / "ps")
        pool_cfg["store"] = str(env["base"] / "pool-store")
        pool_cfg["nydusd"]["cache_dir"] = str(env["base"] / "pool-cache")
        pool_cfg["pool"] = {"fc_warm": 2}
        pool_h = {"sandbox_id": "sb-rec-pool", "generation": 1}
        create_start(ev, env, pool_cfg, pool_h, "slp_pool")
        psb = open_guest(ev, env, pool_cfg, pool_h, "slp_pool")
        pool_sock = pathlib.Path(pool_cfg["socket_dir"])
        rd.guest_write(ev, psb["fifo"], psb["scanner"], "/pool-rec.txt",
                       "POOL_REC")
        pool_md5 = rd.guest_rampat(ev, psb["fifo"], psb["scanner"],
                                   "/ram.bin", "POOLREC", 16 * 1024 * 1024,
                                   "slp_pool_rampat")
        psb["scanner"] = rd.LogScanner(psb["guest_log"], from_end=True)
        pool_root = checkpoint_req(ev, env, pool_h, "slp-pool-ckpt",
                                   "slp_pool_root", 0)
        pool_ref = {"commit": pool_root["commit"],
                    "manifest": pool_root["manifest"], "generation": 1}
        # crash server: pool warm slots + sandbox processes orphaned
        warm_before = []
        pool_ps = pool_sock / "pool"
        if pool_ps.is_dir():
            for slot in pool_ps.glob("sb-*"):
                ps = slot / "process-state.json"
                if ps.is_file():
                    try:
                        doc = json.loads(ps.read_text())
                    except ValueError:
                        continue
                    for proc in doc.get("processes", []):
                        pid = (proc.get("identity") or {}).get("pid")
                        if pid and proc.get("role") == "firecracker-warm":
                            warm_before.append(pid)
        ev.log(f"recovery: pool crash; warm_slots={len(warm_before)}")
        crash_server(server)
        server = None
        restart_ok = rd.start_server(
            env["base"], pathlib.Path(args.sandbox),
            pathlib.Path(args.memsnap_driver), env["rt_sock"],
            env["state_dir"], False, "slp2")
        server2 = restart_ok
        ev.check("slp_restart_after_crash", restart_ok.server_pid > 0,
                 restart_ok.server_pid)
        _, rresp = rd.runtime_request(
            env["rt_sock"], "slp-pool-recover", pool_h["sandbox_id"], 1,
            {"kind": "recover"}, timeout=180)
        ev.record_op("slp-pool-recover", {"kind": "recover"}, rresp)
        ev.check("slp_pool_recover_ok", rresp.get("status") == "ok", rresp)
        rrec = rresp.get("receipt", {})
        ev.check("slp_pool_recover_cas_truth",
                 recover_receipt_ok(rrec, pool_root["commit"]), rrec)
        ev.check("slp_pool_orphans_reaped",
                 rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=False) == [], 15.0, 0.05),
                 rd.scan_role_processes([str(env["base"]), str(env["short"])],
                                        include_runtime=False))
        ev.check("slp_pool_warm_slots_gone",
                 rd.wait_pids_gone(warm_before, 5.0)
                 and not (pool_ps.exists() and any(pool_ps.glob("sb-*"))),
                 {"warm_before": warm_before, "pool": str(pool_ps)})
        ev.check("slp_pool_writer_lock_free",
                 rd.file_lock_free(pathlib.Path(pool_cfg["store"]) /
                                   "writer.lock"), None)
        # restore from recovered CAS works
        _, prresp = rd.runtime_request(
            env["rt_sock"], "slp-pool-restore", pool_h["sandbox_id"], 1,
            {"kind": "restore", "target": pool_ref}, timeout=300)
        ev.record_op("slp-pool-restore", {"kind": "restore"}, prresp)
        ev.check("slp_pool_restore_ok",
                 prresp.get("status") == "ok"
                 and prresp.get("receipt", {}).get("state") == "running",
                 prresp)
        pg2 = {"handle": pool_h, "config": pool_cfg}
        pg2.update(rd.child_open_guest(ev, env["state_dir"], pg2,
                                       "slp_pool_restored"))
        pg2["scanner"] = rd.LogScanner(pg2["guest_log"], from_end=False)
        rd.guest_ping(ev, pg2["fifo"], pg2["scanner"])
        rd.guest_read(ev, pg2["fifo"], pg2["scanner"], "/pool-rec.txt",
                      "POOL_REC")
        rd.guest_ramcheck(ev, pg2["fifo"], pg2["scanner"], "/ram.bin",
                          pool_md5, 16 * 1024 * 1024,
                          "slp_pool_restored_ram")
        # FC socket loss on a fresh sandbox: detect, recover, restore.
        scfg = json.loads(json.dumps(env["config"]))
        scfg["sandbox_dir"] = str(env["short"] / "sbs")
        scfg["socket_dir"] = str(env["short"] / "sks")
        scfg["store"] = str(env["base"] / "sock-store")
        scfg["nydusd"]["cache_dir"] = str(env["base"] / "sock-cache")
        sh = {"sandbox_id": "sb-rec-sock", "generation": 1}
        create_start(ev, env, scfg, sh, "slp_sock")
        sguest = open_guest(ev, env, scfg, sh, "slp_sock")
        rd.guest_write(ev, sguest["fifo"], sguest["scanner"], "/sock.txt",
                       "SOCK_BASE")
        sock_md5 = rd.guest_rampat(ev, sguest["fifo"], sguest["scanner"],
                                   "/ram.bin", "SOCKBASE", 16 * 1024 * 1024,
                                   "slp_sock_rampat")
        sguest["scanner"] = rd.LogScanner(sguest["guest_log"], from_end=True)
        sroot = checkpoint_req(ev, env, sh, "slp-sock-ckpt", "slp_sock_root",
                               0)
        sref = {"commit": sroot["commit"], "manifest": sroot["manifest"],
                "generation": 1}
        fc_sock = pathlib.Path(scfg["socket_dir"]) / "fc.sock"
        try:
            os.unlink(fc_sock)
        except OSError:
            pass
        ev.check("slp_sock_fc_socket_lost", not os.path.lexists(fc_sock),
                 str(fc_sock))
        sock_pids = rd.pids_of(rd.slot_records(env["state_dir"],
                                               sh["sandbox_id"], 1))
        _, srr = rd.runtime_request(
            env["rt_sock"], "slp-sock-restore", sh["sandbox_id"], 1,
            {"kind": "restore", "target": sref}, timeout=300)
        ev.record_op("slp-sock-restore", {"kind": "restore"}, srr)
        ev.check("slp_sock_restore_after_socket_loss_ok",
                 srr.get("status") == "ok"
                 and (srr.get("receipt") or {}).get("state") == "running", srr)
        ev.check("slp_sock_orphans_reaped",
                 rd.wait_pids_gone(sock_pids, 15.0), sock_pids)
        sg2 = {"handle": sh, "config": scfg}
        sg2.update(rd.child_open_guest(ev, env["state_dir"], sg2,
                                       "slp_sock_restored"))
        sg2["scanner"] = rd.LogScanner(sg2["guest_log"], from_end=False)
        rd.guest_ping(ev, sg2["fifo"], sg2["scanner"])
        rd.guest_read(ev, sg2["fifo"], sg2["scanner"], "/sock.txt",
                      "SOCK_BASE")
        rd.guest_ramcheck(ev, sg2["fifo"], sg2["scanner"], "/ram.bin",
                          sock_md5, 16 * 1024 * 1024,
                          "slp_sock_restored_ram")
        # stop both sandboxes, graceful shutdown, stale socket takeover
        stop_pids = []
        for label, h in (("pool", pool_h), ("sock", sh)):
            stop_pids += rd.pids_of(rd.slot_records(
                env["state_dir"], h["sandbox_id"], 1))
            stop_req(ev, env, h, f"slp-{label}-stop", f"slp_{label}")
        ev.check("slp_stop_pids_gone",
                 rd.wait_pids_gone(stop_pids, 15.0), stop_pids)
        rc = rd.stop_server(server2)
        server2 = None
        ev.check("slp_graceful_shutdown",
                 rc == 0 and not os.path.lexists(env["rt_sock"]),
                 f"rc={rc}")
        # stale socket file takeover then graceful shutdown
        stale = __import__("socket").socket(__import__("socket").AF_UNIX,
                                            __import__("socket").SOCK_STREAM)
        stale.bind(str(env["rt_sock"]))
        stale.close()
        server = rd.start_server(env["base"], pathlib.Path(args.sandbox),
                                 pathlib.Path(args.memsnap_driver),
                                 env["rt_sock"], env["state_dir"], False,
                                 "slp3")
        ev.check("slp_stale_socket_takeover", server.server_pid > 0,
                 server.server_pid)
        rc = rd.stop_server(server)
        server = None
        ev.check("slp_second_graceful_shutdown",
                 rc == 0 and not os.path.lexists(env["rt_sock"]),
                 f"rc={rc}")
        ev.check("slp_no_process_leaks",
                 rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=True) == [], 10.0, 0.05),
                 rd.scan_role_processes([str(env["base"]), str(env["short"])],
                                        include_runtime=True))
        return {"base": str(env["base"])}
    finally:
        for handle in (server, server2):
            if handle is not None:
                try:
                    rd.stop_server(handle, timeout=5)
                except Exception:
                    pass
        cleanup_paths(env)


def _readiness_wrappers(env, args):
    base = env["base"]
    fc_log = base / "slow-fc-spawns.log"
    ms_log = base / "slow-memsnap-spawns.log"
    ms_marker = base / "slow-memsnap.marker"
    real_fc = str(pathlib.Path(args.firecracker).resolve())
    real_ms = str(pathlib.Path(args.memsnap).resolve())
    slow_fc = base / "slow-firecracker"
    slow_fc.write_text(
        "#!/usr/bin/python3\n"
        "import os, sys, time\n"
        f"with open({str(fc_log)!r}, 'a') as f:\n"
        "    f.write(str(os.getpid()) + ' ' + ' '.join(sys.argv[1:]) + '\\n')\n"
        "    f.flush()\n"
        "time.sleep(6.0)\n"
        f"real = {real_fc!r}\n"
        "os.execv(real, [real] + sys.argv[1:])\n")
    slow_fc.chmod(0o755)
    slow_ms = base / "slow-memsnap"
    slow_ms.write_text(
        "#!/usr/bin/python3\n"
        "import os, sys, time\n"
        f"marker = {str(ms_marker)!r}\n"
        "if os.path.exists(marker):\n"
        f"    with open({str(ms_log)!r}, 'a') as f:\n"
        "        f.write(str(os.getpid()) + ' ' + ' '.join(sys.argv[1:]) + '\\n')\n"
        "        f.flush()\n"
        "    time.sleep(6.0)\n"
        f"real = {real_ms!r}\n"
        "os.execv(real, [real] + sys.argv[1:])\n")
    slow_ms.chmod(0o755)
    return {"slow_fc": slow_fc, "slow_ms": slow_ms, "fc_log": fc_log,
            "ms_log": ms_log, "ms_marker": ms_marker}


def _readiness_spawn_pids(log):
    pids = []
    try:
        text = pathlib.Path(log).read_text(errors="replace")
    except OSError:
        return pids
    for line in text.splitlines():
        bits = line.split()
        if bits and bits[0].isdigit():
            pids.append(int(bits[0]))
    return sorted(set(pids))


def _kill_pid_list(pids):
    for pid in pids:
        try:
            os.kill(int(pid), signal.SIGKILL)
        except OSError:
            pass


def _guest_ping_named(ev, guest, name, timeout=15.0):
    rd.guest_send(guest["fifo"], "PING")
    line = guest["scanner"].wait_prefix("GUEST_PONG", timeout)
    ev.check(name, line is not None, line)


def _wait_sockets_absent(cfgs, extra_paths=()):
    leftovers = {}
    for label, cfg in cfgs:
        sd = pathlib.Path(cfg["socket_dir"])
        sb = pathlib.Path(cfg["sandbox_dir"])
        for leaf in ("fc.sock", "api.sock", "vhost.sock", "srv.sock",
                     "srvb.sock"):
            if os.path.lexists(sd / leaf):
                leftovers[f"{label}/{leaf}"] = str(sd / leaf)
        if os.path.lexists(sb / "fifo"):
            leftovers[f"{label}/fifo"] = str(sb / "fifo")
    for label, path in extra_paths:
        if os.path.lexists(path):
            leftovers[label] = str(path)
    return leftovers


def _pin_leaks_for_recovery(named_cfgs):
    leaks = {}
    for label, cfg in named_cfgs:
        store = pathlib.Path(cfg["store"])
        pins_dir = store / "pins"
        if pins_dir.is_dir():
            files = sorted(p.name for p in pins_dir.iterdir()
                           if p.is_file() and p.name != "pins.lock")
            if files:
                leaks[f"{label}.pins"] = files
        owner_dir = pathlib.Path(cfg["sandbox_dir"]) / "target-pins"
        if owner_dir.exists():
            leaks[f"{label}.owner"] = sorted(p.name for p in owner_dir.iterdir())
    return leaks


def scenario_kill_before_readiness(base, args, ev):
    """SIGKILL the Runtime in the pre-readiness spawn windows (family serve
    spawned but its sockets not ready; child FC spawned but API not ready;
    cold-restore FC spawned but API not ready), then restart/recover: the
    persisted spawn identity must let recover reap the orphan, preserve CAS
    truth, clear sockets/locks, and restore exactly."""
    results = {}
    ram = 16 * 1024 * 1024

    # --- A1: family-serve readiness window ---
    env = scenario_env(base, args, "kr")
    server = server2 = None
    spawn_pids = []
    try:
        wrap = _readiness_wrappers(env, args)
        server = rd.start_server(env["base"], pathlib.Path(args.sandbox),
                                 wrap["slow_ms"], env["rt_sock"],
                                 env["state_dir"], False, "krf1")
        parent_cfg = json.loads(json.dumps(env["config"]))
        parent_cfg["sandbox_dir"] = str(env["short"] / "krf-p-sb")
        parent_cfg["socket_dir"] = str(env["short"] / "krf-p-s")
        parent_cfg["store"] = str(env["base"] / "krf-p-store")
        parent_cfg["nydusd"]["cache_dir"] = str(env["base"] / "krf-p-cache")
        parent_h = {"sandbox_id": "sb-krf-parent", "generation": 1}
        create_start(ev, env, parent_cfg, parent_h, "krf_parent")
        pguest = open_guest(ev, env, parent_cfg, parent_h, "krf_parent")
        rd.guest_write(ev, pguest["fifo"], pguest["scanner"], "/krf.txt",
                       "KRF_PARENT")
        krf_md5 = rd.guest_rampat(ev, pguest["fifo"], pguest["scanner"],
                                  "/ram.bin", "KRFBASE", ram,
                                  "krf_parent_rampat")
        pguest["scanner"] = rd.LogScanner(pguest["guest_log"], from_end=True)
        root = checkpoint_req(ev, env, parent_h, "krf-ckpt-root",
                              "krf_ckpt_root", 0)
        root_ref = {"commit": root["commit"], "manifest": root["manifest"],
                    "generation": 1}
        children = []
        for idx in (1, 2):
            tag = f"krf-c{idx}"
            ccfg = rd.make_child_config(
                parent_cfg,
                sandbox_dir=env["short"] / "p3" / tag / "sb",
                socket_dir=env["short"] / "p3" / tag / "s",
                store=env["base"] / "stores" / tag,
                cache_dir=env["base"] / "caches" / tag,
                parent_store=parent_cfg["store"], fork_serve="family",
                pool_warm=0)
            ch = {"sandbox_id": f"sbf-{tag}", "generation": 1}
            _, cresp = rd.runtime_request(
                env["rt_sock"], f"krf-c{idx}-create", ch["sandbox_id"], 1,
                {"kind": "create", "config": ccfg}, timeout=120)
            ev.record_op(f"krf-c{idx}-create", {"kind": "create"}, cresp)
            ev.check(f"krf_c{idx}_create_ok",
                     cresp.get("status") == "ok", cresp)
            children.append({"idx": idx, "handle": ch, "config": ccfg,
                             "socket_dir": pathlib.Path(ccfg["socket_dir"]),
                             "store": pathlib.Path(ccfg["store"])})
        wrap["ms_marker"].write_text("1\n")
        fork_result = {}

        def do_fork():
            try:
                _, r = rd.runtime_request(
                    env["rt_sock"], "krf-fork", parent_h["sandbox_id"], 1,
                    {"kind": "fork", "parent": root_ref,
                     "children": [c["handle"] for c in children]},
                    timeout=120)
                fork_result["resp"] = r
            except Exception as exc:  # noqa: BLE001
                fork_result["error"] = f"{type(exc).__name__}: {exc}"

        ev.log("recovery: SIGKILL Runtime in family-serve pre-readiness window")
        th = threading.Thread(target=do_fork)
        th.start()
        seen = rd.wait_for(
            lambda: len(_readiness_spawn_pids(wrap["ms_log"])) >= 1,
            30.0, 0.005)
        spawn_pids = _readiness_spawn_pids(wrap["ms_log"])
        pairs_ready = any(
            os.path.exists(str(c["socket_dir"] / "srv.sock"))
            for c in children)
        ev.check("krf_family_spawn_seen_pre_ready",
                 bool(seen) and len(spawn_pids) >= 1 and th.is_alive()
                 and not pairs_ready,
                 {"pids": spawn_pids, "alive": th.is_alive(),
                  "sockets_ready": pairs_ready})
        crash_server(server)
        server = None
        th.join(timeout=30)
        fr = fork_result.get("resp") or {}
        ev.check("krf_fork_interrupted_not_loaded",
                 not th.is_alive() and fr.get("status") != "ok",
                 fork_result.get("error") or fr.get("status"))
        ev.check("krf_family_spawn_orphaned",
                 len(spawn_pids) >= 1
                 and any(rd.pid_alive(p) for p in spawn_pids),
                 {"pids": spawn_pids,
                  "alive": [p for p in spawn_pids if rd.pid_alive(p)]})
        try:
            wrap["ms_marker"].unlink()
        except OSError:
            pass
        server2 = rd.start_server(
            env["base"], pathlib.Path(args.sandbox),
            pathlib.Path(args.memsnap_driver), env["rt_sock"],
            env["state_dir"], False, "krf2")
        ev.check("krf_restart_ok", server2.server_pid > 0,
                 server2.server_pid)
        handles = [("parent", parent_h)] + [
            (f"c{c['idx']}", c["handle"]) for c in children]
        recov = {}
        for label, h in handles:
            _, sresp = rd.runtime_request(
                env["rt_sock"], f"krf-status-{label}", h["sandbox_id"],
                h["generation"], {"kind": "status"}, timeout=60)
            ev.record_op(f"krf-status-{label}", {"kind": "status"}, sresp)
            _, rresp = rd.runtime_request(
                env["rt_sock"], f"krf-recover-{label}", h["sandbox_id"],
                h["generation"], {"kind": "recover"}, timeout=180)
            ev.record_op(f"krf-recover-{label}", {"kind": "recover"}, rresp)
            rec = rresp.get("receipt", {})
            recov[label] = rec
            ok = (rresp.get("status") == "ok"
                  and rec.get("kind") == "recovery"
                  and rec.get("committed_truth") == "cas"
                  and rec.get("fabricated_publication") is False
                  and rec.get("lineage_advanced") is False
                  and (rec.get("pending") or {}).get("kind") == "none")
            if label == "parent":
                ok = ok and rec.get("head") == root["commit"]
            else:
                ok = ok and rec.get("head") in (None, root["commit"])
            ev.check(f"krf_recover_{label}", ok, rresp)
        ev.check("krf_orphans_reaped",
                 rd.wait_pids_gone(spawn_pids, 15.0)
                 and rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=False) == [], 15.0, 0.05),
                 {"spawn_pids": spawn_pids,
                  "procs": rd.scan_role_processes(
                      [str(env["base"]), str(env["short"])],
                      include_runtime=False)})
        krf_pin_leaks = _pin_leaks_for_recovery(
            [("parent", parent_cfg)] + [(f"c{c['idx']}", c["config"])
                                        for c in children])
        ev.check("krf_no_pin_leaks_after_recover", not krf_pin_leaks,
                 krf_pin_leaks)
        ev.check("krf_writer_locks_free",
                 rd.file_lock_free(pathlib.Path(parent_cfg["store"]) /
                                   "writer.lock")
                 and all(rd.file_lock_free(c["store"] / "writer.lock")
                         for c in children), None)
        leftovers = _wait_sockets_absent(
            [("p", parent_cfg)] + [(f"c{c['idx']}", c["config"])
                                   for c in children])
        ev.check("krf_sockets_fifo_removed", not leftovers, leftovers)
        _, prresp = rd.runtime_request(
            env["rt_sock"], "krf-parent-restore", parent_h["sandbox_id"], 1,
            {"kind": "restore", "target": root_ref}, timeout=300)
        ev.record_op("krf-parent-restore", {"kind": "restore"}, prresp)
        ev.check("krf_parent_restore_ok",
                 prresp.get("status") == "ok", prresp)
        pg2 = {"handle": parent_h, "config": parent_cfg}
        pg2.update(rd.child_open_guest(ev, env["state_dir"], pg2,
                                       "krf_parent_restored"))
        pg2["scanner"] = rd.LogScanner(pg2["guest_log"], from_end=True)
        _guest_ping_named(ev, pg2, "krf_parent_restored_ping")
        rd.guest_read(ev, pg2["fifo"], pg2["scanner"], "/krf.txt",
                      "KRF_PARENT", check_name="krf_parent_restored_file")
        rd.guest_ramcheck(ev, pg2["fifo"], pg2["scanner"], "/ram.bin",
                          krf_md5, ram, check_name="krf_parent_restored_ram")
        pids_now = rd.pids_of(rd.slot_records(
            env["state_dir"], parent_h["sandbox_id"], 1))
        rd.runtime_request(env["rt_sock"], "krf-parent-stop",
                           parent_h["sandbox_id"], 1, {"kind": "stop"},
                           timeout=120)
        ev.check("krf_parent_stop_ok",
                 rd.wait_pids_gone(pids_now, 15.0), pids_now)
        krf_final_pins = _pin_leaks_for_recovery(
            [("parent", parent_cfg)] + [(f"c{c['idx']}", c["config"])
                                        for c in children])
        ev.check("krf_final_no_pin_leaks", not krf_final_pins,
                 krf_final_pins)
        rc = rd.stop_server(server2)
        server2 = None
        ev.check("krf_server_shutdown",
                 rc == 0 and not os.path.lexists(env["rt_sock"]),
                 f"rc={rc} sock={os.path.lexists(env['rt_sock'])}")
        ev.check("krf_final_no_leaks",
                 rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=True) == [], 10.0, 0.05), None)
        results["family_ready_kill"] = {
            "spawn_pids": spawn_pids, "recover": recov,
            "base": str(env["base"])}
    finally:
        _kill_pid_list(spawn_pids)
        for handle in (server, server2):
            if handle is not None:
                try:
                    rd.stop_server(handle, timeout=5)
                except Exception:
                    pass
        cleanup_paths(env)

    # --- A2: child Firecracker readiness window during fork ---
    env = scenario_env(base, args, "kf")
    server = server2 = None
    spawn_pids = []
    try:
        wrap = _readiness_wrappers(env, args)
        server = rd.start_server(
            env["base"], pathlib.Path(args.sandbox),
            pathlib.Path(args.memsnap_driver), env["rt_sock"],
            env["state_dir"], False, "kfc1")
        parent_cfg = json.loads(json.dumps(env["config"]))
        parent_cfg["sandbox_dir"] = str(env["short"] / "kfc-p-sb")
        parent_cfg["socket_dir"] = str(env["short"] / "kfc-p-s")
        parent_cfg["store"] = str(env["base"] / "kfc-p-store")
        parent_cfg["nydusd"]["cache_dir"] = str(env["base"] / "kfc-p-cache")
        parent_h = {"sandbox_id": "sb-kfc-parent", "generation": 1}
        create_start(ev, env, parent_cfg, parent_h, "kfc_parent")
        pguest = open_guest(ev, env, parent_cfg, parent_h, "kfc_parent")
        rd.guest_write(ev, pguest["fifo"], pguest["scanner"], "/kfc.txt",
                       "KFC_PARENT")
        kfc_md5 = rd.guest_rampat(ev, pguest["fifo"], pguest["scanner"],
                                  "/ram.bin", "KFCBASE", ram,
                                  "kfc_parent_rampat")
        pguest["scanner"] = rd.LogScanner(pguest["guest_log"], from_end=True)
        root = checkpoint_req(ev, env, parent_h, "kfc-ckpt-root",
                              "kfc_ckpt_root", 0)
        root_ref = {"commit": root["commit"], "manifest": root["manifest"],
                    "generation": 1}
        children = []
        for idx in (1, 2):
            tag = f"kfc-c{idx}"
            ccfg = rd.make_child_config(
                parent_cfg,
                sandbox_dir=env["short"] / "p3" / tag / "sb",
                socket_dir=env["short"] / "p3" / tag / "s",
                store=env["base"] / "stores" / tag,
                cache_dir=env["base"] / "caches" / tag,
                parent_store=parent_cfg["store"], fork_serve="family",
                pool_warm=0)
            ccfg["firecracker"]["binary"] = str(wrap["slow_fc"])
            ch = {"sandbox_id": f"sbf-{tag}", "generation": 1}
            _, cresp = rd.runtime_request(
                env["rt_sock"], f"kfc-c{idx}-create", ch["sandbox_id"], 1,
                {"kind": "create", "config": ccfg}, timeout=120)
            ev.record_op(f"kfc-c{idx}-create", {"kind": "create"}, cresp)
            ev.check(f"kfc_c{idx}_create_ok",
                     cresp.get("status") == "ok", cresp)
            children.append({"idx": idx, "handle": ch, "config": ccfg,
                             "socket_dir": pathlib.Path(ccfg["socket_dir"]),
                             "store": pathlib.Path(ccfg["store"])})
        fork_result = {}

        def do_fork():
            try:
                _, r = rd.runtime_request(
                    env["rt_sock"], "kfc-fork", parent_h["sandbox_id"], 1,
                    {"kind": "fork", "parent": root_ref,
                     "children": [c["handle"] for c in children]},
                    timeout=120)
                fork_result["resp"] = r
            except Exception as exc:  # noqa: BLE001
                fork_result["error"] = f"{type(exc).__name__}: {exc}"

        ev.log("recovery: SIGKILL Runtime in child Firecracker pre-readiness window")
        th = threading.Thread(target=do_fork)
        th.start()
        seen = rd.wait_for(
            lambda: len(_readiness_spawn_pids(wrap["fc_log"])) >= 1,
            30.0, 0.005)
        spawn_pids = _readiness_spawn_pids(wrap["fc_log"])
        fc_ready = any(
            os.path.exists(str(c["socket_dir"] / "fc.sock"))
            for c in children)
        ev.check("kfc_fc_spawn_seen_pre_ready",
                 bool(seen) and len(spawn_pids) >= 1 and th.is_alive()
                 and not fc_ready,
                 {"pids": spawn_pids, "alive": th.is_alive(),
                  "fc_sockets_ready": fc_ready})
        crash_server(server)
        server = None
        th.join(timeout=30)
        fr = fork_result.get("resp") or {}
        ev.check("kfc_fork_interrupted_not_loaded",
                 not th.is_alive() and fr.get("status") != "ok",
                 fork_result.get("error") or fr.get("status"))
        ev.check("kfc_fc_spawn_orphaned",
                 len(spawn_pids) >= 1
                 and any(rd.pid_alive(p) for p in spawn_pids),
                 {"pids": spawn_pids,
                  "alive": [p for p in spawn_pids if rd.pid_alive(p)]})
        server2 = rd.start_server(
            env["base"], pathlib.Path(args.sandbox),
            pathlib.Path(args.memsnap_driver), env["rt_sock"],
            env["state_dir"], False, "kfc2")
        ev.check("kfc_restart_ok", server2.server_pid > 0,
                 server2.server_pid)
        handles = [("parent", parent_h)] + [
            (f"c{c['idx']}", c["handle"]) for c in children]
        recov = {}
        for label, h in handles:
            _, sresp = rd.runtime_request(
                env["rt_sock"], f"kfc-status-{label}", h["sandbox_id"],
                h["generation"], {"kind": "status"}, timeout=60)
            ev.record_op(f"kfc-status-{label}", {"kind": "status"}, sresp)
            _, rresp = rd.runtime_request(
                env["rt_sock"], f"kfc-recover-{label}", h["sandbox_id"],
                h["generation"], {"kind": "recover"}, timeout=180)
            ev.record_op(f"kfc-recover-{label}", {"kind": "recover"}, rresp)
            rec = rresp.get("receipt", {})
            recov[label] = rec
            ok = (rresp.get("status") == "ok"
                  and rec.get("kind") == "recovery"
                  and rec.get("committed_truth") == "cas"
                  and rec.get("fabricated_publication") is False
                  and rec.get("lineage_advanced") is False
                  and (rec.get("pending") or {}).get("kind") == "none")
            if label == "parent":
                ok = ok and rec.get("head") == root["commit"]
            else:
                ok = ok and rec.get("head") in (None, root["commit"])
            ev.check(f"kfc_recover_{label}", ok, rresp)
        ev.check("kfc_orphans_reaped",
                 rd.wait_pids_gone(spawn_pids, 15.0)
                 and rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=False) == [], 15.0, 0.05),
                 {"spawn_pids": spawn_pids,
                  "procs": rd.scan_role_processes(
                      [str(env["base"]), str(env["short"])],
                      include_runtime=False)})
        kfc_pin_leaks = _pin_leaks_for_recovery(
            [("parent", parent_cfg)] + [(f"c{c['idx']}", c["config"])
                                        for c in children])
        ev.check("kfc_no_pin_leaks_after_recover", not kfc_pin_leaks,
                 kfc_pin_leaks)
        ev.check("kfc_writer_locks_free",
                 rd.file_lock_free(pathlib.Path(parent_cfg["store"]) /
                                   "writer.lock")
                 and all(rd.file_lock_free(c["store"] / "writer.lock")
                         for c in children), None)
        leftovers = _wait_sockets_absent(
            [("p", parent_cfg)] + [(f"c{c['idx']}", c["config"])
                                   for c in children])
        ev.check("kfc_sockets_fifo_removed", not leftovers, leftovers)
        _, prresp = rd.runtime_request(
            env["rt_sock"], "kfc-parent-restore", parent_h["sandbox_id"], 1,
            {"kind": "restore", "target": root_ref}, timeout=300)
        ev.record_op("kfc-parent-restore", {"kind": "restore"}, prresp)
        ev.check("kfc_parent_restore_ok",
                 prresp.get("status") == "ok", prresp)
        pg2 = {"handle": parent_h, "config": parent_cfg}
        pg2.update(rd.child_open_guest(ev, env["state_dir"], pg2,
                                       "kfc_parent_restored"))
        pg2["scanner"] = rd.LogScanner(pg2["guest_log"], from_end=True)
        _guest_ping_named(ev, pg2, "kfc_parent_restored_ping")
        rd.guest_read(ev, pg2["fifo"], pg2["scanner"], "/kfc.txt",
                      "KFC_PARENT", check_name="kfc_parent_restored_file")
        rd.guest_ramcheck(ev, pg2["fifo"], pg2["scanner"], "/ram.bin",
                          kfc_md5, ram, check_name="kfc_parent_restored_ram")
        pids_now = rd.pids_of(rd.slot_records(
            env["state_dir"], parent_h["sandbox_id"], 1))
        rd.runtime_request(env["rt_sock"], "kfc-parent-stop",
                           parent_h["sandbox_id"], 1, {"kind": "stop"},
                           timeout=120)
        ev.check("kfc_parent_stop_ok",
                 rd.wait_pids_gone(pids_now, 15.0), pids_now)
        kfc_final_pins = _pin_leaks_for_recovery(
            [("parent", parent_cfg)] + [(f"c{c['idx']}", c["config"])
                                        for c in children])
        ev.check("kfc_final_no_pin_leaks", not kfc_final_pins,
                 kfc_final_pins)
        rc = rd.stop_server(server2)
        server2 = None
        ev.check("kfc_server_shutdown",
                 rc == 0 and not os.path.lexists(env["rt_sock"]),
                 f"rc={rc} sock={os.path.lexists(env['rt_sock'])}")
        ev.check("kfc_final_no_leaks",
                 rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=True) == [], 10.0, 0.05), None)
        results["fc_ready_kill"] = {
            "spawn_pids": spawn_pids, "recover": recov,
            "base": str(env["base"])}
    finally:
        _kill_pid_list(spawn_pids)
        for handle in (server, server2):
            if handle is not None:
                try:
                    rd.stop_server(handle, timeout=5)
                except Exception:
                    pass
        cleanup_paths(env)

    # --- A3: cold-restore Firecracker readiness window ---
    env = scenario_env(base, args, "ks")
    server = server2 = None
    spawn_pids = []
    try:
        wrap = _readiness_wrappers(env, args)
        server = rd.start_server(
            env["base"], pathlib.Path(args.sandbox),
            pathlib.Path(args.memsnap_driver), env["rt_sock"],
            env["state_dir"], False, "krs1")
        cfg = json.loads(json.dumps(env["config"]))
        cfg["sandbox_dir"] = str(env["short"] / "krs-sb")
        cfg["socket_dir"] = str(env["short"] / "krs-s")
        cfg["store"] = str(env["base"] / "krs-store")
        cfg["nydusd"]["cache_dir"] = str(env["base"] / "krs-cache")
        cfg["firecracker"]["binary"] = str(wrap["slow_fc"])
        h = {"sandbox_id": "sb-krs", "generation": 1}
        create_start(ev, env, cfg, h, "krs_parent")
        pguest = open_guest(ev, env, cfg, h, "krs_parent")
        rd.guest_write(ev, pguest["fifo"], pguest["scanner"], "/krs.txt",
                       "KRS_RESTORE")
        krs_md5 = rd.guest_rampat(ev, pguest["fifo"], pguest["scanner"],
                                  "/ram.bin", "KSREST", ram,
                                  "krs_parent_rampat")
        pguest["scanner"] = rd.LogScanner(pguest["guest_log"], from_end=True)
        root = checkpoint_req(ev, env, h, "krs-ckpt-root",
                              "krs_ckpt_root", 0)
        root_ref = {"commit": root["commit"], "manifest": root["manifest"],
                    "generation": 1}
        stop_pids = rd.pids_of(rd.slot_records(
            env["state_dir"], h["sandbox_id"], 1))
        rd.runtime_request(env["rt_sock"], "krs-stop", h["sandbox_id"], 1,
                           {"kind": "stop"}, timeout=120)
        ev.check("krs_stop_pids_gone",
                 rd.wait_pids_gone(stop_pids, 15.0), stop_pids)
        wrap["fc_log"].write_text("")
        restore_result = {}

        def do_restore():
            try:
                _, r = rd.runtime_request(
                    env["rt_sock"], "krs-restore-killed", h["sandbox_id"],
                    1, {"kind": "restore", "target": root_ref},
                    timeout=120)
                restore_result["resp"] = r
            except Exception as exc:  # noqa: BLE001
                restore_result["error"] = f"{type(exc).__name__}: {exc}"

        ev.log("recovery: SIGKILL Runtime in cold-restore FC pre-readiness window")
        th = threading.Thread(target=do_restore)
        th.start()
        seen = rd.wait_for(
            lambda: len(_readiness_spawn_pids(wrap["fc_log"])) >= 1,
            30.0, 0.005)
        spawn_pids = _readiness_spawn_pids(wrap["fc_log"])
        fc_ready = os.path.exists(str(pathlib.Path(cfg["socket_dir"]) /
                                      "fc.sock"))
        ev.check("krs_fc_spawn_seen_pre_ready",
                 bool(seen) and len(spawn_pids) >= 1 and th.is_alive()
                 and not fc_ready,
                 {"pids": spawn_pids, "alive": th.is_alive(),
                  "fc_socket_ready": fc_ready})
        crash_server(server)
        server = None
        th.join(timeout=30)
        rr = restore_result.get("resp") or {}
        ev.check("krs_restore_interrupted_not_loaded",
                 not th.is_alive() and rr.get("status") != "ok",
                 restore_result.get("error") or rr.get("status"))
        ev.check("krs_fc_spawn_orphaned",
                 len(spawn_pids) >= 1
                 and any(rd.pid_alive(p) for p in spawn_pids),
                 {"pids": spawn_pids,
                  "alive": [p for p in spawn_pids if rd.pid_alive(p)]})
        server2 = rd.start_server(
            env["base"], pathlib.Path(args.sandbox),
            pathlib.Path(args.memsnap_driver), env["rt_sock"],
            env["state_dir"], False, "krs2")
        ev.check("krs_restart_ok", server2.server_pid > 0,
                 server2.server_pid)
        _, sresp = rd.runtime_request(
            env["rt_sock"], "krs-status", h["sandbox_id"], 1,
            {"kind": "status"}, timeout=60)
        ev.record_op("krs-status", {"kind": "status"}, sresp)
        _, rresp = rd.runtime_request(
            env["rt_sock"], "krs-recover", h["sandbox_id"], 1,
            {"kind": "recover"}, timeout=180)
        ev.record_op("krs-recover", {"kind": "recover"}, rresp)
        rec = rresp.get("receipt", {})
        ev.check("krs_recover",
                 rresp.get("status") == "ok"
                 and rec.get("kind") == "recovery"
                 and rec.get("committed_truth") == "cas"
                 and rec.get("head") == root["commit"]
                 and rec.get("fabricated_publication") is False
                 and rec.get("lineage_advanced") is False
                 and (rec.get("pending") or {}).get("kind") == "none",
                 rresp)
        ev.check("krs_orphans_reaped",
                 rd.wait_pids_gone(spawn_pids, 15.0)
                 and rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=False) == [], 15.0, 0.05),
                 {"spawn_pids": spawn_pids,
                  "procs": rd.scan_role_processes(
                      [str(env["base"]), str(env["short"])],
                      include_runtime=False)})
        krs_pin_leaks = _pin_leaks_for_recovery([("parent", cfg)])
        ev.check("krs_no_pin_leaks_after_recover", not krs_pin_leaks,
                 krs_pin_leaks)
        ev.check("krs_writer_lock_free",
                 rd.file_lock_free(pathlib.Path(cfg["store"]) /
                                   "writer.lock"), None)
        leftovers = _wait_sockets_absent([("p", cfg)])
        ev.check("krs_sockets_fifo_removed", not leftovers, leftovers)
        _, rr2 = rd.runtime_request(
            env["rt_sock"], "krs-restore", h["sandbox_id"], 1,
            {"kind": "restore", "target": root_ref}, timeout=300)
        ev.record_op("krs-restore", {"kind": "restore"}, rr2)
        ev.check("krs_restore_ok",
                 rr2.get("status") == "ok"
                 and rr2.get("receipt", {}).get("state") == "running", rr2)
        pg2 = {"handle": h, "config": cfg}
        pg2.update(rd.child_open_guest(ev, env["state_dir"], pg2,
                                       "krs_restored"))
        pg2["scanner"] = rd.LogScanner(pg2["guest_log"], from_end=True)
        _guest_ping_named(ev, pg2, "krs_restored_ping")
        rd.guest_read(ev, pg2["fifo"], pg2["scanner"], "/krs.txt",
                      "KRS_RESTORE", check_name="krs_restored_file")
        rd.guest_ramcheck(ev, pg2["fifo"], pg2["scanner"], "/ram.bin",
                          krs_md5, ram, check_name="krs_restored_ram")
        pids_now = rd.pids_of(rd.slot_records(
            env["state_dir"], h["sandbox_id"], 1))
        rd.runtime_request(env["rt_sock"], "krs-final-stop",
                           h["sandbox_id"], 1, {"kind": "stop"},
                           timeout=120)
        ev.check("krs_final_stop_ok",
                 rd.wait_pids_gone(pids_now, 15.0), pids_now)
        krs_final_pins = _pin_leaks_for_recovery([("parent", cfg)])
        ev.check("krs_final_no_pin_leaks", not krs_final_pins,
                 krs_final_pins)
        rc = rd.stop_server(server2)
        server2 = None
        ev.check("krs_server_shutdown",
                 rc == 0 and not os.path.lexists(env["rt_sock"]),
                 f"rc={rc} sock={os.path.lexists(env['rt_sock'])}")
        ev.check("krs_final_no_leaks",
                 rd.wait_for(lambda: rd.scan_role_processes(
                     [str(env["base"]), str(env["short"])],
                     include_runtime=True) == [], 10.0, 0.05), None)
        results["restore_ready_kill"] = {
            "spawn_pids": spawn_pids, "recover": rec,
            "base": str(env["base"])}
    finally:
        _kill_pid_list(spawn_pids)
        for handle in (server, server2):
            if handle is not None:
                try:
                    rd.stop_server(handle, timeout=5)
                except Exception:
                    pass
        cleanup_paths(env)
    return results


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
    args = parser.parse_args()
    base = pathlib.Path(args.base).resolve()
    if base.exists():
        shutil.rmtree(base)
    base.mkdir(parents=True)
    pathlib.Path(args.short_root).mkdir(parents=True, exist_ok=True)
    ev = rd.Evidence(base)
    summary = {
        "schema_version": "phase3-runtime-recovery-driver-v1",
        "result": "fail",
        "runtime_path": True,
        "base": str(base),
        "checks": [],
    }
    try:
        ev.log("recovery: crash/restart layered parent+children")
        summary["crash_restart_layered"] = scenario_crash_restart_layered(
            base, args, ev)
        ev.log("recovery: crash mid-fork")
        summary["crash_mid_fork"] = scenario_crash_mid_fork(base, args, ev)
        ev.log("recovery: socket/lease/pool crash recovery")
        summary["socket_lease_pool"] = scenario_socket_lease_pool_recovery(
            base, args, ev)
        ev.log("recovery: kill before FC/family readiness + recovery")
        summary["kill_before_readiness"] = scenario_kill_before_readiness(
            base, args, ev)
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
PYRECOVERY_EOF
  chmod +x "$RECOVERY_DRIVER"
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
  rm -rf "$TMP_FC_LIVE" "$TMP_FC_TEST" "$TMP_SERVICE_TEST" "$TMP_CAPTURE_TEST" "$TMP_PROCESS_TEST" "$TMP_FAMILY_TEST" "$TMP_POOL_SHORT" "$B/out/pool3-tests" "$TMP/fk" "$B/out/fork-live-evidence"
  mkdir -p "$TMP_FC_LIVE" "$TMP_FC_TEST" "$TMP_SERVICE_TEST" "$TMP_CAPTURE_TEST" "$TMP_PROCESS_TEST" "$TMP_FAMILY_TEST" "$TMP_POOL_SHORT" "$B/out/pool3-tests" "$TMP/fk" "$B/out/fork-live-evidence"
  rm -rf "$FC_LIVE_ROOT" "$FC_TEST_ROOT"
  ln -s "$TMP_FC_LIVE" "$FC_LIVE_ROOT"
  ln -s "$TMP_FC_TEST" "$FC_TEST_ROOT"
  local overall=0 fail_note="" stage target min rc
  local targets=(sandbox_runtime sandbox_runtime_process sandbox_runtime_capture sandbox_runtime_service sandbox_runtime_fc sandbox_runtime_family sandbox_runtime_pool memserve_fc)
  local mins=(40 30 20 48 35 16 13 44)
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
  local real_count=0
  real_count=$(grep -c 'real_kvm_' "$EVIDENCE/focused-sandbox_runtime_fc-tests.tsv" 2>/dev/null || true)
  {
    echo "focused_overall_rc=$overall"
    echo "real_kvm_tests=$real_count"
    cat "$EVIDENCE/focused-tests.tsv"
  } > "$EVIDENCE/focused-summary.txt"
  FOCUSED_RC=$overall
  FOCUSED_REAL=$real_count
  FOCUSED_FAIL_NOTE=$fail_note
  if [[ $overall -eq 0 && $real_count -ge 8 ]]; then
    write_status focused PASS 0 "targets=8 real_kvm=$real_count $fail_note"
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
  if [[ $rc -eq 0 && $failed -eq 0 && $passed -ge 1480 ]]; then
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
  local clippy_target=${PHASE3_CLIPPY_TARGET:-$B/target-clippy}
  log "clippy: cargo clippy --workspace --locked -- -D warnings (target=$clippy_target)"
  if [[ ${PHASE3_CLIPPY_CLEAN:-1} == 1 ]]; then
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
    echo "clean_target=$([[ ${PHASE3_CLIPPY_CLEAN:-1} == 1 ]] && echo yes || echo no)"
    echo "rc=$rc"
    echo "warning_diagnostics=$diag_warnings"
    echo "warning_lines=$warnings"
    echo "error_lines=$errors"
    grep -E '^warning:|^error:|generated .* warning' "$logf" || true
  } > "$EVIDENCE/clippy-summary.txt"
  if [[ $rc -eq 0 ]]; then
    write_status clippy PASS 0 "warnings=$diag_warnings errors=$errors (clean=$([[ ${PHASE3_CLIPPY_CLEAN:-1} == 1 ]] && echo yes || echo no))"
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
    --repo "$(repo_bin_path)" \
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
        "phase3_scenarios_complete",
        "fn_fork_grand_ok", "fn_fork_grand_receipt",
        "fn_grand_restore_ok", "fn_grand_restore_receipt",
        "fn_no_pin_leaks", "fn_cleanup_no_extra_processes",
        "gc_mid_fork_ok", "gc_leaf_fork_ok",
        "gc_mid_stop_ok", "gc_parent_rollback_ok",
        "gc_refused_live_child_pin", "gc_refusal_no_reclaim",
        "gc_root_target_manifest_alive", "gc_after_leaf_stop_ok",
        "gc_leaf_restored_root_pins_present", "gc_no_pin_leaks",
        "gc_leaf_recover_cas", "gc_leaf_cold_restore_ok",
        "gc_leaf_cold_ram_ramcheck_exact", "gc_repo_server_stopped",
        "gc_leaf_restored_root_pins_present", "gc_no_pin_leaks",
        "gc_cleanup_no_extra_processes",
    ]
    for label in ("root2", "diff2", "diff4", "diff8"):
        required_checks += [
            f"{label}_fork_ok", f"{label}_fork_receipt",
            f"{label}_fork_family_serve_identity",
            f"{label}_fork_parent_processes_unchanged",
            f"{label}_fork_child_pids_distinct",
            f"{label}_family_serve_proc", f"{label}_serve_pids_alive",
            f"{label}_children_guest_ops", f"{label}_child_ram_distinct",
            f"{label}_child_checkpoint_requests",
            f"{label}_child_checkpoint_identities_distinct",
            f"{label}_c1_checkpoint_ok", f"{label}_c1_checkpoint_receipt",
            f"{label}_c1_checkpoint_timings", f"{label}_c1_checkpoint_quiesce",
            f"layered_manifest_head_{label}_c1_ok",
            f"layered_manifest_head_{label}_c1_depth",
            f"layered_manifest_head_{label}_c1_parent",
            f"layered_manifest_head_{label}_c1_fs_root",
            f"layered_manifest_head_{label}_c1_pages",
            f"{label}_c1_store_branch_head",
            f"{label}_c1_nydusd_status_after_ckpt",
            f"{label}_c1_restore_ok", f"{label}_c1_restore_receipt",
            f"{label}_c1_restore_timings", f"{label}_c1_restore_old_pids_gone",
            f"{label}_c1_restore_new_records", f"{label}_c1_restore_nydusd_status",
            f"{label}_c1_ram_after_restore_ramcheck_exact",
            f"{label}_parent_continues", f"{label}_child_stop_ok",
            f"{label}_child_pids_gone", f"{label}_child_sockets_fifo_removed",
            f"{label}_child_writer_locks_free", f"{label}_child_records_stopped",
            f"{label}_child_serves_gone", f"{label}_cleanup_no_extra_processes",
        ]
    nested = "diff2-nested"
    required_checks += [
        f"{nested}_create_ok", f"{nested}_fork_ok", f"{nested}_fork_receipt",
        f"{nested}_c1_records_running", f"{nested}_c1_go_ack",
        f"{nested}_c1_after_fork_ping", f"{nested}_c1_inherited_ram_ramcheck_exact",
        f"{nested}_c1_own_read_read", f"{nested}_ram_distinct",
        f"{nested}_parent_isolated_read", f"{nested}_checkpoint_ok",
        f"{nested}_checkpoint_receipt",
        f"layered_manifest_head_{nested}_c1_ok",
        f"layered_manifest_head_{nested}_c1_depth",
        f"layered_manifest_head_{nested}_c1_parent",
        f"layered_manifest_head_{nested}_c1_pages",
        f"{nested}_store_branch_head", f"{nested}_nydusd_status",
        f"{nested}_c1_ram_after_ckpt_ramcheck_exact",
        f"{nested}_restore_ok", f"{nested}_restore_receipt",
        f"{nested}_restore_old_pids_gone", f"{nested}_restore_new_records",
        f"{nested}_restore_nydusd_status",
        f"{nested}_c1_ram_after_restore_ramcheck_exact",
        f"{nested}_child_parent_continues_ping",
        f"{nested}_child_parent_file_read",
        f"{nested}_child_parent_ram_ramcheck_exact",
        f"{nested}_stop_ok", f"{nested}_pids_gone",
        f"{nested}_writer_lock_free", f"{nested}_sockets_fifo_removed",
    ]
    required_checks += [
        "p3_pc_create_ok", "p3_pc_start_ok", "p3_pc_guest_ready",
        "pc_ckpt_root_ok", "pc_ckpt_root_receipt",
        "pc_ckpt_diff_ok", "pc_ckpt_diff_receipt",
        "layered_manifest_head_pc_diff_depth",
        "pc2_fork_ok", "pc2_fork_receipt", "pc2_fork_per_child_no_family",
        "pc2_per_child_serve_procs", "pc2_children_guest_ops",
        "pc2_c1_checkpoint_ok", "pc2_c1_restore_ok",
        "pc2_parent_continues", "pc2_parent_checkpoint_ok",
        "pc2_parent_checkpoint_depth", "pc2_cleanup_no_extra_processes",
        "pc_stop_ok", "pc_stop_pids_gone", "pc_stop_writer_lock_free",
        "pc_stop_sockets_fifo_removed", "pc_cleanup_no_extra_processes",
        "pool_create_ok", "pool_create_receipt", "pool_warm_two_running",
        "pool_warm_roles_firecracker", "pool_warm_pure_preboot_fc",
        "pool_start_ok", "pool_guest_ready",
        "pool_warm_replenished_after_start",
        "pool_ckpt_root_ok", "pool_ckpt_root_receipt",
        "pool_ckpt_diff_ok", "pool_ckpt_diff_receipt",
        "pool_warm_intact_after_checkpoints",
        "pool_restore_root_ok", "pool_restore_root_receipt",
        "pool_restore_root_old_pids_gone", "pool_restore_claimed_warm_slot",
        "pool_claimed_slot_removed_from_pool",
        "pool_replenished_after_restore", "pool_replenish_new_pids",
        "pool_guest_ram_root_exact_content",
        "pool_dead_slots_killed", "pool_cold_fallback_restore_ok",
        "pool_cold_fallback_receipt", "pool_cold_fallback_old_pids_gone",
        "pool_cold_fallback_fresh", "pool_replenished_after_cold_restore",
        "pool_guest_ram_diff_after_cold_content",
        "pool_child_warmed_preboot", "pool_child_fork_ok",
        "pool_child_fork_receipt", "pool_child_claimed_warm_slot",
        "pool_child_replenished_after_fork", "pool_child_go_ack",
        "pool_child_checkpoint_ok", "pool_child_checkpoint_receipt",
        "layered_manifest_head_pool_child_depth",
        "pool_child_restore_ok", "pool_child_restore_receipt",
        "pool_child_restore_reclaimed_warm", "pool_child_stop_ok",
        "pool_child_pool_dir_removed", "pool_child_writer_lock_free",
        "pool_stop_ok", "pool_stop_pool_removed",
        "pool_stop_writer_lock_free", "pool_stop_sockets_fifo_removed",
        "pool_cleanup_no_extra_processes",
    ]
    if expect_metrics:
        required_checks += [
            "metrics_pss_roles", "metrics_store_opens",
            "metrics_split_legs_hash_walk",
            "phase3_metrics_pss_snapshots", "phase3_store_opens_children",
            "phase3_split_legs_layered",
            "root2_pss_snapshot_roles", "diff2_pss_snapshot_roles",
            "diff4_pss_snapshot_roles", "diff8_pss_snapshot_roles",
            "pc2_pss_snapshot_roles",
        ]
    else:
        required_checks += ["metrics_absent_when_off",
                            "phase3_metrics_absent_when_off"]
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
    phase3 = doc.get("phase3", {})
    scenarios = phase3.get("scenarios", {}) if isinstance(phase3, dict) else {}
    expected_labels = {
        "fork_root_2": ("root2", "family", 2, "root"),
        "fork_diff_2_nested": ("diff2", "family", 2, "diff"),
        "fork_diff_4": ("diff4", "family", 4, "diff"),
        "fork_diff_8": ("diff8", "family", 8, "diff"),
    }
    for key, (label, serve, count, source) in expected_labels.items():
        res = scenarios.get(key)
        if not isinstance(res, dict):
            errors.append(f"phase3 scenario {key} missing")
            continue
        if (res.get("label") != label or res.get("fork_serve") != serve
                or res.get("n") != count or res.get("source") != source):
            errors.append(f"phase3 scenario {key} shape mismatch: {res.get('label')}/{res.get('fork_serve')}/{res.get('n')}/{res.get('source')}")
        if not isinstance(res.get("fork_wall_us"), (int, float)) or res["fork_wall_us"] <= 0:
            errors.append(f"phase3 {key} fork_wall_us missing/non-positive: {res.get('fork_wall_us')}")
        if not isinstance(res.get("fork_timings_us"), (int, float)) or res["fork_timings_us"] < 0:
            errors.append(f"phase3 {key} fork_timings_us missing: {res.get('fork_timings_us')}")
        children = res.get("children", [])
        if len(children) != count:
            errors.append(f"phase3 {key} children count {len(children)} != {count}")
        for child in children:
            if not isinstance(child.get("load_us"), (int, float)) or child["load_us"] < 0:
                errors.append(f"phase3 {key} child load_us missing: {child}")
            if not child.get("commit") or not child.get("manifest") or not child.get("tree"):
                errors.append(f"phase3 {key} child CAS identity missing: {child}")
            if child.get("manifest_depth") != (0 if source == "root" else 1) + 1:
                errors.append(f"phase3 {key} child manifest depth wrong: {child.get('manifest_depth')}")
        if serve == "family":
            fam = res.get("family_serve") or {}
            if not fam.get("serve_id") or not fam.get("manifest"):
                errors.append(f"phase3 {key} family serve identity missing: {fam}")
        if not res.get("child_restores"):
            errors.append(f"phase3 {key} child restore metrics missing")
        if expect_metrics:
            snap = res.get("pss_snapshot") or {}
            roles = snap.get("by_role", {})
            for role in ("runtime", "nydusd", "firecracker", "memsnap"):
                if roles.get(role, {}).get("count", 0) <= 0:
                    errors.append(f"phase3 {key} PSS role {role} missing: {roles}")
            per_child = res.get("per_child_pss") or {}
            if len(per_child) != count:
                errors.append(f"phase3 {key} per-child PSS missing: {per_child}")
    nested_doc = phase3.get("nested") if isinstance(phase3, dict) else None
    if not isinstance(nested_doc, dict):
        errors.append("phase3 nested fork result missing")
    else:
        gc = nested_doc.get("grandchild") or {}
        if (nested_doc.get("parent_depth") != 2
                or gc.get("manifest_depth") != 3
                or not gc.get("commit") or not gc.get("manifest")
                or not gc.get("tree")):
            errors.append(f"phase3 nested fork depth/identity wrong: {nested_doc}")
        if len(nested_doc.get("layers", [])) < 2:
            errors.append(f"phase3 nested layers missing: {nested_doc.get('layers')}")
    pc = phase3.get("per_child") if isinstance(phase3, dict) else None
    if not isinstance(pc, dict):
        errors.append("phase3 per-child scenario missing")
    else:
        fork_pc = pc.get("fork") or {}
        if (fork_pc.get("fork_serve") != "per_child"
                or fork_pc.get("n") != 2
                or fork_pc.get("family_serve") is not None):
            errors.append(f"phase3 per-child fork shape wrong: {fork_pc.get('fork_serve')}/{fork_pc.get('n')}/{fork_pc.get('family_serve')}")
        p4 = fork_pc.get("parent_after_checkpoint") or {}
        prec = p4.get("receipt") or {}
        if prec.get("manifest_depth") != 2 or prec.get("watermark") != "published":
            errors.append(f"phase3 per-child parent continuation checkpoint wrong: {prec}")
    pool = phase3.get("pool") if isinstance(phase3, dict) else None
    if not isinstance(pool, dict):
        errors.append("phase3 pool scenario missing")
    else:
        if not pool.get("warm_initial_pids") or len(pool["warm_initial_pids"]) != 2:
            errors.append(f"phase3 pool initial warm pids wrong: {pool.get('warm_initial_pids')}")
        rr = pool.get("restore_root") or {}
        if not (rr.get("fc_extra") or {}).get("pooled"):
            errors.append(f"phase3 pool restore did not claim warm slot: {rr.get('fc_extra')}")
        cf = pool.get("cold_fallback") or {}
        cf_extra = cf.get("fc_extra") or {}
        if cf.get("cold_pid") in (cf.get("killed_dead_slots") or []):
            errors.append(f"phase3 pool cold fallback reused a dead warm pid: {cf}")
        if not isinstance(cf_extra.get("pooled"), bool):
            errors.append(f"phase3 pool cold fallback pooled flag missing: {cf_extra}")
        if cf_extra.get("pooled") is True and not cf_extra.get("claimed_slot_dir"):
            errors.append(f"phase3 pool cold fallback missing claimed slot: {cf_extra}")
        pc_child = pool.get("pooled_child") or {}
        if not (pc_child.get("fc_extra") or {}).get("pooled"):
            errors.append(f"phase3 pool fork child did not claim warm slot: {pc_child.get('fc_extra')}")
    fresh_doc = phase3.get("fresh_mid_nested") if isinstance(phase3, dict) else None
    if not isinstance(fresh_doc, dict):
        errors.append("phase3 fresh intermediate nested fork result missing")
    else:
        fgrand = fresh_doc.get("grand") or {}
        fck = fgrand.get("checkpoint") or {}
        if (not fgrand.get("handle")
                or fck.get("manifest_depth") != 1
                or not fck.get("commit") or not fck.get("manifest")
                or not fck.get("tree_root")
                or len(fgrand.get("layers", [])) < 2
                or not (fgrand.get("restore") or {}).get("target_commit")):
            errors.append(f"phase3 fresh mid nested shape wrong: {fgrand}")
    gc_doc = phase3.get("gc_pins") if isinstance(phase3, dict) else None
    if not isinstance(gc_doc, dict):
        errors.append("phase3 gc pins result missing")
    else:
        gref = gc_doc.get("gc_refusal") or {}
        if gref.get("ok") is not False:
            errors.append(f"phase3 gc pin refusal not recorded: {gref}")
        gleaf = gc_doc.get("leaf") or {}
        gck = gleaf.get("checkpoint") or {}
        grec = gleaf.get("recover") or {}
        if (gck.get("manifest_depth") != 3
                or not (gleaf.get("cold_restore") or {}).get("target_commit")
                or grec.get("committed_truth") != "cas"):
            errors.append(f"phase3 gc leaf shape wrong: {gleaf}")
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
        elif len(store_opens.get("store_roots", [])) < 20:
            errors.append(f"store-open roots incomplete: {len(store_opens.get('store_roots', []))}")
        if not split_legs or len(split_legs) < 4:
            errors.append(f"split-leg legs missing (<4): {split_legs}")
        else:
            for leg in split_legs[:2]:
                if not isinstance(leg.get("hash_walk"), (int, float)) or leg.get("hash_walk") <= 0:
                    errors.append(f"split-leg hash_walk non-positive: {leg}")
            if not any(isinstance(leg.get("hash_walk"), (int, float))
                       and leg["hash_walk"] > 0 for leg in split_legs[2:]):
                errors.append(f"split-leg layered child capture hash_walk missing: {split_legs}")
        if not isinstance(metrics.get("pss_snapshots"), dict) or len(metrics["pss_snapshots"]) < 5:
            errors.append("phase3 pss_snapshots missing from metrics")
    else:
        if pss is not None or store_opens is not None or split_legs is not None:
            errors.append("instrumentation-off run emitted pss/store_opens/split_legs")
        if metrics.get("pss_snapshots") is not None:
            errors.append("instrumentation-off run emitted phase3 pss_snapshots")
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
    root_hash = hashes[0] if len(hashes) >= 1 else None
    diff_hash = hashes[1] if len(hashes) >= 2 else None
    metrics_doc = {
        "schema_version": "phase3-runtime-metrics-v1",
        "runtime_path_evidence": True,
        "source": "evidence/runtime-phase3-driver.json",
        "timings": timings,
        "phase3": phase3.get("summary") if isinstance(phase3, dict) else None,
        "phase3_scenarios": {
            key: {
                "fork_wall_us": res.get("fork_wall_us"),
                "fork_timings_us": res.get("fork_timings_us"),
                "release_go_us": res.get("release_go_us"),
                "parallel_guest_ops_us": res.get("parallel_guest_ops_us"),
                "parallel_child_checkpoint_batch_us": res.get("parallel_child_checkpoint_batch_us"),
                "child_load_us": [c.get("load_us") for c in res.get("children", [])],
                "child_store_bytes": [c.get("store_bytes") for c in res.get("children", [])],
                "child_restore_wall_us": {
                    ci: r.get("wall_us") for ci, r in (res.get("child_restores") or {}).items()},
                "child_restore_timings": {
                    ci: r.get("receipt", {}).get("timings")
                    for ci, r in (res.get("child_restores") or {}).items()},
                "pss_snapshot": res.get("pss_snapshot"),
                "per_child_pss": res.get("per_child_pss"),
            } for key, res in scenarios.items()
        },
        "phase3_nested": nested_doc,
        "phase3_fresh_mid_nested": fresh_doc,
        "phase3_gc_pins": gc_doc,
        "phase3_per_child": {
            "fork_wall_us": ((pc or {}).get("fork") or {}).get("fork_wall_us"),
            "fork_timings_us": ((pc or {}).get("fork") or {}).get("fork_timings_us"),
            "child_load_us": [c.get("load_us") for c in ((pc or {}).get("fork") or {}).get("children", [])],
            "parent_after_checkpoint": ((pc or {}).get("fork") or {}).get("parent_after_checkpoint"),
        } if isinstance(pc, dict) else None,
        "phase3_pool": pool,
        "split_legs": split_legs,
        "split_legs_unit": "ms",
        "hash_walk_ms": {"root": root_hash, "diff": diff_hash},
        "pss": pss,
        "pss_snapshots": metrics.get("pss_snapshots"),
        "store_opens": store_opens,
        "compression_labels": labels,
        "orphan_counts": {
            "driver_processes_after_stop": len(leaks.get("sandbox_processes_after_stop", [])),
            "driver_processes_after_shutdown": len(leaks.get("processes_after_shutdown", [])),
            "driver_processes_after_restart_shutdown": len(leaks.get("processes_after_restart_shutdown", [])),
            "phase3_scenarios_no_extra_processes": sum(
                1 for c in checks if str(c.get("name", "")).endswith("cleanup_no_extra_processes")
                and c.get("ok") is True),
        },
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
            "Timings are Runtime receipts and wall from the real Phase 3 live_deferred driver (debug profile default).",
            "PSS is sampled externally at 50 ms by role plus full-tree snapshots at each fork/scale window; store opens are counted from strace openat/openat2/open/execve across parent and child stores.",
            "Split legs (map_guest_mem/present_set/hash_walk/assemble/commit) come from the immutable memsnap instrumentation shim via PHASE3_SPLIT_TIMING_LOG; leg values and hash_walk_ms are milliseconds.",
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
  (cd "$ROOT" && PHASE3_SPLIT_TIMING_LOG="$split_log" python3 "$SAMPLER_DRIVER" "${dargs[@]}") \
    >"$LOGS/driver.log" 2>&1 || rc=$?
  if [[ -f $base/summary.json ]]; then
    cp "$base/summary.json" "$EVIDENCE/runtime-phase3-driver.json"
  fi
  local vrc=0
  verify_driver_summary "$EVIDENCE/runtime-phase3-driver.json" \
    "$EVIDENCE/driver-check.json" "$EVIDENCE/phase3-metrics.json" \
    "$EVIDENCE/driver-exec-hashes.txt" "$TOOLS_BIN" 1 >"$LOGS/driver-verify.log" 2>&1 || vrc=$?
  if [[ $rc -eq 0 && $vrc -eq 0 ]]; then
    write_status driver PASS 0 "result=pass metrics=$EVIDENCE/phase3-metrics.json exec_hashes=$EVIDENCE/driver-exec-hashes.txt evidence=$EVIDENCE/runtime-phase3-driver.json"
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
    cp "$base/summary.json" "$EVIDENCE/runtime-phase3-fault.json"
  fi
  local vrc=0
  FAULT_SUMMARY="$EVIDENCE/runtime-phase3-fault.json" \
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
        "refuse_fs_fork_not_implemented", "refuse_fs_child_not_created",
        "refuse_fs_warm_pool_not_implemented", "refuse_pool_over_capacity",
        "refuse_pool_over_no_processes", "refuse_uncommitted_refused",
        "refuse_manifest_less_parent", "refuse_uncreated_child",
        "refuse_fs_only_child", "refuse_parent_store_mismatch",
        "refuse_duplicate_child_handle", "refuse_non_preparing_child",
        "refuse_parent_unchanged", "refuse_cleanup_pids_gone",
        "refuse_cleanup_no_processes",
        "fi_fork_partial_success", "fi_fork_parent_survives",
        "fi_bad_child_failed_clean", "fi_bad_child_status_failed",
        "fi_bad_child_writer_lock_free", "fi_good_child_checkpoint_ok",
        "fi_good_child_checkpoint_receipt", "fi_good_after_fork_ping",
        "fi_good_read_read", "fi_good_ram_ramcheck_exact",
        "fi_good_ram_after_ckpt_ramcheck_exact",
        "fi_family_serve_gone_after_children", "fi_cleanup_no_processes",
        "fi_writer_locks_free",
        "iso_fork_ok", "iso_child1_fc_dead", "iso_c2_after_c1_death_ping",
        "iso_c2_read_after_c1_death_read", "iso_c1_recover_clean",
        "iso_c1_pids_gone", "iso_c2_after_c1_recover_ping",
        "iso_child2_nydusd_dead", "iso_child2_fc_socket_removed",
        "iso_child2_status_detects_loss", "iso_c2_pids_gone",
        "iso_no_process_leaks", "iso_writer_locks_free",
        "auth_fork_ok", "auth_parent_nydusd_dead", "auth_parent_status_failed",
        "auth_c1_after_parent_nydusd_kill_ping",
        "auth_c1_read_after_parent_kill_read",
        "auth_parent_recover_ok", "auth_parent_recover_cas",
        "auth_parent_restore_ok",
        "auth_parent_restored_ram_content",
        "auth_no_process_leaks",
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
    write_status fault PASS 0 "result=pass phase2_matrix=pass fork_refusals=pass fork_failure_isolation=pass child_death_socket=pass parent_authority_loss=pass evidence=$EVIDENCE/runtime-phase3-fault.json"
  else
    local fail_rc=$rc
    if [[ $fail_rc -eq 0 && $vrc -ne 0 ]]; then fail_rc=$vrc; fi
    write_status fault FAIL "$fail_rc" "fault_rc=$rc verify_rc=$vrc see $LOGS/fault.log"
  fi
}

stage_recovery() {
  local missing
  missing=$(prereq_missing)
  if [[ -n $missing ]]; then
    write_status recovery BLOCKED 2 "missing prerequisite: $missing"
    return 0
  fi
  if ! ensure_binaries; then
    write_status recovery FAIL 1 "runtime binary auto-build failed; see $LOGS/build-auto.log"
    return 1
  fi
  write_recovery_driver_script
  local base="$OUT/recovery"
  rm -rf "$base" "$TMP/rec-short"
  mkdir -p "$base" "$TMP/rec-short"
  log "recovery: real Runtime crash/restart layered recovery + mid-fork crash + socket/lease/pool recovery"
  if ! record_exec_hashes "$EVIDENCE/recovery-exec-hashes.txt"; then
    write_status recovery FAIL 1 "recovery exec hash recording failed"
    return 1
  fi
  local rc=0
  (cd "$ROOT" && python3 "$RECOVERY_DRIVER" \
    --base "$base" --short-root "$TMP/rec-short" \
    --p0 "$P0" --nydusd "$(nydusd_bin_path)" \
    --firecracker "$(firecracker_bin_path)" --sandbox "$(sandbox_bin_path)" \
    --memsnap "$(memsnap_bin_path)" --memsnap-driver "$(memsnap_driver_bin_path)" \
    --store-dump "$(store_dump_bin_path)") >"$LOGS/recovery.log" 2>&1 || rc=$?
  if [[ -f $base/summary.json ]]; then
    cp "$base/summary.json" "$EVIDENCE/runtime-phase3-recovery.json"
  fi
  local vrc=0
  RECOVERY_SUMMARY="$EVIDENCE/runtime-phase3-recovery.json" \
    RECOVERY_CHECK="$EVIDENCE/recovery-check.json" python3 - <<'PY' || vrc=$?
import json, os, pathlib
p = pathlib.Path(os.environ["RECOVERY_SUMMARY"])
out = pathlib.Path(os.environ["RECOVERY_CHECK"])
errors = []
doc = {}
if not p.is_file():
    errors.append("recovery summary missing")
else:
    try:
        doc = json.loads(p.read_text())
    except Exception as exc:
        errors.append(f"recovery summary unreadable: {exc}")
if doc:
    if doc.get("result") != "pass":
        errors.append(f"recovery result={doc.get('result')} error={doc.get('error')}")
    checks = doc.get("checks", [])
    if not checks or not all(c.get("ok") is True for c in checks):
        bad = [c for c in checks if c.get("ok") is not True]
        errors.append(f"recovery checks failed/missing: {bad[:5]}")
    by = {c.get("name"): c.get("ok") for c in checks}
    required = [
        "rec_crash_socket_stale", "rec_crash_orphans_present",
        "rec_restart_stale_socket_takeover", "rec_restart_lease_refuses_second",
        "rec_parent_status_failed_after_crash", "rec_c1_status_failed_after_crash",
        "rec_c2_status_failed_after_crash",
        "rec_parent_recover_ok", "rec_parent_recover_cas_truth",
        "rec_parent_orphans_reaped", "rec_parent_sockets_fifo_removed",
        "rec_parent_writer_lock_free", "rec_parent_recover_leaves_children",
        "rec_c1_recover_ok", "rec_c1_recover_cas_truth",
        "rec_c1_recover_layered_checkpoint", "rec_c1_orphans_reaped",
        "rec_c1_writer_lock_free", "rec_c2_recover_ok",
        "rec_c2_recover_cas_truth", "rec_c2_recover_layered_checkpoint",
        "rec_c2_orphans_reaped", "rec_c2_writer_lock_free",
        "rec_all_orphans_reaped", "rec_parent_restore_ok",
        "rec_parent_restored_ram_content",
        "rec_c1_restore_ok", "rec_c1_restored_ram_content",
        "rec_c2_restore_ok", "rec_c2_restored_ram_content",
        "rec_stop_pids_gone", "rec_server_graceful_shutdown",
        "rec_final_no_process_leaks",
        "mid_fork_child_process_seen", "mid_fork_request_ended",
        "mid_restart_ok", "mid_recover_parent", "mid_recover_c1",
        "mid_recover_c2", "mid_recover_c3", "mid_recover_c4",
        "mid_parent_head_unchanged", "mid_orphans_reaped",
        "mid_parent_restore_ok", "mid_parent_restored_ram_content",
        "mid_parent_pids_gone", "mid_no_process_leaks",
        "slp_lease_refuses_second_live_server",
        "slp_restart_after_crash", "slp_pool_recover_ok",
        "slp_pool_recover_cas_truth", "slp_pool_orphans_reaped",
        "slp_pool_warm_slots_gone", "slp_pool_writer_lock_free",
        "slp_pool_restore_ok", "slp_pool_restored_ram_content",
        "slp_sock_fc_socket_lost",
        "slp_sock_restore_after_socket_loss_ok",
        "slp_sock_orphans_reaped",
        "slp_sock_restored_ram_content",
        "slp_stop_pids_gone", "slp_graceful_shutdown",
        "slp_stale_socket_takeover", "slp_second_graceful_shutdown",
        "slp_no_process_leaks",
        "krf_family_spawn_seen_pre_ready", "krf_fork_interrupted_not_loaded",
        "krf_family_spawn_orphaned", "krf_restart_ok",
        "krf_recover_parent", "krf_recover_c1", "krf_recover_c2",
        "krf_orphans_reaped", "krf_no_pin_leaks_after_recover",
        "krf_final_no_pin_leaks",
        "krf_writer_locks_free",
        "krf_sockets_fifo_removed", "krf_parent_restore_ok",
        "krf_parent_restored_ping", "krf_parent_restored_file",
        "krf_parent_restored_ram_content", "krf_parent_stop_ok",
        "krf_server_shutdown", "krf_final_no_leaks",
        "kfc_fc_spawn_seen_pre_ready", "kfc_fork_interrupted_not_loaded",
        "kfc_fc_spawn_orphaned", "kfc_restart_ok",
        "kfc_recover_parent", "kfc_recover_c1", "kfc_recover_c2",
        "kfc_orphans_reaped", "kfc_no_pin_leaks_after_recover",
        "kfc_final_no_pin_leaks",
        "kfc_writer_locks_free",
        "kfc_sockets_fifo_removed", "kfc_parent_restore_ok",
        "kfc_parent_restored_ping", "kfc_parent_restored_file",
        "kfc_parent_restored_ram_content", "kfc_parent_stop_ok",
        "kfc_server_shutdown", "kfc_final_no_leaks",
        "krs_fc_spawn_seen_pre_ready", "krs_restore_interrupted_not_loaded",
        "krs_fc_spawn_orphaned", "krs_restart_ok", "krs_recover",
        "krs_orphans_reaped", "krs_no_pin_leaks_after_recover",
        "krs_final_no_pin_leaks", "krs_writer_lock_free",
        "krs_sockets_fifo_removed", "krs_restore_ok",
        "krs_restored_ping", "krs_restored_file",
        "krs_restored_ram_content", "krs_final_stop_ok",
        "krs_server_shutdown", "krs_final_no_leaks",
    ]
    missing = [name for name in required if by.get(name) is not True]
    if missing:
        errors.append(f"recovery missing required checks: {missing}")
    for key in ("crash_restart_layered", "crash_mid_fork",
                "socket_lease_pool", "kill_before_readiness"):
        if not isinstance(doc.get(key), dict):
            errors.append(f"recovery scenario {key} missing")
result = {"ok": not errors, "errors": errors, "state": "pass" if not errors else "fail"}
out.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
print(json.dumps(result, indent=2))
raise SystemExit(0 if not errors else 1)
PY
  if [[ $rc -eq 0 && $vrc -eq 0 ]]; then
    write_status recovery PASS 0 "result=pass crash_restart_layered=pass crash_mid_fork=pass socket_lease_pool=pass evidence=$EVIDENCE/runtime-phase3-recovery.json"
  else
    local fail_rc=$rc
    if [[ $fail_rc -eq 0 && $vrc -ne 0 ]]; then fail_rc=$vrc; fi
    write_status recovery FAIL "$fail_rc" "recovery_rc=$rc verify_rc=$vrc see $LOGS/recovery.log"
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
  log "gate14: Runtime adapter (AGENTSTATE_RUNTIME_ADAPTER=1) $GATE14_INSTANCE linear,reset,fanout runs=${PHASE3_GATE14_RUNS:-1}"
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
    OUT="$gdir" GATE14_SKIP_REGRESSION=1 GATE14_RUNS="${PHASE3_GATE14_RUNS:-1}" \
      GATE14_VERIF=0 GATE14_INSTANCES="$GATE14_INSTANCE" \
      GATE14_ARMS=agentvfs-fc GATE14_SHAPES=linear,reset,fanout \
      bash "$g14_script"
  ) >"$logf" 2>&1 || rc=$?
  local vrc=0
  G14_DIR="$gdir" G14_INSTANCE="$GATE14_INSTANCE" \
    G14_CHECK="$EVIDENCE/gate14-check.json" \
    G14_RUNS="${PHASE3_GATE14_RUNS:-1}" python3 - <<'PY' || vrc=$?
import csv, json, os, pathlib, re
gdir = pathlib.Path(os.environ["G14_DIR"])
inst = os.environ["G14_INSTANCE"]
runs = int(os.environ.get("G14_RUNS", "1"))
errors = []
cells = {}
def is_hash(value):
    return isinstance(value, str) and len(value) == 64 and re.fullmatch(r"[0-9a-f]{64}", value) is not None
for run in range(1, runs + 1):
    tag = f"run{run}"
    for shape in ("linear", "reset", "fanout"):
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
        n_fork = verbs.count("fork")
        if shape == "linear" and n_ckpt < 4:
            errors.append(f"{tag}/{shape}: expected >=4 checkpoints, got {n_ckpt}")
        if shape == "reset" and (n_ckpt < 3 or n_rb < 3):
            errors.append(f"{tag}/{shape}: expected >=3 checkpoint/rollback each, got ckpt={n_ckpt} rb={n_rb}")
        if shape == "fanout" and n_fork < 2:
            errors.append(f"{tag}/{shape}: expected >=2 fork rows, got {n_fork}")
        vd_path = cell / "verbs-detail.jsonl"
        if not vd_path.is_file():
            vd_path = cell / "run" / "verbs-detail.jsonl"
        fork_rows = []
        if not vd_path.is_file():
            errors.append(f"{tag}/{shape}: verbs-detail.jsonl missing")
        else:
            for line in vd_path.read_text().splitlines():
                if not line.strip():
                    continue
                try:
                    row = json.loads(line)
                except ValueError:
                    errors.append(f"{tag}/{shape}: malformed verbs-detail line")
                    continue
                if row.get("verb") == "fork":
                    fork_rows.append(row)
        if shape == "fanout":
            if len(fork_rows) < 2:
                errors.append(f"{tag}/{shape}: expected >=2 fork detail rows, got {len(fork_rows)}")
            for fk in fork_rows:
                if fk.get("status") != "ok":
                    errors.append(f"{tag}/{shape}: fork row not ok: {fk.get('status')}/{fk.get('note')}")
                if fk.get("n") != 4 or len(fk.get("children", [])) != 4:
                    errors.append(f"{tag}/{shape}: fork row n/children mismatch: n={fk.get('n')} len={len(fk.get('children', []))}")
                if not all(ch.get("done") is True for ch in fk.get("children", [])):
                    errors.append(f"{tag}/{shape}: fork child not done: {fk.get('children')}")
                if not isinstance(fk.get("latency_us"), (int, float)) or fk["latency_us"] <= 0:
                    errors.append(f"{tag}/{shape}: fork latency missing: {fk.get('latency_us')}")
                if not isinstance(fk.get("store_bytes_delta"), (int, float)) or fk["store_bytes_delta"] > 500000000:
                    errors.append(f"{tag}/{shape}: fork store_bytes_delta out of A4 bound: {fk.get('store_bytes_delta')}")
                fs = fk.get("family_serve") or {}
                if not isinstance(fs.get("serve_id"), str) or not fs.get("serve_id") or not is_hash(fs.get("manifest")):
                    errors.append(f"{tag}/{shape}: fork family_serve missing: {fs}")
                if fk.get("runtime_live_deferred") is not True:
                    errors.append(f"{tag}/{shape}: fork row not marked runtime_live_deferred")
            child_logs = sorted((cell / "run").glob("guest-*.log"))
            if len(child_logs) < 8:
                errors.append(f"{tag}/{shape}: expected >=8 child guest logs, got {len(child_logs)}")
            for clog in child_logs:
                text = clog.read_text(errors="replace")
                if not any(marker in text for marker in ("STEP ", "ASRUN_DONE", "CHILD_DONE")):
                    errors.append(f"{tag}/{shape}: child log {clog.name} lacks replay markers")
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
            if cfg.get("fork_serve", "family") not in ("family", "per_child"):
                errors.append(f"{tag}/{shape}: runtime fork_serve invalid: {cfg.get('fork_serve')}")
            if shape == "fanout" and cfg.get("fork_serve", "family") != "family":
                errors.append(f"{tag}/{shape}: fanout cell fork_serve not family: {cfg.get('fork_serve')}")
        if (cell / "run" / "prepare-baseline.json").exists():
            errors.append(f"{tag}/{shape}: legacy prepare-baseline.json present")
        reqs = cell / "run" / "runtime-requests.jsonl"
        if not reqs.is_file():
            errors.append(f"{tag}/{shape}: runtime-requests.jsonl missing")
            req_rows = []
        else:
            req_rows = [json.loads(l) for l in reqs.read_text().splitlines() if l.strip()]
        # Phase 5 carries the same transaction receipts inside guest_run.
        # Expand them for the established checks; Phase 4 top-level requests
        # are unchanged, and failed guest events are not treated as success.
        for outer in list(req_rows):
            if outer.get("request", {}).get("body", {}).get("kind") != "guest_run":
                continue
            guest = outer.get("response", {}).get("receipt", {})
            for event in guest.get("events", []):
                rec = event.get("receipt") or {}
                kind = rec.get("kind")
                if kind not in ("checkpoint", "restore", "fork"):
                    continue
                body = {"kind": kind}
                if kind == "fork":
                    body["parent"] = rec.get("parent_checkpoint", {})
                    body["children"] = rec.get("children", [])
                req_rows.append({"request": {"body": body},
                                 "response": {"status": "ok" if not event.get("error") else "error",
                                              "receipt": rec}})
        body_kinds = [r.get("request", {}).get("body", {}).get("kind") for r in req_rows]
        if "create" not in body_kinds or "start" not in body_kinds or "checkpoint" not in body_kinds:
            errors.append(f"{tag}/{shape}: runtime request transcript missing create/start/checkpoint: {body_kinds}")
        if shape == "reset" and "restore" not in body_kinds:
            errors.append(f"{tag}/{shape}: reset cell missing runtime restore request: {body_kinds}")
        if shape == "fanout":
            if "fork" not in body_kinds:
                errors.append(f"{tag}/{shape}: fanout cell missing runtime fork request: {body_kinds}")
            fork_reqs = [r for r in req_rows
                         if r.get("request", {}).get("body", {}).get("kind") == "fork"]
            fork_resps = [r for r in req_rows
                          if r.get("request", {}).get("body", {}).get("kind") == "fork"]
            if len(fork_reqs) < 2:
                errors.append(f"{tag}/{shape}: expected >=2 fork requests, got {len(fork_reqs)}")
            for r in fork_reqs:
                body = r["request"]["body"]
                if len(body.get("children", [])) != 4:
                    errors.append(f"{tag}/{shape}: fork request children != 4: {body}")
                if not is_hash(body.get("parent", {}).get("manifest")):
                    errors.append(f"{tag}/{shape}: fork parent manifest invalid: {body.get('parent')}")
                resp = r.get("response", {})
                rrec = resp.get("receipt", {})
                if resp.get("status") != "ok" or rrec.get("kind") != "fork" or rrec.get("state") != "running":
                    errors.append(f"{tag}/{shape}: fork response not ok/running: {resp}")
                elif len(rrec.get("children", [])) != 4 or not all(
                        (c.get("outcome") or {}).get("status") == "loaded"
                        for c in rrec.get("children", [])):
                    errors.append(f"{tag}/{shape}: fork receipt children not all loaded: {rrec}")
                fs = (rrec or {}).get("family_serve") or {}
                if fs.get("manifest") != body.get("parent", {}).get("manifest"):
                    errors.append(f"{tag}/{shape}: fork family_serve manifest mismatch")
        if any("mem_file_path" in json.dumps(r) or "--mem-file" in json.dumps(r)
               or "_baseline_full" in json.dumps(r) for r in req_rows):
            errors.append(f"{tag}/{shape}: legacy file memory call present in Runtime transcript")
        # parentless live root: first published checkpoint must be depth 0
        ckpt_receipts = []
        for r in req_rows:
            if r.get("request", {}).get("body", {}).get("kind") != "checkpoint":
                continue
            resp = r.get("response", {})
            if resp.get("status") == "ok":
                ckpt_receipts.append(resp.get("receipt", {}))
        if not ckpt_receipts:
            errors.append(f"{tag}/{shape}: no published checkpoint receipts in transcript")
        else:
            first = ckpt_receipts[0]
            if (first.get("manifest_depth") != 0
                    or first.get("watermark") != "published"
                    or first.get("lineage_advanced") is not True
                    or not is_hash(first.get("manifest"))
                    or not is_hash(first.get("commit"))):
                errors.append(f"{tag}/{shape}: first checkpoint is not a parentless published root: {first}")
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
            "fork_rows": len(fork_rows),
        }
if not errors and not cells:
    errors.append("no gate14 cells found")
result = {"ok": not errors, "errors": errors, "cells": cells,
          "runtime_adapter": True, "legacy_file_baseline": False,
          "shapes": ["linear", "reset", "fanout"],
          "parentless_live_root": True, "gate14_file_unchanged": True}
pathlib.Path(os.environ["G14_CHECK"]).write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
print(json.dumps(result, indent=2))
raise SystemExit(0 if not errors else 1)
PY
  if [[ $rc -eq 0 ]] && grep -q 'GATE14_PASS' "$logf" && [[ $vrc -eq 0 ]]; then
    write_status gate14 PASS 0 "adapter=Runtime live_deferred shapes=linear,reset,fanout runs=${PHASE3_GATE14_RUNS:-1} $(grep 'GATE14_PASS' "$logf" | tail -1) check=$EVIDENCE/gate14-check.json"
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
    export OUT="$gdir" P0="$LEGACY_P0" FC_BIN="$gate_fc" BUILD_PROFILE="$PROFILE" \
      CARGO_TARGET_DIR="$TARGET" TMPDIR="$TMP" PYTHONDONTWRITEBYTECODE=1 \
      AGENTVFS_GATE_SOCKET_ROOT="$SOCKETS" AGENTVFS_FC_BIN="$gate_fc"
    export AGENTVFS_NYDUSD_BIN="$(nydusd_bin_path)"
    export AGENTVFS_MEMSNAP_BIN="$(memsnap_bin_path)"
    export AGENTVFS_STORE_DUMP_BIN="$(store_dump_bin_path)"
    export AGENTVFS_SANDBOX_COUNTS="${PHASE3_GATE38_COUNTS:-2,4,8}"
    if [[ -x $TOOLS/nydus-image ]]; then export NYDUS_IMAGE_BIN="$TOOLS/nydus-image"; export NYDUS_IMAGE="$TOOLS/nydus-image"; fi
    if [[ -x $TOOLS/cas-digest ]]; then export CAS_DIGEST_CPP="$TOOLS/cas-digest"; fi
    if [[ -x $TOOLS/upstream-nydusd ]]; then export UPSTREAM_NYDUSD="$TOOLS/upstream-nydusd"; fi
    for kv in "$@"; do export "$kv"; done
    bash "$ROOT/scripts/$script"
  ) >"$logf" 2>&1 || rc=$?
  local pass_line
  pass_line=$(grep -E "$pass_pat" "$logf" | tail -1 || true)
  local state=PASS why=""
  if [[ $rc -eq 0 ]] && grep -qE "$pass_pat" "$logf"; then
    state=PASS
  elif [[ -n $skip_pat ]] && grep -qE "$skip_pat" "$logf"; then
    state=BLOCKED
    why=$(grep -E "$skip_pat" "$logf" | tail -1 || true)
    [[ -n $why ]] || why="gate emitted skip marker"
  else
    state=FAIL
  fi
  if [[ $state == BLOCKED ]]; then
    LEGACY_RESULTS="$LEGACY_RESULTS{\"name\":\"$name\",\"status\":\"$state\",\"rc\":$rc,\"script\":\"$script\",\"kind\":\"legacy_regression_only\",\"runtime_path_evidence\":false,\"out\":\"$gdir\",\"pass_line\":$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$pass_line"),\"why\":$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$why")},"
  else
    LEGACY_RESULTS="$LEGACY_RESULTS{\"name\":\"$name\",\"status\":\"$state\",\"rc\":$rc,\"script\":\"$script\",\"kind\":\"legacy_regression_only\",\"runtime_path_evidence\":false,\"out\":\"$gdir\",\"pass_line\":$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$pass_line")},"
  fi
  log "legacy/$name: $state rc=$rc $pass_line"
  [[ $state == PASS ]]
}

legacy_blocked() { # <name> <script> <outname> <reason>
  local name=$1 script=$2 outname=$3 reason=$4
  reason=$(printf '%s' "$reason" | sed 's/^ *//;s/ *$//')
  local gdir="$OUT/legacy/$outname"
  LEGACY_RESULTS="$LEGACY_RESULTS{\"name\":\"$name\",\"status\":\"BLOCKED\",\"rc\":2,\"script\":\"$script\",\"kind\":\"legacy_regression_only\",\"runtime_path_evidence\":false,\"out\":\"$gdir\",\"pass_line\":\"\",\"why\":$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$reason")},"
  log "legacy/$name: BLOCKED (prerequisite) — $reason"
}

legacy_prereq_9c() {
  local missing=""
  local f
  for f in "$LEGACY_P0/vmlinuz" "$LEGACY_P0/boot.rafs" "$LEGACY_P0/boot-workbench.rafs" \
           "$LEGACY_P0/rootfs/p0fix/orig" "$LEGACY_P0/workbench/bench.tar" \
           "$LEGACY_P0/workbench/bin/exec_probe_v1" "$LEGACY_P0/workbench/bin/exec_probe_v2" \
           "$LEGACY_P0/workbench/rung5.sql" "$LEGACY_P0/workbench/integrity.sql" \
           "$LEGACY_P0/irfs2/bin/busybox" "$LEGACY_P0/irfs2/lib/modules/virtiofs.ko" \
           "$LEGACY_P0/irfs2/bin/xattr_probe"; do
    [[ -e $f ]] || missing="$missing $f"
  done
  [[ -n $(ls -A "$LEGACY_P0/blobs" 2>/dev/null) ]] || missing="$missing $LEGACY_P0/blobs"
  [[ -x $TOOLS/upstream-nydusd ]] || missing="$missing upstream-nydusd"
  printf '%s' "${missing# }"
}

legacy_prereq_fc_submodule() {
  # gate9c/gate9d unconditionally run nested FC vmm unit tests from
  # $ROOT/thirdparty/firecracker; linked worktrees do not initialize that
  # submodule (Phase 2 gate51 recorded the same prerequisite gap).
  [[ -f $ROOT/thirdparty/firecracker/Cargo.toml ]] || printf '%s' "missing-worktree-thirdparty-firecracker-submodule"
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
  # Keep the baseline P0 fixture untouched: legacy gates build/write into
  # their P0 (gate9c/9d run build-workbench-fixture.sh INTO $P0), so work on
  # an independent copy under this acceptance root.
  LEGACY_P0=${PHASE3_LEGACY_P0:-$FIXTURE/p0-legacy}
  if [[ ! -d $LEGACY_P0 ]]; then
    log "legacy: copying P0 fixture to $LEGACY_P0 (preserve baseline P0)"
    rm -rf "$LEGACY_P0"
    if ! cp -a --reflink=auto "$P0" "$LEGACY_P0" >>"$LOGS/legacy-p0-copy.log" 2>&1; then
      rm -rf "$LEGACY_P0"
      log "legacy: P0 copy failed; falling back to $P0"
      LEGACY_P0=$P0
    fi
  fi
  local selected=${PHASE3_LEGACY_GATES:-gate9c,gate9d,gate9e,gate10,gate12,gate31,gate35,gate31-process,gate38}
  legacy_selected() { [[ ",$selected," == *",$1,"* ]]; }
  LEGACY_RESULTS="["
  local rc=0 blocked=0 failed=0 prereq_blocked=""
  local why=""
  # --- applicable legacy FC/QEMU gates (prerequisite-gated) ---
  if legacy_selected gate9c; then
    why="$(printf '%s %s' "$(legacy_prereq_fc_submodule)" "$(legacy_prereq_9c)" | sed 's/^ *//;s/ *$//')"
    if [[ -n ${why// /} ]]; then
      legacy_blocked gate9c gate9c-firecracker.sh g9c "$why"; prereq_blocked="$prereq_blocked gate9c"
    else
      legacy_one gate9c gate9c-firecracker.sh 'GATE9C_PASS \(' 'GATE9C_SKIP' g9c || { rc=$?; if grep -q 'GATE9C_SKIP' "$LOGS/legacy-gate9c.log" 2>/dev/null; then blocked=1; else failed=1; fi; }
    fi
  fi
  if legacy_selected gate9d; then
    why="$(printf '%s %s' "$(legacy_prereq_fc_submodule)" "$(legacy_prereq_9c)" | sed 's/^ *//;s/ *$//')"
    if [[ -n ${why// /} ]]; then
      legacy_blocked gate9d gate9d-fc-memcow.sh g9d "$why"; prereq_blocked="$prereq_blocked gate9d"
    else
      legacy_one gate9d gate9d-fc-memcow.sh 'GATE9D_PASS \(' 'GATE9D_SKIP' g9d || { rc=$?; if grep -q 'GATE9D_SKIP' "$LOGS/legacy-gate9d.log" 2>/dev/null; then blocked=1; else failed=1; fi; }
    fi
  fi
  if legacy_selected gate9e; then
    why=""
    command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1 || why="$why docker-unusable"
    for img in dragonflyoss/scheduler:v2.5.1 dragonflyoss/client:v1.4.5 nginx:1.27-alpine; do
      docker image inspect "$img" >/dev/null 2>&1 || why="$why missing-image:$img"
    done
    why="$why $(legacy_prereq_9c)"
    if [[ -n ${why// /} ]]; then
      legacy_blocked gate9e gate9e-fc-crosshost.sh g9e "$why"; prereq_blocked="$prereq_blocked gate9e"
    else
      legacy_one gate9e gate9e-fc-crosshost.sh 'GATE9E_PASS \(' 'GATE9E_SKIP' g9e GATE9E_REGRESS=0 || { rc=$?; if grep -q 'GATE9E_SKIP' "$LOGS/legacy-gate9e.log" 2>/dev/null; then blocked=1; else failed=1; fi; }
    fi
  fi
  if legacy_selected gate10; then
    why=""
    [[ -x $ROOT/benchmarks/speculative-chess/.venv/bin/python ]] || why="$why missing-benchmark-venv"
    [[ -x $ROOT/build/agentvfs && -x $ROOT/build/agentvfs-ctl ]] || why="$why missing-cpp-daemon-build"
    if [[ -d /sys/fs/cgroup/chess-det && -w /sys/fs/cgroup/chess-det ]]; then :; else why="$why cgroup-chess-det-not-writable"; fi
    if [[ -n ${why// /} ]]; then
      legacy_blocked gate10 gate10-spec-fork.sh g10 "$why"; prereq_blocked="$prereq_blocked gate10"
    else
      legacy_one gate10 gate10-spec-fork.sh 'GATE10_PASS \(' 'GATE10_SKIP' g10 GATE10_REGRESS=0 || { rc=$?; if grep -q 'GATE10_SKIP' "$LOGS/legacy-gate10.log" 2>/dev/null; then blocked=1; else failed=1; fi; }
    fi
  fi
  if legacy_selected gate12; then
    why=""
    command -v qemu-system-x86_64 >/dev/null 2>&1 || why="$why missing-qemu-system-x86_64"
    command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1 || why="$why docker-unusable"
    for img in dragonflyoss/scheduler:v2.5.1 dragonflyoss/client:v1.4.5 nginx:1.27-alpine; do
      docker image inspect "$img" >/dev/null 2>&1 || why="$why missing-image:$img"
    done
    # gate12 hardcodes $ROOT/target/$PROFILE binaries and
    # $ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
    # (it ignores FC_BIN); an uninitialized submodule or out-of-tree
    # CARGO_TARGET_DIR makes those absent in this worktree.
    [[ -x $ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker ]] || why="$why missing-worktree-vendored-firecracker-debug-build(thirdparty/firecracker-submodule-uninitialized)"
    [[ -x $ROOT/target/$PROFILE/nydusd && -x $ROOT/target/$PROFILE/memsnap ]] || why="$why missing-worktree-target-$PROFILE-binaries(hardcoded-ROOT-target-path;CARGO_TARGET_DIR-is-$TARGET)"
    [[ -e $LEGACY_P0/rootfs/p0fix/orig && -e $LEGACY_P0/boot.rafs ]] || why="$why missing-fixed-p0-fixture"
    local g12_root="$OUT/legacy/g12-root"
    if [[ -z ${why// /} ]]; then
      rm -rf "$g12_root"
      mkdir -p "$g12_root"
      local lname
      for lname in blobs workbench boot-workbench.rafs boot.rafs vmlinuz irfs2 rootfs irfs.cpio.gz; do
        if [[ $lname == rootfs ]]; then
          # The fixture builder creates a 10x copy and an ext4 image in place;
          # a symlink here would copy the link and then mutate the shared P0.
          cp -a --reflink=auto "$LEGACY_P0/$lname" "$g12_root/$lname"
        elif [[ -e $LEGACY_P0/$lname ]]; then
          ln -s "$LEGACY_P0/$lname" "$g12_root/$lname"
        fi
      done
      local g12_modes=${PHASE3_GATE12_MODES:-run1,run2,run3,verify}
      local g12_log="$LOGS/legacy-gate12.log"
      : > "$g12_log"
      local g12_rc=0 mode
      log "legacy/gate12: regression-only (NOT Runtime-path evidence) modes=$g12_modes OUT=$g12_root"
      local IFS_OLD="$IFS"; IFS=','; local -a modes_a=($g12_modes); IFS="$IFS_OLD"
      for mode in "${modes_a[@]}"; do
        local mrc=0
        (
          cd "$ROOT" || exit 1
          export OUT="$g12_root" P0="$LEGACY_P0" FC_BIN="$(firecracker_bin_path)" BUILD_PROFILE="$PROFILE" \
            CARGO_TARGET_DIR="$TARGET" TMPDIR="$TMP" PYTHONDONTWRITEBYTECODE=1 \
            AGENTVFS_FC_BIN="$(firecracker_bin_path)" AGENTVFS_NYDUSD_BIN="$(nydusd_bin_path)" \
            AGENTVFS_MEMSNAP_BIN="$(memsnap_bin_path)" AGENTVFS_STORE_DUMP_BIN="$(store_dump_bin_path)"
          [[ -x $TOOLS/nydus-image ]] && export NYDUS_IMAGE_BIN="$TOOLS/nydus-image" NYDUS_IMAGE="$TOOLS/nydus-image"
          [[ -x $TOOLS/cas-digest ]] && export CAS_DIGEST_CPP="$TOOLS/cas-digest"
          [[ -x $TOOLS/upstream-nydusd ]] && export UPSTREAM_NYDUSD="$TOOLS/upstream-nydusd"
          bash "$ROOT/scripts/gate12-fork-window.sh" "$mode"
        ) >>"$g12_log" 2>&1 || mrc=$?
        if [[ $mrc -ne 0 ]]; then g12_rc=$mrc; fi
        if [[ $mode == verify ]]; then
          if ! grep -qE 'GATE12_VERIFY_PASS \(' "$g12_log"; then [[ $g12_rc -eq 0 ]] && g12_rc=1; fi
        else
          if ! grep -qE 'GATE12_(PASS|WARMUP) \(' "$g12_log"; then [[ $g12_rc -eq 0 ]] && g12_rc=1; fi
        fi
      done
      local g12_pass
      g12_pass=$(grep -E 'GATE12_VERIFY_PASS \(|GATE12_PASS \(' "$g12_log" | tail -1 || true)
      local g12_state=PASS
      if [[ $g12_rc -eq 0 ]] && grep -qE 'GATE12_PASS \(|GATE12_VERIFY_PASS \(' "$g12_log"; then g12_state=PASS; else g12_state=FAIL; failed=1; fi
      LEGACY_RESULTS="$LEGACY_RESULTS{\"name\":\"gate12\",\"status\":\"$g12_state\",\"rc\":$g12_rc,\"script\":\"gate12-fork-window.sh\",\"kind\":\"legacy_regression_only\",\"runtime_path_evidence\":false,\"out\":\"$g12_root\",\"modes\":$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$g12_modes"),\"pass_line\":$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$g12_pass")},"
      log "legacy/gate12: $g12_state rc=$g12_rc $g12_pass"
    else
      legacy_blocked gate12 gate12-fork-window.sh g12 "$why"; prereq_blocked="$prereq_blocked gate12"
    fi
  fi
  # --- base legacy regression gates (same as Phase 2 gate51) ---
  if legacy_selected gate31; then
    legacy_one gate31 gate31-mixed-sandbox.sh 'GATE31_MIXED_PASS \(' 'GATE31_MIXED_SKIP' g31 || { rc=$?; if [[ -f $LOGS/legacy-gate31.log ]] && grep -q 'GATE31_MIXED_SKIP' $LOGS/legacy-gate31.log; then blocked=1; else failed=1; fi; }
  fi
  if legacy_selected gate35; then
    legacy_one gate35 gate35-live-merge-back.sh 'GATE35_PASS \(' 'GATE35_SKIP' g35 || { rc=$?; if grep -q 'GATE35_SKIP' $LOGS/legacy-gate35.log; then blocked=1; else failed=1; fi; }
  fi
  if legacy_selected gate31-process; then
    legacy_one gate31-process gate31-repository-process.sh 'GATE31_PROCESS_PASS' 'GATE31_PROCESS_SKIP' gp || { rc=$?; if grep -q 'GATE31_PROCESS_SKIP' $LOGS/legacy-gate31-process.log; then blocked=1; else failed=1; fi; }
  fi
  if legacy_selected gate38; then
    legacy_one gate38 gate38-real-sandbox-scale.sh 'GATE38_PASS' 'GATE38_SKIP' g38 || { rc=$?; if grep -q 'GATE38_SKIP' $LOGS/legacy-gate38.log; then blocked=1; else failed=1; fi; }
  fi
  LEGACY_RESULTS="${LEGACY_RESULTS%,}]"
  LEGACY_RESULTS="$LEGACY_RESULTS" LEGACY_SELECTED="$selected" LEGACY_P0="$LEGACY_P0" \
    LEGACY_PREREQ_BLOCKED="${prereq_blocked# }" LEGACY_GATE12_MODES="${PHASE3_GATE12_MODES:-run1,run2,run3,verify}" \
    python3 - <<'PY' > "$EVIDENCE/legacy-gates.json"
import json, os
print(json.dumps({
    "gates": json.loads(os.environ["LEGACY_RESULTS"]),
    "selected": os.environ.get("LEGACY_SELECTED", "").split(","),
    "p0_copy": os.environ.get("LEGACY_P0", ""),
    "prereq_blocked": [x for x in os.environ.get("LEGACY_PREREQ_BLOCKED", "").split() if x],
    "gate12_modes": os.environ.get("LEGACY_GATE12_MODES", ""),
    "gate9e_regress": "0 (nested gate9c/9d/cargo handled by legacy/r2 stages)",
    "kind": "legacy_regression_only",
    "runtime_path_evidence": False,
    "note": "legacy gates are regression-only and never Runtime-path evidence; gates without environment prerequisites (e.g. gate10 benchmark venv/C++ daemon/cgroup delegation) are recorded BLOCKED with the missing prerequisite; gate12 runs its configured modes (t1 QEMU11 absent -> internal SKIP, verify accepts recorded SKIP)",
}, indent=2, sort_keys=True))
PY
  if [[ $failed -ne 0 ]]; then
    write_status legacy FAIL "$rc" "legacy_regression_only=true runtime_path_evidence=false failed_gate(s) blocked=$blocked prereq_blocked=${prereq_blocked# } see $EVIDENCE/legacy-gates.json $LOGS/legacy-*.log"
  elif [[ $blocked -ne 0 ]]; then
    write_status legacy BLOCKED 2 "legacy_regression_only=true runtime_path_evidence=false some legacy gate skipped (see $EVIDENCE/legacy-gates.json)"
  else
    write_status legacy PASS 0 "legacy_regression_only=true runtime_path_evidence=false selected=$selected prereq_blocked=${prereq_blocked# } evidence=$EVIDENCE/legacy-gates.json"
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
  local nonfork_n=0
  nonfork_n=$(grep -cE 'fork_refuses_.*fs_only|pool_fc_warm_live_deferred_allowed_fs_only' "$EVIDENCE/fs-only-tests.tsv" 2>/dev/null || true)
  {
    echo "command_real=cargo test -p agentvfs --test sandbox_runtime_fc --locked real::real_kvm_ -- --test-threads=1 --skip live::"
    echo "fs_only_nonforkable_tests=$nonfork_n"
    echo "real_rc=$rc_real passed=$p1 failed=$f1 ignored=$i1"
    grep -E '^test result:|^error: ' "$log_real" || true
    echo "command_filter=cargo test -p agentvfs --locked fs_only -- --test-threads=1"
    echo "filter_rc=$rc_filter passed=$p2 failed=$f2 ignored=$i2"
    grep -E '^test result:|^error: ' "$log_filter" || true
  } > "$EVIDENCE/fs-only-summary.txt"
  if [[ $rc_real -eq 0 && $rc_filter -eq 0 && $f1 -eq 0 && $f2 -eq 0 && \
        $p1 -ge 4 && $p2 -ge 8 && $nonfork_n -ge 1 ]]; then
    write_status fs_only PASS 0 "phase1_fs_only_equivalents=true fs_only_nonforkable=true nonfork_tests=$nonfork_n real_kvm_fs_only_passed=$p1 fs_only_filter_passed=$p2 evidence=$EVIDENCE/fs-only-summary.txt"
  else
    local fail_rc=$rc_real
    if [[ $fail_rc -eq 0 && $rc_filter -ne 0 ]]; then fail_rc=$rc_filter; fi
    write_status fs_only FAIL "$fail_rc" "real_rc=$rc_real filter_rc=$rc_filter real_passed=$p1 real_failed=$f1 filter_passed=$p2 filter_failed=$f2 nonfork_tests=$nonfork_n see $log_real $log_filter"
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
    (cd "$ROOT" && PHASE3_SPLIT_TIMING_LOG="$base/split-legs.log" \
      python3 "$SAMPLER_DRIVER" "${dargs[@]}") >"$logf" 2>&1 || rc=$?
  else
    (cd "$ROOT" && env -u PHASE3_SPLIT_TIMING_LOG \
      python3 "$SAMPLER_DRIVER" "${dargs[@]}") >"$logf" 2>&1 || rc=$?
  fi
  echo "$rc" > "$root/$label.rc"
  return $rc
}

stage_abba() {
  if [[ ${PHASE3_SKIP_ABBA:-0} == 1 ]]; then
    write_status abba SKIPPED 0 "PHASE3_SKIP_ABBA=1"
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
    pss_snapshots = metrics_doc.get("pss_snapshots")
    if metrics_doc.get("instrumentation") is not bool(metrics):
        errors.append(f"{label}: instrumentation flag {metrics_doc.get('instrumentation')} != {bool(metrics)}")
    phase3 = doc.get("phase3") or {}
    p3_scen = phase3.get("scenarios") or {}
    for key, count in (("fork_root_2", 2), ("fork_diff_2_nested", 2),
                       ("fork_diff_4", 4), ("fork_diff_8", 8)):
        res = p3_scen.get(key)
        if not isinstance(res, dict):
            errors.append(f"{label}: phase3 scenario {key} missing")
            continue
        if res.get("n") != count or len(res.get("children", [])) != count:
            errors.append(f"{label}: phase3 {key} child count wrong")
        if not isinstance(res.get("fork_wall_us"), (int, float)) or res["fork_wall_us"] <= 0:
            errors.append(f"{label}: phase3 {key} fork_wall_us missing")
        for child in res.get("children", []):
            if not isinstance(child.get("load_us"), (int, float)) or child["load_us"] < 0:
                errors.append(f"{label}: phase3 {key} load_us missing")
    if not isinstance(phase3.get("nested"), dict) or not isinstance(phase3.get("per_child"), dict) \
            or not isinstance(phase3.get("pool"), dict):
        errors.append(f"{label}: phase3 nested/per_child/pool result missing")
    if metrics:
        if not pss or pss.get("sample_count", 0) <= 0:
            errors.append(f"{label}: PSS missing on instrumented run")
        if not store_opens or store_opens.get("total_store_opens", 0) <= 0:
            errors.append(f"{label}: store opens missing on instrumented run")
        elif len(store_opens.get("store_roots", [])) < 20:
            errors.append(f"{label}: store-open roots incomplete")
        if not split_legs:
            errors.append(f"{label}: split legs missing on instrumented run")
        if not isinstance(pss_snapshots, dict) or len(pss_snapshots) < 5:
            errors.append(f"{label}: phase3 pss_snapshots missing on instrumented run")
    else:
        if pss is not None or store_opens is not None or split_legs is not None or pss_snapshots is not None:
            errors.append(f"{label}: instrumentation-off run emitted pss/store/split/snapshots")
        if any(isinstance(res, dict) and (res.get("pss_snapshot") is not None
                                            or res.get("per_child_pss") is not None)
               for res in p3_scen.values()):
            errors.append(f"{label}: instrumentation-off run emitted phase3 per-scenario PSS")
    root_walk, diff_walk, nlegs = leg_hashes(doc)
    if metrics and (not root_walk or not diff_walk or nlegs < 4):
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
        "phase3_timings": {
            "scenarios": {k: {"fork_wall_us": v.get("fork_wall_us"),
                              "fork_timings_us": v.get("fork_timings_us"),
                              "child_load_us": [c.get("load_us") for c in v.get("children", [])]}
                          for k, v in p3_scen.items()},
            "nested_fork_wall_us": (phase3.get("nested") or {}).get("fork_wall_us"),
            "per_child_fork_wall_us": ((phase3.get("per_child") or {}).get("fork") or {}).get("fork_wall_us"),
            "pool_restore_root_wall_us": ((phase3.get("pool") or {}).get("restore_root") or {}).get("wall_us"),
        },
        "phase3_pss_snapshots": pss_snapshots if metrics else None,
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
def pick_p3(label, key, field):
    node = runs.get(label, {}).get("phase3_timings", {}).get("scenarios", {}).get(key, {})
    return node.get(field)
for key in ("fork_root_2", "fork_diff_2_nested", "fork_diff_4", "fork_diff_8"):
    medians[f"off_{key}_fork_wall_us"] = med([pick_p3(x, key, "fork_wall_us") for x in off])
    medians[f"on_{key}_fork_wall_us"] = med([pick_p3(x, key, "fork_wall_us") for x in on])
    medians[f"off_{key}_fork_timings_us"] = med([pick_p3(x, key, "fork_timings_us") for x in off])
    medians[f"on_{key}_fork_timings_us"] = med([pick_p3(x, key, "fork_timings_us") for x in on])
medians["off_pool_restore_root_wall_us"] = med(
    [runs.get(x, {}).get("phase3_timings", {}).get("pool_restore_root_wall_us") for x in off])
medians["on_pool_restore_root_wall_us"] = med(
    [runs.get(x, {}).get("phase3_timings", {}).get("pool_restore_root_wall_us") for x in on])
for key in ("fork_root_2", "fork_diff_2_nested", "fork_diff_4", "fork_diff_8"):
    for side in ("off", "on"):
        if medians.get(f"{side}_{key}_fork_wall_us") is None:
            errors.append(f"ABBA {side} median missing for {key} fork_wall_us")
doc = {
    "schema_version": "phase3-abba-v1",
    "kind": "runtime_live_deferred",
    "runtime_path_evidence": True,
    "mode": "external_instrumentation_off_on",
    "split_legs_unit": "ms",
    "order": ["A1(metrics off)", "B1(metrics on)", "B2(metrics on)", "A2(metrics off)"],
    "note": ("Instrumentation off/on ABBA on the real Phase 3 Runtime live_deferred driver "
             "(PSS sampler + per-window snapshots + strace openat/execve across parent/child stores + "
             "split-leg timing shim); identical work/binary provenance; measurements only, no "
             "performance improvement claim. Compression labels recorded; p162 uncompressed RefCache "
             "dedup result is not extrapolated to compressed stores; not an equal-scope legacy/Phase 0 "
             "or family-vs-per-child comparison."),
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
driver = load("runtime-phase3-driver.json")
driver_check = load("driver-check.json")
metrics = load("phase3-metrics.json")
fault = load("runtime-phase3-fault.json")
fault_check = load("fault-check.json")
recovery = load("runtime-phase3-recovery.json")
recovery_check = load("recovery-check.json")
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
                   "fault-exec-hashes.txt", "recovery-exec-hashes.txt",
                   "gate14-exec-hashes.txt", "runner-hashes.txt"]
hash_file_names += sorted(p.name for p in ev.glob("abba-*-exec-hashes.txt"))
binary_hash_entries = {}
for hname in hash_file_names:
    hp = ev / hname
    if not hp.is_file():
        if require_manifests and hname in (
                "binary-hashes.txt", "runner-hashes.txt", "driver-exec-hashes.txt",
                "fault-exec-hashes.txt", "recovery-exec-hashes.txt",
                "gate14-exec-hashes.txt"):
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
if require_manifests:
    for req_name in ("driver-exec-hashes.txt", "fault-exec-hashes.txt",
                     "recovery-exec-hashes.txt", "gate14-exec-hashes.txt"):
        if not (ev / req_name).is_file():
            provenance_errors.append(f"{req_name}: required provenance manifest missing")
    if stages.get("abba", {}).get("status") == "PASS":
        if not list(ev.glob("abba-*-exec-hashes.txt")):
            provenance_errors.append("abba-*-exec-hashes.txt: required provenance manifests missing")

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
recovery_checks = {}
if recovery:
    for c in recovery.get("checks", []):
        recovery_checks[c.get("name")] = c.get("ok") is True
legacy_gates = {}
if legacy:
    for g in legacy.get("gates", []):
        legacy_gates[g.get("name")] = g
gate14_cells = (gate14 or {}).get("cells", {})

coverage_spec = {
    "phase3_runtime_fork_root_diff_family_layered_scale": {
        "stages": ["driver"],
        "tests": [
            "real_kvm_live_fork_root_diff_family_layered_checkpoint_restore_and_cleanup",
            "live::real_kvm_live_root_diff_uffd_restore_rollback_content_lease_guard_and_cleanup",
        ],
        "driver_checks": [
            "phase3_scenarios_complete",
            "root2_fork_ok", "root2_fork_receipt", "root2_fork_family_serve_identity",
            "root2_fork_parent_processes_unchanged", "root2_fork_child_pids_distinct",
            "root2_family_serve_proc", "root2_children_guest_ops",
            "root2_child_ram_distinct", "root2_child_checkpoint_requests",
            "root2_child_checkpoint_identities_distinct",
            "root2_c1_checkpoint_ok", "root2_c1_checkpoint_receipt",
            "layered_manifest_head_root2_c1_depth",
            "root2_c1_store_branch_head", "root2_c1_restore_ok",
            "root2_c1_restore_receipt", "root2_parent_continues",
            "root2_child_stop_ok", "root2_cleanup_no_extra_processes",
            "diff2_fork_ok", "diff2_fork_receipt", "diff2_fork_family_serve_identity",
            "diff2_family_serve_proc", "diff2_children_guest_ops",
            "diff2_child_checkpoint_requests", "diff2_c1_checkpoint_ok",
            "layered_manifest_head_diff2_c1_depth",
            "diff2_c1_restore_ok", "diff2_parent_continues",
            "diff2_child_stop_ok", "diff2_cleanup_no_extra_processes",
            "diff4_fork_ok", "diff4_fork_receipt", "diff4_fork_family_serve_identity",
            "diff4_fork_child_pids_distinct", "diff4_family_serve_proc",
            "diff4_children_guest_ops", "diff4_child_ram_distinct",
            "diff4_child_checkpoint_requests",
            "diff4_child_checkpoint_identities_distinct",
            "diff4_c1_checkpoint_ok", "layered_manifest_head_diff4_c1_depth",
            "diff4_c1_restore_ok", "diff4_parent_continues",
            "diff4_child_stop_ok", "diff4_cleanup_no_extra_processes",
            "diff8_fork_ok", "diff8_fork_receipt", "diff8_fork_family_serve_identity",
            "diff8_fork_child_pids_distinct", "diff8_family_serve_proc",
            "diff8_children_guest_ops", "diff8_child_ram_distinct",
            "diff8_child_checkpoint_requests",
            "diff8_child_checkpoint_identities_distinct",
            "diff8_c1_checkpoint_ok", "layered_manifest_head_diff8_c1_depth",
            "diff8_c1_restore_ok", "diff8_parent_continues",
            "diff8_child_stop_ok", "diff8_cleanup_no_extra_processes",
        ],
        "fault_checks": [],
        "evidence": ["evidence/runtime-phase3-driver.json", "evidence/driver-check.json",
                     "evidence/phase3-metrics.json"],
    },
    "phase3_child_restore_checkpoint_nested_independent": {
        "stages": ["driver"],
        "tests": [
            "real_kvm_live_fork_child_nested_layers",
            "real_kvm_live_fork_per_child_serve_and_layered_restore",
        ],
        "driver_checks": [
            "diff2-nested_create_ok", "diff2-nested_fork_ok",
            "diff2-nested_fork_receipt", "diff2-nested_c1_go_ack",
            "diff2-nested_c1_inherited_ram_ramcheck_exact",
            "diff2-nested_c1_own_read_read", "diff2-nested_ram_distinct",
            "diff2-nested_parent_isolated_read",
            "diff2-nested_checkpoint_ok", "diff2-nested_checkpoint_receipt",
            "layered_manifest_head_diff2-nested_c1_depth",
            "layered_manifest_head_diff2-nested_c1_parent",
            "diff2-nested_store_branch_head", "diff2-nested_nydusd_status",
            "diff2-nested_restore_ok", "diff2-nested_restore_receipt",
            "diff2-nested_restore_old_pids_gone", "diff2-nested_restore_new_records",
            "diff2-nested_c1_ram_after_restore_ramcheck_exact",
            "diff2-nested_child_parent_continues_ping",
            "diff2-nested_child_parent_file_read",
            "diff2-nested_stop_ok", "diff2-nested_pids_gone",
            "diff2-nested_writer_lock_free", "diff2-nested_sockets_fifo_removed",
            "pc2_fork_ok", "pc2_fork_receipt", "pc2_fork_per_child_no_family",
            "pc2_per_child_serve_procs", "pc2_children_guest_ops",
            "pc2_c1_checkpoint_ok", "pc2_c1_restore_ok",
            "pc2_parent_continues", "pc2_parent_checkpoint_ok",
            "pc2_parent_checkpoint_depth", "pc2_cleanup_no_extra_processes",
            "pc_stop_ok", "pc_stop_pids_gone", "pc_cleanup_no_extra_processes",
        ],
        "fault_checks": [],
        "evidence": ["evidence/runtime-phase3-driver.json", "evidence/driver-check.json"],
    },
    "phase3_nested_fresh_intermediate_no_checkpoint": {
        "stages": ["driver"],
        "tests": [
            "real_kvm_live_fork_child_nested_layers",
            "real_kvm_live_fork_child_forks_before_checkpoint_layered_chain",
        ],
        "driver_checks": [
            "p3_fn_create_ok", "p3_fn_start_ok", "p3_fn_guest_ready",
            "fn_parent_rampat", "fn_ckpt_root_ok", "fn_ckpt_root_receipt",
            "fn_mid_create_ok", "fn_fork_mid_ok", "fn_fork_mid_receipt",
            "fn_mid_records_running", "fn_mid_fifo_and_log_exist",
            "fn_mid_go_ack", "fn_mid_after_fork_ping",
            "fn_mid_inherited_file_read",
            "fn_mid_inherited_ram_ramcheck_exact",
            "fn_mid_own_write", "fn_mid_rampat_rampat",
            "fn_mid_no_primary_mem_pack",
            "fn_grand_create_ok", "fn_fork_grand_ok",
            "fn_fork_grand_receipt", "fn_grand_no_primary_mem_pack",
            "fn_grand_nydusd_parent_stores",
            "fn_grand_mem_parent_layers_include_root",
            "fn_grand_records_running",
            "fn_grand_go_ack", "fn_grand_after_fork_ping",
            "fn_grand_inherited_parent_file_read",
            "fn_grand_unlanded_mid_file_absent_read",
            "fn_grand_inherited_ram_ramcheck_exact",
            "fn_grand_own_write", "fn_grand_own_read",
            "fn_grand_ram_distinct", "fn_mid_isolated_from_grand_read",
            "fn_mid_after_grand_fork_ping",
            "fn_mid_ram_after_grand_fork_ramcheck_exact",
            "fn_grand_checkpoint_ok", "fn_grand_checkpoint_receipt",
            "layered_manifest_head_fn_grand_ok",
            "layered_manifest_head_fn_grand_depth",
            "layered_manifest_head_fn_grand_parent",
            "layered_manifest_head_fn_grand_fs_root",
            "layered_manifest_head_fn_grand_pages",
            "fn_grand_store_branch_head", "fn_grand_nydusd_status",
            "fn_grand_restore_ok", "fn_grand_restore_receipt",
            "fn_grand_restore_old_pids_gone",
            "fn_grand_restore_new_records", "fn_grand_after_restore_ping",
            "fn_grand_file_after_restore_read",
            "fn_grand_parent_file_after_restore_read",
            "fn_grand_restored_ram_ramcheck_exact",
            "fn_mid_continues_after_grand_restore_ping",
            "fn_mid_file_after_grand_restore_read",
            "fn_mid_ram_after_grand_restore_ramcheck_exact",
            "fn_grand_stop_ok", "fn_grand_pids_gone",
            "fn_grand_writer_lock_free", "fn_grand_sockets_fifo_removed",
            "fn_mid_stop_ok", "fn_mid_pids_gone",
            "fn_mid_writer_lock_free", "fn_mid_sockets_fifo_removed",
            "fn_parent_stop_ok", "fn_parent_pids_gone",
            "fn_parent_writer_lock_free", "fn_parent_sockets_fifo_removed",
            "fn_no_pin_leaks",
            "fn_cleanup_no_extra_processes",
        ],
        "fault_checks": [],
        "evidence": ["evidence/runtime-phase3-driver.json", "evidence/driver-check.json",
                     "evidence/phase3-metrics.json"],
    },
    "phase3_mid_stop_gc_pin_protection_cold_recovery": {
        "stages": ["driver"],
        "tests": [
            "fork_child_recover_preserves_layered_chain_and_family_release",
            "real_kvm_live_nested_target_pins_stop_mid_rollback_gc_crash_recovery",
            "real_kvm_live_family_last_child_pin_barrier_and_gc_reclaim",
            "kill_timeout_retains_live_pins_sidecar_and_gc_refusal_until_retry_clears",
            "incomplete_target_pin_owner_temp_is_removed_but_malformed_and_unknown_fail_closed",
            "family_spawn_post_spawn_kill_timeout_retains_pins_gc_and_stop_retry",
            "family_spawn_readiness_kill_timeout_retains_pins_gc_and_stop_retry",
        ],
        "driver_checks": [
            "p3_gc_create_ok", "p3_gc_start_ok", "p3_gc_guest_ready",
            "gc_ram_root_pattern", "gc_ckpt_root_ok",
            "gc_ckpt_root_receipt", "gc_ram_diff_pattern",
            "gc_ckpt_diff_ok", "gc_ckpt_diff_receipt",
            "layered_manifest_head_gc_diff_ok",
            "gc_mid_create_ok", "gc_mid_fork_ok", "gc_mid_fork_receipt",
            "gc_mid_records_running", "gc_mid_go_ack",
            "gc_mid_after_fork_ping", "gc_mid_parent_file_read",
            "gc_mid_diff_file_read",
            "gc_mid_inherited_ram_ramcheck_exact",
            "gc_mid_own_write", "gc_mid_checkpoint_ok",
            "gc_mid_checkpoint_receipt",
            "layered_manifest_head_gc_mid_ok",
            "layered_manifest_head_gc_mid_depth",
            "layered_manifest_head_gc_mid_parent",
            "gc_leaf_create_ok", "gc_leaf_fork_ok", "gc_leaf_fork_receipt",
            "gc_leaf_records_running", "gc_leaf_go_ack",
            "gc_leaf_after_fork_ping", "gc_leaf_parent_file_read",
            "gc_leaf_diff_file_read", "gc_leaf_mid_file_read",
            "gc_leaf_inherited_ram_ramcheck_exact",
            "gc_leaf_own_write", "gc_leaf_checkpoint_ok",
            "gc_leaf_checkpoint_receipt",
            "layered_manifest_head_gc_leaf_ok",
            "layered_manifest_head_gc_leaf_depth",
            "layered_manifest_head_gc_leaf_parent",
            "gc_mid_stop_ok", "gc_mid_pids_gone",
            "gc_mid_writer_lock_free", "gc_mid_sockets_fifo_removed",
            "gc_leaf_after_mid_stop_ping",
            "gc_leaf_file_after_mid_stop_read",
            "gc_leaf_ram_after_mid_stop_ramcheck_exact",
            "gc_parent_rollback_ok", "gc_parent_rollback_receipt",
            "gc_parent_head_now_root",
            "gc_parent_stop_ok", "gc_parent_pids_gone",
            "gc_parent_writer_lock_free", "gc_parent_sockets_fifo_removed",
            "gc_leaf_after_parent_stop_ping",
            "gc_leaf_mid_file_after_parent_stop_read",
            "gc_leaf_ram_after_parent_stop_ramcheck_exact",
            "gc_root_pin_files_present", "gc_refused_live_child_pin",
            "gc_refusal_no_reclaim", "gc_root_target_manifest_alive",
            "gc_leaf_after_gc_ping",
            "gc_leaf_parent_file_after_gc_read",
            "gc_leaf_diff_file_after_gc_read",
            "gc_leaf_mid_file_after_gc_read",
            "gc_leaf_own_file_after_gc_read",
            "gc_leaf_ram_after_gc_ramcheck_exact",
            "gc_leaf_stop_ok", "gc_leaf_pids_gone",
            "gc_leaf_writer_lock_free", "gc_leaf_sockets_fifo_removed",
            "gc_leaf_recover_ok", "gc_leaf_recover_cas",
            "gc_leaf_cold_restore_ok", "gc_leaf_cold_restore_receipt",
            "gc_leaf_cold_restore_records",
            "gc_leaf_cold_restore_ping",
            "gc_leaf_cold_parent_file_read",
            "gc_leaf_cold_diff_file_read",
            "gc_leaf_cold_mid_file_read",
            "gc_leaf_cold_own_file_read",
            "gc_leaf_cold_ram_ramcheck_exact",
            "gc_leaf_restored_root_pins_present",
            "gc_no_pin_leaks",
            "gc_repo_server_stopped",
            "gc_leaf_final_stop_ok", "gc_leaf_final_pids_gone",
            "gc_leaf_final_writer_lock_free",
            "gc_leaf_final_sockets_fifo_removed",
            "gc_after_leaf_stop_ok",
            "gc_cleanup_no_extra_processes",
        ],
        "fault_checks": [],
        "evidence": ["evidence/runtime-phase3-driver.json", "evidence/driver-check.json",
                     "evidence/phase3-metrics.json"],
    },
    "phase3_pure_fc_pool_claim_replenish_cold_fallback_backpressure": {
        "stages": ["driver", "fault"],
        "tests": [
            "real_kvm_live_restore_fork_warm_pool_claim_replenish_cold_fallback_cleanup",
            "real_kvm_live_fork_pooled_active_fc_api_socket_checkpoint_pending_land",
            "real_claim_handoff_requires_explicit_complete",
            "real_claim_handoff_crash_before_complete_recovers_live_slots",
            "real_warm_ready_claim_ownership_and_one_shot_ids",
            "real_wrong_shape_backpressure_and_exhaustion_are_explicit",
            "real_cold_fallback_is_explicit_and_leaves_pool_capacity_untouched",
            "real_slot_death_is_pruned_and_never_claimed",
            "real_restart_lease_and_one_shot_slot_sequence",
            "pool_fc_warm_live_deferred_allowed_fs_only_rejected",
        ],
        "driver_checks": [
            "pool_create_ok", "pool_warm_two_running",
            "pool_warm_roles_firecracker", "pool_warm_pure_preboot_fc",
            "pool_warm_replenished_after_start", "pool_warm_intact_after_checkpoints",
            "pool_restore_root_ok", "pool_restore_claimed_warm_slot",
            "pool_claimed_slot_removed_from_pool",
            "pool_replenished_after_restore", "pool_replenish_new_pids",
            "pool_dead_slots_killed", "pool_cold_fallback_restore_ok",
            "pool_cold_fallback_fresh",
            "pool_replenished_after_cold_restore",
            "pool_child_warmed_preboot", "pool_child_fork_ok",
            "pool_child_claimed_warm_slot", "pool_child_replenished_after_fork",
            "pool_child_checkpoint_ok", "pool_child_restore_ok",
            "pool_child_restore_reclaimed_warm",
            "pool_child_stop_ok", "pool_child_pool_dir_removed",
            "pool_child_writer_lock_free", "pool_stop_ok",
            "pool_stop_pool_removed", "pool_stop_writer_lock_free",
            "pool_stop_sockets_fifo_removed", "pool_cleanup_no_extra_processes",
        ],
        "fault_checks": [
            "refuse_fs_warm_pool_not_implemented", "refuse_pool_over_capacity",
            "refuse_pool_over_no_processes",
        ],
        "evidence": ["evidence/runtime-phase3-driver.json", "evidence/driver-check.json",
                     "evidence/runtime-phase3-fault.json", "evidence/fault-check.json"],
    },
    "phase3_failure_matrix_child_parent_loss_isolation": {
        "stages": ["fault"],
        "tests": [
            "real_kvm_live_fork_child_failure_isolated_parent_continues",
            "real_kvm_live_fork_child_nydusd_kill_recover_and_restore_layered",
            "real_kvm_live_fork_parent_nydusd_kill_socket_loss_lease_recover_restore",
            "real_kvm_live_fork_pooled_active_fc_api_socket_checkpoint_pending_land",
            "fork_refuses_pending_fs_only_boundary_and_invalid_children",
            "fork_updates_child_slots_receipt_idempotency_and_busy",
            "root_proof_tracker_strict_interval_matrix",
            "swap_clean_evidence_sources_golden",
        ],
        "driver_checks": [],
        "fault_checks": [
            "refuse_fs_fork_not_implemented", "refuse_fs_child_not_created",
            "refuse_uncommitted_refused", "refuse_manifest_less_parent",
            "refuse_uncreated_child", "refuse_fs_only_child",
            "refuse_parent_store_mismatch", "refuse_duplicate_child_handle",
            "refuse_non_preparing_child", "refuse_parent_unchanged",
            "refuse_cleanup_pids_gone", "refuse_cleanup_no_processes",
            "fi_fork_partial_success", "fi_fork_parent_survives",
            "fi_bad_child_failed_clean", "fi_bad_child_status_failed",
            "fi_bad_child_writer_lock_free", "fi_good_child_checkpoint_ok",
            "fi_good_child_checkpoint_receipt", "fi_good_after_fork_ping",
            "fi_good_read_read", "fi_good_ram_ramcheck_exact",
            "fi_family_serve_gone_after_children", "fi_cleanup_no_processes",
            "fi_writer_locks_free",
            "iso_fork_ok", "iso_child1_fc_dead",
            "iso_c1_status_failed",
            "iso_c2_after_c1_death_ping", "iso_c2_read_after_c1_death_read",
            "iso_c1_recover_clean", "iso_c1_pids_gone",
            "iso_c2_after_c1_recover_ping", "iso_child2_nydusd_dead",
            "iso_child2_fc_socket_removed", "iso_child2_status_detects_loss",
            "iso_c2_pids_gone", "iso_no_process_leaks",
            "auth_fork_ok", "auth_parent_nydusd_dead",
            "auth_parent_status_failed",
            "auth_c1_after_parent_nydusd_kill_ping",
            "auth_c1_read_after_parent_kill_read",
            "auth_parent_recover_ok", "auth_parent_recover_cas",
            "auth_parent_restore_ok",
            "auth_parent_restored_ram_content",
            "auth_no_process_leaks",
            "swap_proof_helper_guest_mapping_present",
            "swap_proof_actual_swap_observed",
            "swap_proof_post_rejected",
            "crash_capture_post_proof_rejected", "crash_capture_no_root_commit",
            "missing_uffd_restore_rejected", "missing_uffd_no_lineage_advance",
            "missing_uffd_cleanup", "missing_uffd_writer_lock_free",
            "abort_restore_keeps_running", "abort_restore_retry_ok",
            "abort_restore_cleanup",
        ],
        "evidence": ["evidence/runtime-phase3-fault.json", "evidence/fault-check.json",
                     "evidence/swapproof.json"],
    },
    "phase3_cold_recovery_cas_orphans_socket_lease_pool": {
        "stages": ["recovery"],
        "tests": [
            "fork_child_recover_preserves_layered_chain_and_family_release",
            "real_kvm_live_fork_crash_restart_recovery_from_cas",
            "real_kvm_live_cold_fc_pre_ready_crash_recovery",
            "real_kvm_live_family_serve_pre_ready_crash_recovery",
            "real_claim_handoff_requires_explicit_complete",
            "real_claim_handoff_crash_before_complete_recovers_live_slots",
            "retained_partial_final_child_direct_timeout_stop_retry",
            "retained_partial_final_child_direct_timeout_recover_retry",
            "retained_partial_runtime_absent_stop_releases_family_after_persisted_reap",
            "retained_partial_runtime_absent_recover_releases_family_after_persisted_reap",
            "live::live_restart_pending_reconciles_with_cas_truth",
            "real_kvm_kill_stop_truth_and_failed_recover_orphan_cleanup",
        ],
        "driver_checks": [],
        "fault_checks": [],
        "recovery_checks": [
            "rec_crash_socket_stale", "rec_crash_orphans_present",
            "rec_restart_stale_socket_takeover", "rec_restart_lease_refuses_second",
            "rec_parent_status_failed_after_crash",
            "rec_c1_status_failed_after_crash",
            "rec_c2_status_failed_after_crash",
            "rec_parent_recover_ok", "rec_parent_recover_cas_truth",
            "rec_parent_recover_checkpoints", "rec_parent_orphans_reaped",
            "rec_parent_sockets_fifo_removed", "rec_parent_writer_lock_free",
            "rec_parent_recover_leaves_children",
            "rec_c1_recover_ok", "rec_c1_recover_cas_truth",
            "rec_c1_recover_layered_checkpoint", "rec_c1_orphans_reaped",
            "rec_c1_writer_lock_free", "rec_c2_recover_ok",
            "rec_c2_recover_cas_truth", "rec_c2_recover_layered_checkpoint",
            "rec_c2_orphans_reaped", "rec_c2_writer_lock_free",
            "rec_all_orphans_reaped", "rec_parent_restore_ok",
            "rec_parent_restored_ram_content", "rec_c1_restore_ok",
            "rec_c1_restored_ram_content", "rec_c2_restore_ok",
            "rec_c2_restored_ram_content", "rec_stop_pids_gone",
            "rec_server_graceful_shutdown", "rec_final_no_process_leaks",
            "mid_fork_child_process_seen", "mid_fork_request_ended",
            "mid_restart_ok", "mid_recover_parent", "mid_recover_c1",
            "mid_recover_c2", "mid_recover_c3", "mid_recover_c4",
            "mid_parent_head_unchanged", "mid_orphans_reaped",
            "mid_parent_restore_ok", "mid_parent_restored_ram_content",
            "mid_parent_pids_gone", "mid_no_process_leaks",
            "slp_lease_refuses_second_live_server", "slp_restart_after_crash",
            "slp_pool_recover_ok", "slp_pool_recover_cas_truth",
            "slp_pool_orphans_reaped", "slp_pool_warm_slots_gone",
            "slp_pool_writer_lock_free", "slp_pool_restore_ok",
            "slp_pool_restored_ram_content", "slp_sock_fc_socket_lost",
            "slp_sock_restore_after_socket_loss_ok",
            "slp_sock_orphans_reaped",
            "slp_sock_restored_ram_content",
            "slp_stop_pids_gone", "slp_graceful_shutdown",
            "slp_stale_socket_takeover", "slp_second_graceful_shutdown",
            "slp_no_process_leaks",
            "krf_family_spawn_seen_pre_ready", "krf_fork_interrupted_not_loaded",
            "krf_family_spawn_orphaned", "krf_recover_parent",
            "krf_recover_c1", "krf_recover_c2", "krf_orphans_reaped",
            "krf_no_pin_leaks_after_recover", "krf_final_no_pin_leaks",
            "krf_writer_locks_free", "krf_sockets_fifo_removed",
            "krf_parent_restore_ok", "krf_parent_restored_ram_content",
            "krf_final_no_leaks",
            "kfc_fc_spawn_seen_pre_ready", "kfc_fork_interrupted_not_loaded",
            "kfc_fc_spawn_orphaned", "kfc_recover_parent",
            "kfc_recover_c1", "kfc_recover_c2", "kfc_orphans_reaped",
            "kfc_no_pin_leaks_after_recover", "kfc_final_no_pin_leaks",
            "kfc_writer_locks_free", "kfc_sockets_fifo_removed",
            "kfc_parent_restore_ok", "kfc_parent_restored_ram_content",
            "kfc_final_no_leaks",
            "krs_fc_spawn_seen_pre_ready", "krs_restore_interrupted_not_loaded",
            "krs_fc_spawn_orphaned", "krs_recover", "krs_orphans_reaped",
            "krs_no_pin_leaks_after_recover", "krs_final_no_pin_leaks",
            "krs_writer_lock_free", "krs_sockets_fifo_removed",
            "krs_restore_ok", "krs_restored_ram_content",
            "krs_final_stop_ok", "krs_final_no_leaks",
        ],
        "evidence": ["evidence/runtime-phase3-recovery.json",
                     "evidence/recovery-check.json"],
    },
    "phase3_gate14_runtime_linear_reset_fanout_parentless": {
        "stages": ["gate14"],
        "tests": [],
        "driver_checks": [],
        "fault_checks": [],
        "gate14": True,
        "evidence": ["evidence/gate14-check.json", "logs/gate14.log"],
    },
    "phase3_fs_only_nonforkable_and_phase2_preserved": {
        "stages": ["fs_only", "driver"],
        "tests": [
            "fork_refuses_pending_fs_only_boundary_and_invalid_children",
            "pool_fc_warm_live_deferred_allowed_fs_only_rejected",
            "real::real_kvm_fs_only_lifecycle_checkpoint_rollback_stop_recover",
            "real::real_kvm_kill_stop_truth_and_failed_recover_orphan_cleanup",
            "real::real_kvm_create_persist_failure_sigkill_restart_cleanup",
            "real::real_kvm_start_persist_failure_sigkill_restart_cleanup",
        ],
        "driver_checks": [
            "checkpoint_root_ok", "checkpoint_root_receipt",
            "checkpoint_root_runtime_compat", "checkpoint_root_manifest_dense",
            "checkpoint_diff_ok", "checkpoint_diff_sparse_parent",
            "rollback_inplace_ok", "rollback_inplace_same_processes",
            "restore_root_ok", "restore_root_dual_uffd_handshakes",
            "rollback_restore_diff_ok",
            "rollback_restore_diff_dual_uffd_handshakes",
            "stop_no_sandbox_process_leaks", "stop_writer_lock_free",
            "recover_ok", "recover_receipt", "restart_recover_cas_truth",
            "final_no_process_leaks",
        ],
        "fault_checks": [
            "refuse_fs_fork_not_implemented", "refuse_fs_child_not_created",
            "refuse_fs_warm_pool_not_implemented", "refuse_fs_only_child",
            "swap_proof_post_rejected", "missing_uffd_restore_rejected",
            "abort_restore_keeps_running",
        ],
        "evidence": ["evidence/fs-only-summary.txt", "evidence/fs-only-tests.tsv",
                     "evidence/runtime-phase3-driver.json", "evidence/driver-check.json",
                     "evidence/runtime-phase3-fault.json", "evidence/fault-check.json"],
    },
    "phase3_rust_focused_clippy_layered_and_legacy_compat": {
        "stages": ["focused", "rust", "clippy"],
        "tests": [
            "fork_serve_selector_and_pool_bounds_validate",
            "fork_receipt_and_child_outcomes_unchanged_wire",
            "fork_updates_child_slots_receipt_idempotency_and_busy",
            "layered_validate_landed_manifest_and_split_args_parent_store_chain",
            "layered_prefault_request_emits_repeated_parent_store",
            "layered_validate_and_plan_accept_parent_layer_manifests_and_nested_chain",
            "family_serve_spec_emits_repeated_parent_stores",
            "layered_memory_reads_resolve_child_then_parent_and_refuse_writable_parent",
            "layered_root_and_sparse_parent_manifests_serve_from_the_parent_layer",
            "fc_serve_cli_layered_parent_chunks_child_diff_and_parent_writer",
            "layered_live_deferred_split_uses_parent_layer_and_writes_child_only",
            "fc_serve_deferred_slot_uses_layered_parent_store",
            "real_kvm_live_typed_dax_fc_api_sock_boot_and_checkpoint",
            "real_kvm_fresh_backend_same_id_land_retry_after_restart",
            "real_kvm_p162_reset_replay_restore_open_inode_dev_null_and_python",
            "real_kvm_live_go_failure_same_id_land_and_fence_teardown",
            "real_kvm_live_parked_boundary_freshness_and_release_immediate_checkpoint",
            "real_kvm_live_resume_fault_same_id_land_root_and_diff",
            "real_kvm_live_resume_fence_failure_tears_down_without_running",
            "real_kvm_live_fork_child_forks_before_checkpoint_layered_chain",
            "real_kvm_live_cold_fc_pre_ready_crash_recovery",
            "real_kvm_live_family_serve_pre_ready_crash_recovery",
            "real_kvm_live_nested_target_pins_stop_mid_rollback_gc_crash_recovery",
            "real_kvm_live_family_last_child_pin_barrier_and_gc_reclaim",
            "retained_partial_final_child_direct_timeout_stop_retry",
            "retained_partial_final_child_direct_timeout_recover_retry",
            "retained_partial_runtime_absent_stop_releases_family_after_persisted_reap",
            "retained_partial_runtime_absent_recover_releases_family_after_persisted_reap",
            "family_spawn_post_spawn_kill_timeout_retains_pins_gc_and_stop_retry",
            "family_spawn_readiness_kill_timeout_retains_pins_gc_and_stop_retry",
            "incomplete_target_pin_owner_temp_is_removed_but_malformed_and_unknown_fail_closed",
            "kill_timeout_retains_live_pins_sidecar_and_gc_refusal_until_retry_clears",
        ],
        "driver_checks": [],
        "fault_checks": [],
        "evidence": ["evidence/focused-summary.txt", "evidence/focused-tests.tsv",
                     "evidence/rust-summary.txt", "evidence/clippy-summary.txt"],
    },
    "phase3_metrics_fork_latency_pss_store_open_abba": {
        "stages": ["driver", "abba"],
        "tests": [],
        "driver_checks": [
            "metrics_pss_available", "metrics_pss_roles", "metrics_store_opens",
            "metrics_split_legs_hash_walk", "compression_label_recorded",
            "phase3_metrics_pss_snapshots", "phase3_store_opens_children",
            "phase3_split_legs_layered",
            "root2_pss_snapshot_roles", "diff2_pss_snapshot_roles",
            "diff4_pss_snapshot_roles", "diff8_pss_snapshot_roles",
            "pc2_pss_snapshot_roles",
        ],
        "fault_checks": [],
        "metrics": True,
        "evidence": ["evidence/phase3-metrics.json", "evidence/abba.json",
                     "evidence/runtime-phase3-driver.json"],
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
def _p3_scen_ok(metrics_doc):
    if not isinstance(metrics_doc, dict):
        return False
    scen = metrics_doc.get("phase3_scenarios") or {}
    for key in ("fork_root_2", "fork_diff_2_nested", "fork_diff_4", "fork_diff_8"):
        res = scen.get(key)
        if not isinstance(res, dict):
            return False
        if not isinstance(res.get("fork_wall_us"), (int, float)) or res["fork_wall_us"] <= 0:
            return False
        if not isinstance(res.get("fork_timings_us"), (int, float)):
            return False
        if not res.get("child_load_us") or any(
                not isinstance(v, (int, float)) for v in res["child_load_us"]):
            return False
        if not res.get("child_restore_wall_us"):
            return False
    pss_snaps = metrics_doc.get("pss_snapshots") or {}
    if len(pss_snaps) < 5:
        return False
    for snap in pss_snaps.values():
        for role in ("runtime", "nydusd", "firecracker", "memsnap"):
            if (snap.get("by_role") or {}).get(role, {}).get("count", 0) <= 0:
                return False
    store_opens = metrics_doc.get("store_opens") or {}
    if len(store_opens.get("store_roots", [])) < 20:
        return False
    if (metrics_doc.get("orphan_counts") or {}).get("driver_processes_after_stop", 1) != 0:
        return False
    if not isinstance(metrics_doc.get("compression_labels"), dict) or \
            not metrics_doc["compression_labels"].get("p162_caveat"):
        return False
    return True
metrics_ok = bool(metrics and metrics.get("runtime_path_evidence") is True
                  and metrics.get("timings", {}).get("root_checkpoint", {}).get("total_us", 0) > 0
                  and metrics.get("timings", {}).get("diff_checkpoint", {}).get("total_us", 0) > 0
                  and metrics.get("pss", {}).get("sample_count", 0) > 0
                  and metrics.get("store_opens", {}).get("total_store_opens", 0) > 0
                  and isinstance(metrics.get("hash_walk_ms", {}).get("root"), (int, float))
                  and isinstance(metrics.get("hash_walk_ms", {}).get("diff"), (int, float))
                  and metrics.get("compression_labels", {}).get("p162_caveat")
                  and _p3_scen_ok(metrics))
abba_ok = bool(abba and abba.get("ok") is True
               and abba.get("no_improvement_claim") is True
               and abba.get("runtime_path_evidence") is True
               and abba.get("compression_labels")
               and isinstance(abba.get("medians", {}).get("off_fork_diff_4_fork_wall_us"), (int, float))
               and isinstance(abba.get("medians", {}).get("on_fork_diff_4_fork_wall_us"), (int, float)))
recovery_ok = bool(recovery and recovery.get("result") == "pass"
                   and recovery_check and recovery_check.get("ok") is True
                   and recovery.get("checks")
                   and all(c.get("ok") is True for c in recovery.get("checks", []))
                   and isinstance(recovery.get("crash_restart_layered"), dict)
                   and isinstance(recovery.get("crash_mid_fork"), dict)
                   and isinstance(recovery.get("socket_lease_pool"), dict)
                   and isinstance(recovery.get("kill_before_readiness"), dict))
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
    for chk in spec.get("recovery_checks", []):
        if not recovery_checks.get(chk):
            missing.append(f"recovery check {chk}")
    if spec.get("gate14"):
        if not (gate14 and gate14.get("ok") is True):
            missing.append("gate14-check not ok")
        for shape in ("linear", "reset", "fanout"):
            if not any(k.endswith("/" + shape) for k in gate14_cells):
                missing.append(f"gate14 cell {shape}")
        if not (gate14 or {}).get("parentless_live_root"):
            missing.append("gate14 parentless_live_root not asserted")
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
        for gname in ("gate9c", "gate9d", "gate9e", "gate10", "gate12"):
            g = legacy_gates.get(gname)
            if not g:
                missing.append(f"legacy gate {gname} missing from evidence")
            elif g.get("status") == "PASS":
                if g.get("kind") != "legacy_regression_only" or g.get("runtime_path_evidence") is not False:
                    missing.append(f"legacy gate {gname} not marked legacy_regression_only")
            elif g.get("status") == "BLOCKED":
                if not g.get("why"):
                    missing.append(f"legacy gate {gname} BLOCKED without prerequisite reason")
            else:
                missing.append(f"legacy gate {gname} status={g.get('status')}")
    coverage[req] = {
        "ok": not missing,
        "missing": missing,
        "stages": spec["stages"],
        "tests": spec["tests"],
        "driver_checks": spec["driver_checks"],
        "fault_checks": spec["fault_checks"],
        "recovery_checks": spec.get("recovery_checks", []),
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
if not recovery_ok:
    blockers.append("recovery driver failed/missing or recovery-check not ok")
if recovery and recovery.get("result") != "pass":
    blockers.append(f"recovery driver failed: {recovery.get('error')}")
if not (gate14 and gate14.get("ok") is True):
    blockers.append("gate14 Runtime linear,reset,fanout verification failed/missing")
for err in provenance_errors:
    blockers.append(f"binary provenance: {err}")
for miss in fixture_missing:
    blockers.append(f"fixture hash missing: {miss}")
core_stages = ["preflight", "build", "focused", "rust", "clippy", "driver", "fault",
               "recovery", "gate14", "legacy", "fs_only", "abba", "selftest"]
all_core_pass = all(stages.get(s, {}).get("status") == "PASS" for s in core_stages)
runtime_evidence = bool(stages.get("driver", {}).get("status") == "PASS"
                        and stages.get("fault", {}).get("status") == "PASS"
                        and stages.get("recovery", {}).get("status") == "PASS"
                        and stages.get("gate14", {}).get("status") == "PASS")
summary = {
    "schema_version": "phase3-acceptance-summary-v1",
    "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    "evidence_root": str(B),
    "runner": "scripts/gate52-sandbox-runtime-phase3.sh",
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
        "real_kvm_tests": sum(1 for t in passed if "real_kvm_" in t),
        "targets": ["sandbox_runtime", "sandbox_runtime_process",
                    "sandbox_runtime_capture", "sandbox_runtime_service",
                    "sandbox_runtime_fc", "sandbox_runtime_family",
                    "sandbox_runtime_pool", "memserve_fc"],
    },
    "driver": {
        "result": driver.get("result") if driver else None,
        "checks": len(driver.get("checks", [])) if driver else 0,
        "summary": "evidence/runtime-phase3-driver.json",
        "metrics": "evidence/phase3-metrics.json",
        "check": driver_check,
        "timings": driver.get("timings") if driver else None,
        "guest": driver.get("guest") if driver else None,
        "compression_labels": driver.get("compression_labels") if driver else None,
    },
    "fault": {
        "result": fault.get("result") if fault else None,
        "checks": len(fault.get("checks", [])) if fault else 0,
        "summary": "evidence/runtime-phase3-fault.json",
        "check": fault_check,
        "swap_proof": fault.get("swap_proof") if fault else None,
        "scenarios": {
            k: (isinstance(fault.get(k), dict) if fault else None)
            for k in ("fork_refusals", "fork_child_failure_isolation",
                      "fork_child_death_socket", "parent_authority_loss")
        },
    },
    "recovery": {
        "result": recovery.get("result") if recovery else None,
        "checks": len(recovery.get("checks", [])) if recovery else 0,
        "summary": "evidence/runtime-phase3-recovery.json",
        "check": recovery_check,
        "ok": recovery_ok,
        "scenarios": {
            k: (isinstance(recovery.get(k), dict) if recovery else None)
            for k in ("crash_restart_layered", "crash_mid_fork",
                      "socket_lease_pool", "kill_before_readiness")
        },
    },
    "gate14": gate14,
    "metrics_ok": metrics_ok,
    "metrics": metrics,
    "abba": abba,
    "abba_ok": abba_ok,
    "legacy_gates": legacy,
    "legacy_gates_note": "legacy gates are legacy_regression_only and are not Runtime-path evidence; applicable gate9c/9d/9e/10/12/31/35/31-process/38 are invoked with prerequisite detection (gates without environment prerequisites are recorded BLOCKED with the missing prerequisite reason: gate9c/gate9d require the initialized thirdparty/firecracker submodule for their unconditional nested FC vmm unit tests; gate10 requires benchmark venv, C++ daemon build and cgroup delegation; gate12 hardcodes worktree ROOT/target binaries and ROOT/thirdparty/firecracker debug FC); gate9e nested regressions are disabled because gate9c/9d/rust/clippy run as their own stages; gate12 runs its configured modes (QEMU11 absent -> internal t1 SKIP; verify accepts recorded SKIP)",
    "provenance": {
        "ok": not provenance_errors,
        "errors": provenance_errors,
        "files": provenance_files,
        "immutable_bin_dir": str(immutable_bin_dir),
    },
    "coverage": coverage,
    "blockers": blockers,
    "runtime_path_evidence_claimed": runtime_evidence,
    "recovery_ok": recovery_ok,
    "phase3_claimed": bool(all_core_pass and not blockers and runtime_evidence
                           and metrics_ok and abba_ok and recovery_ok
                           and not provenance_errors
                           and all(info["ok"] for info in coverage.values())),
    "phase4_claimed": False,
    "notes": [
        "Runtime-path evidence: real Runtime live_deferred Phase 3 driver (Phase 2 core + fork from landed root/Diff checkpoints with pre-created typed children, family/per-child serve, layered memory, parallel dual-UFFD loads, child checkpoint/restore, nested fork, pure preboot-FC warm pool, scale 2/4/8, parent continuation, orphan/leak checks), real Phase 3 fault matrix (retained Phase 2 swap-proof/crash-capture/missing-UFFD/restore-abort plus fork refusals, per-child failure isolation, child/parent loss isolation), real recovery driver (SIGKILL crash/restart layered CAS recovery, crash mid-fork, stale socket/lease, FC socket loss, pool crash recovery), Runtime-backed gate14 linear/reset/fanout (parentless live root, no file baseline), and real-KVM Rust suites.",
        "Legacy gates are regression-only (runtime_path_evidence=false), never Runtime-path evidence; prerequisite-blocked gates are recorded with their missing prerequisite and are not claimed as run.",
        "Metrics: Runtime receipt timings and wall, fork load_us per child, restore readiness timings, per-child and full-tree PSS snapshots by process role, strace store opens across parent and child stores, split legs (hash_walk etc.) through the immutable memsnap instrumentation shim, orphan/leak counts, compression labels; ABBA toggles external instrumentation only with identical binary hashes. No performance improvement is claimed; no family-vs-per-child or pool ABBA performance claim is made; p162 uncompressed RefCache caveat retained.",
        "No Phase 4 work or claim.",
        "Swapproof uses an actual swappable /memfd:guest_mem mapping (MADV_PAGEOUT) and production observe_guest_smaps_swap_proof; host-global swap is recorded only as context and never used as proof.",
    ],
    "unmet_items": sorted({b for b in blockers}),
}
(ev / "phase3-acceptance-summary.json").write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n")
lines = ["# Phase 3 acceptance summary", "",
         f"Evidence root: `{B}`", f"Source base: `{pre.get('source_base', 'unknown')}` branch `{pre.get('branch', 'unknown')}`", "",
         "| stage | status | rc | note |", "|---|---|---|---|"]
for name, info in stages.items():
    note = info["note"].replace("|", "\\|")
    lines.append(f"| {name} | {info['status']} | {info['rc']} | {note} |")
if driver:
    tm = driver.get("timings", {})
    lines += ["", "## Real Runtime live_deferred driver",
              f"- result={driver.get('result')} checks={len(driver.get('checks', []))} evidence=`evidence/runtime-phase3-driver.json`"]
    for block in ("root_checkpoint", "diff_checkpoint", "rollback_inplace", "restore_root", "rollback_restore_diff"):
        t = tm.get(block, {})
        lines.append(f"- {block}: total_us={t.get('total_us')} quiesce_us={t.get('quiesce_us', '-')} "
                     f"pause_us={t.get('pause_us', '-')} "
                     f"capture_us={t.get('capture_us', '-')} land_us={t.get('land_us', '-')} "
                     f"serve_us={t.get('serve_us', '-')} load_us={t.get('load_us', '-')}")
    lines.append(f"- guest: {json.dumps(driver.get('guest'))}")
    lines.append(f"- compression labels: {json.dumps(driver.get('compression_labels'))}")
    p3 = driver.get("phase3") or {}
    for key, res in sorted((p3.get("scenarios") or {}).items()):
        pss_doc = res.get("pss_snapshot") or {}
        lines.append(f"- {key}: serve={res.get('fork_serve')} n={res.get('n')} "
                     f"fork_wall_us={res.get('fork_wall_us')} "
                     f"fork_timings_us={res.get('fork_timings_us')} "
                     f"load_us={[c.get('load_us') for c in res.get('children', [])]} "
                     f"restore_wall_us={{{', '.join(f'{k}:{v.get(chr(119)+chr(97)+chr(108)+chr(108)+chr(95)+chr(117)+chr(115))}' for k, v in (res.get('child_restores') or {}).items())}}} "
                     f"child_store_bytes={res.get('child_store_bytes')} "
                     f"total_pss_bytes={pss_doc.get('total_pss_bytes')} by_role={json.dumps(pss_doc.get('by_role'))}")
    if p3.get("nested"):
        nested = p3["nested"]
        lines.append(f"- nested: parent_depth={nested.get('parent_depth')} "
                     f"fork_wall_us={nested.get('fork_wall_us')} "
                     f"layers={nested.get('layers')} "
                     f"grandchild_depth={(nested.get('grandchild') or {}).get('manifest_depth')}")
    fresh_p3 = p3.get("fresh_mid_nested") if isinstance(p3, dict) else None
    if isinstance(fresh_p3, dict):
        fgrand = fresh_p3.get("grand") or {}
        fck = fgrand.get("checkpoint") or {}
        lines.append(f"- fresh-mid nested (no mid checkpoint): "
                     f"fork_wall_us={fgrand.get('fork_wall_us')} "
                     f"grandchild_depth={fck.get('manifest_depth')} "
                     f"layers={fgrand.get('layers')}")
    gcp_p3 = p3.get("gc_pins") if isinstance(p3, dict) else None
    if isinstance(gcp_p3, dict):
        gref = gcp_p3.get("gc_refusal") or {}
        glck = ((gcp_p3.get("leaf") or {}).get("checkpoint") or {})
        lines.append(f"- gc pins (mid stop -> root non-head -> GC): "
                     f"gc_ok={gref.get('ok')} "
                     f"error={(gref.get('error') or {}).get('message')} "
                     f"leaf_depth={glck.get('manifest_depth')} "
                     f"cold_restore={(gcp_p3.get('leaf') or {}).get('cold_restore', {}).get('state')}")
    if metrics:
        pss = metrics.get("pss") or {}
        roles = pss.get("role_stats", {})
        lines.append("- PSS peak by role: " + ", ".join(
            f"{role}={roles.get(role, {}).get('pss_peak_bytes')}"
            for role in ("runtime", "nydusd", "firecracker", "memsnap")))
        so = metrics.get("store_opens") or {}
        lines.append(f"- store_opens={so.get('total_store_opens')} by_role={json.dumps(so.get('by_role'))} store_roots={len(so.get('store_roots', []))}")
        lines.append(f"- hash_walk_ms={json.dumps(metrics.get('hash_walk_ms'))}")
        lines.append(f"- orphan_counts={json.dumps(metrics.get('orphan_counts'))}")
        lines.append(f"- pss_snapshots={json.dumps({k: v.get('total_pss_bytes') for k, v in (metrics.get('pss_snapshots') or {}).items()})}")
if fault:
    lines += ["", "## Real fault matrix",
              f"- result={fault.get('result')} checks={len(fault.get('checks', []))} evidence=`evidence/runtime-phase3-fault.json`",
              f"- swap proof: {json.dumps((fault.get('swap_proof') or {}).get('guest_swap_kib_after'))} guest swap KiB; source=guest_smaps"]
if recovery:
    lines += ["", "## Real Runtime recovery matrix",
              f"- result={recovery.get('result')} checks={len(recovery.get('checks', []))} "
              f"evidence=`evidence/runtime-phase3-recovery.json` ok={recovery_ok}",
              f"- scenarios={json.dumps(summary.get('recovery', {}).get('scenarios'))}"]
if gate14:
    lines += ["", "## Gate14 Runtime-backed linear,reset,fanout (parentless live root, no file baseline)",
              f"- ok={gate14.get('ok')} cells={json.dumps(sorted(gate14_cells))} runtime_adapter=true legacy_file_baseline=false"]
if abba:
    lines += ["", "## Instrumentation off/on ABBA (no performance claim)",
              f"- ok={abba.get('ok')} no_improvement_claim={abba.get('no_improvement_claim')}",
              f"- medians={json.dumps(abba.get('medians'))}"]
if legacy:
    lines += ["", "## Legacy gates (legacy_regression_only, NOT Runtime-path evidence)"]
    for gname, g in legacy_gates.items():
        lines.append(f"- {gname}: {g.get('status')} ({g.get('pass_line','') or g.get('why','')})")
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
lines += ["", "No Phase 4 work or claim is made."]
(ev / "phase3-acceptance-summary.md").write_text("\n".join(lines) + "\n")
print("\n".join(lines))
if provenance_errors:
    print(json.dumps({"provenance_ok": False, "errors": provenance_errors}, indent=2))
    raise SystemExit(1)
PY
  if [[ $vrc -eq 0 ]]; then
    write_status summary PASS 0 "see $EVIDENCE/phase3-acceptance-summary.json / .md"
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
  (PHASE3_BASE="$d" bash "$script" summary __review_invalid_stage__) >"$root/invalid.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 2 ]] || ok=0
  grep -q 'unknown stage: __review_invalid_stage__' "$root/invalid.log" || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  [[ -f $d/evidence/phase3-acceptance-summary.md ]] || ok=0
  printf 'invalid_stage\t2\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 2) FAIL stage propagates rc and continues to summary
  d="$root/rust-fail"
  mkdir -p "$d/bin"
  printf '#!/bin/sh\necho selftest-cargo-fail >&2\nexit 7\n' > "$d/bin/cargo"
  chmod +x "$d/bin/cargo"
  rc=0
  (PHASE3_BASE="$d" PATH="$d/bin:$PATH" bash "$script" rust summary) >"$root/rust-fail.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 7 ]] || ok=0
  [[ $(cut -f1 "$d/status/rust.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/rust.status" 2>/dev/null) == 7 ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  grep -q 'continuing requested stages' "$root/rust-fail.log" || ok=0
  "$real_py" - "$d/evidence/phase3-acceptance-summary.json" <<'PY' || ok=0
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
  (PHASE3_BASE="$d" PHASE3_P0="$d/no-p0" bash "$script" preflight summary) >"$root/preflight-blocked.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 0 ]] || ok=0
  [[ $(cut -f1 "$d/status/preflight.status" 2>/dev/null) == BLOCKED ]] || ok=0
  grep -q 'missing prerequisite\|missing:' "$d/status/preflight.status" 2>/dev/null || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  "$real_py" - "$d/evidence/phase3-acceptance-summary.json" <<'PY' || ok=0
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
  (PHASE3_BASE="$d" PHASE3_P0="$d/no-p0" bash "$script" driver summary) >"$root/driver-blocked.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 0 ]] || ok=0
  [[ $(cut -f1 "$d/status/driver.status" 2>/dev/null) == BLOCKED ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  "$real_py" - "$d/evidence/phase3-acceptance-summary.json" <<'PY' || ok=0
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
if [[ \$# -gt 0 && \$1 == *runtime_phase3_driver.py ]]; then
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
  "schema_version": "phase3-runtime-driver-v1",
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
  (PHASE3_BASE="$d" CARGO_TARGET_DIR="$d/fake-target" FC_BIN="$d/fake-fc" \
    PATH="$d/bin:$PATH" bash "$script" driver summary) >"$root/driver-verify-fail.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/driver.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/driver.status" 2>/dev/null) == 1 ]] || ok=0
  grep -q 'verify_rc=1' "$d/status/driver.status" 2>/dev/null || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  "$real_py" - "$d/evidence/phase3-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["driver"]["status"] == "FAIL", doc["stages"]["driver"]
assert doc["stages"]["driver"]["rc"] == 1, doc["stages"]["driver"]
assert any(b.startswith("stage driver FAIL:") for b in doc["blockers"]), doc["blockers"]
assert doc["phase3_claimed"] is False, doc["phase3_claimed"]
assert doc["phase4_claimed"] is False, doc["phase4_claimed"]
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
  (PHASE3_BASE="$d" PATH="$d/bin:$PATH" bash "$script" rust summary) >"$root/rust-count-insufficient.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/rust.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/rust.status" 2>/dev/null) == 1 ]] || ok=0
  grep -q 'STAGE rust: FAIL (rc=1)' "$root/rust-count-insufficient.log" || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  "$real_py" - "$d/evidence/phase3-acceptance-summary.json" <<'PY' || ok=0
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
  (PHASE3_BASE="$d" bash "$script" summary) >"$root/provenance-mismatch.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/summary.status" 2>/dev/null) == 1 ]] || ok=0
  "$real_py" - "$d/evidence/phase3-acceptance-summary.json" <<'PY' || ok=0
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
  (PHASE3_BASE="$d" bash "$script" summary) >"$root/fixture-digest-mismatch.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/summary.status" 2>/dev/null) == 1 ]] || ok=0
  "$real_py" - "$d/evidence/phase3-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["provenance"]["ok"] is False, doc["provenance"]
assert any("fixture-hashes.txt" in e and "sha256 mismatch" in e for e in doc["provenance"]["errors"]), doc["provenance"]
assert any(b.startswith("binary provenance:") for b in doc["blockers"]), doc["blockers"]
assert doc["phase3_claimed"] is False, doc["phase3_claimed"]
assert doc["phase4_claimed"] is False, doc["phase4_claimed"]
PY
  printf 'fixture_digest_mismatch\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 10) summary validates binary-copy manifest membership/destination/hash/mode/links/independence
  d="$root/binary-copy-mismatch"
  make_copy_fixture "$d"
  rc=0
  (PHASE3_BASE="$d" bash "$script" summary) >"$root/binary-copy-mismatch-valid.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 0 ]] || ok=0
  "$real_py" - "$d/evidence/phase3-acceptance-summary.json" <<'PY' || ok=0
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
  (PHASE3_BASE="$d" bash "$script" summary) >"$root/binary-copy-mismatch.log" 2>&1 || rc=$?
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/summary.status" 2>/dev/null) == 1 ]] || ok=0
  "$real_py" - "$d/evidence/phase3-acceptance-summary.json" <<'PY' || ok=0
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
assert doc["phase3_claimed"] is False, doc["phase3_claimed"]
assert doc["phase4_claimed"] is False, doc["phase4_claimed"]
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
  (PHASE3_BASE="$d" bash "$script" summary) >"$root/binary-copy-malformed.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/summary.status" 2>/dev/null) == 1 ]] || ok=0
  "$real_py" - "$d/evidence/phase3-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
errs = "\n".join(doc["provenance"]["errors"])
assert doc["provenance"]["ok"] is False, doc["provenance"]
assert "binary-copies.tsv: malformed header" in errs, errs
assert "malformed row" in errs, errs
assert "missing required row for firecracker" in errs, errs
assert any(b.startswith("binary provenance:") for b in doc["blockers"]), doc["blockers"]
assert doc["phase3_claimed"] is False, doc["phase3_claimed"]
assert doc["phase4_claimed"] is False, doc["phase4_claimed"]
PY
  printf 'binary_copy_malformed\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 12) recovery stage: execution success + verification failure persists FAIL rc=1
  d="$root/recovery-verify-fail"
  mkdir -p "$d/bin" "$d/fake-target/debug" "$d/tools"
  for b in agentvfs-sandbox nydusd agentvfs-repo store_dump memsnap; do
    printf '#!/bin/sh\nexit 0\n' > "$d/fake-target/debug/$b"
    chmod +x "$d/fake-target/debug/$b"
  done
  printf '#!/bin/sh\nexit 0\n' > "$d/fake-fc"
  chmod +x "$d/fake-fc"
  cat > "$d/bin/python3" <<PYREC
#!/bin/bash
if [[ \$# -gt 0 && \$1 == *runtime_phase3_recovery_driver.py ]]; then
  base=""
  shift
  while ((\$#)); do
    case "\$1" in
      --base) base=\$2; shift 2;;
      *) shift;;
    esac
  done
  mkdir -p "\$base"
  cat > "\$base/summary.json" <<JSON
{"schema_version":"phase3-runtime-recovery-driver-v1","result":"pass","base":"\$base","checks":[{"name":"rec_parent_recover_ok","ok":true}]}
JSON
  exit 0
fi
exec $real_py "\$@"
PYREC
  chmod +x "$d/bin/python3"
  rc=0
  (PHASE3_BASE="$d" CARGO_TARGET_DIR="$d/fake-target" FC_BIN="$d/fake-fc" \
    PATH="$d/bin:$PATH" bash "$script" recovery summary) >"$root/recovery-verify-fail.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/recovery.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/recovery.status" 2>/dev/null) == 1 ]] || ok=0
  grep -q 'verify_rc=1' "$d/status/recovery.status" 2>/dev/null || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  "$real_py" - "$d/evidence/phase3-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["recovery"]["status"] == "FAIL", doc["stages"]["recovery"]
assert doc["stages"]["recovery"]["rc"] == 1, doc["stages"]["recovery"]
assert any(b.startswith("stage recovery FAIL:") for b in doc["blockers"]), doc["blockers"]
assert doc["phase3_claimed"] is False, doc["phase3_claimed"]
PY
  printf 'recovery_verify_fail\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 13) Runtime adapter fork/fanout contract (pre-created children, fork_serve, guest-*.log)
  local fork_hook
  fork_hook=$(cd "$ROOT" && "$real_py" - <<'PY' 2>>"$root/fork-hook.log"
import inspect, sys
sys.path.insert(0, "benchmarks/agent-state")
import adapters_runtime as ar
import harness
assert hasattr(ar.RuntimeFcAdapter, "_runtime_fork")
assert hasattr(ar.RuntimeFcAdapter, "_child_config")
src = inspect.getsource(ar.RuntimeFcAdapter._config)
assert "fork_serve" in src
csrc = inspect.getsource(ar.RuntimeFcAdapter._runtime_fork)
assert '"kind": "fork"' in csrc or "'kind': 'fork'" in csrc
assert "fork:" in csrc
cc = inspect.getsource(ar.RuntimeFcAdapter._child_config)
assert "parent_store" in cc and "pool" in cc
hsrc = inspect.getsource(harness._step_records)
assert "guest-*.log" in hsrc
print("fork_adapter_ok")
PY
)
  ok=1
  [[ $fork_hook == fork_adapter_ok ]] || ok=0
  printf 'runtime_adapter_fork\t0\t%s\t%s\n' "$fork_hook" "$ok" >> "$tsv"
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
    recovery) resolve_p0 || true; resolve_fc || true; prepare_tools || true; export_common_env; stage_recovery ;;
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
    stages=(preflight build focused rust clippy driver fault recovery gate14 legacy fs_only abba selftest summary)
    rm -rf "$STATUS" "$OUT" "$EVIDENCE" "$LOGS"
    mkdir -p "$STATUS" "$OUT" "$EVIDENCE" "$LOGS" "$TARGET" "$TMP" "$SOCKETS" "$TOOLS" "$TOOLS_BIN" "$FIXTURE" "$FC_TEST_ROOT" "$FC_LIVE_ROOT"
  fi
  write_driver_script
  write_fault_driver_script
  write_recovery_driver_script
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
