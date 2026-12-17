#!/usr/bin/env bash
# Gate 49 — Phase 0 sandbox-runtime baseline runner (reproducible, staged).
#
# Runs the Phase 0 contract/host/Rust/clippy baseline and the feasible
# legacy KVM/agent-state baseline matrix with every artifact, build target,
# fixture copy, sandbox, log and raw evidence under
# /mnt/disk/pando-sandbox-runtime-phase0/baseline0 (override PHASE0_BASE).
# TMPDIR and the gate socket root use a short deterministic path under
# /mnt/disk/p0t so tests that derive UNIX socket paths stay below SUN_LEN.
# Preflight completes the P0 fixture (complete rootfs, host-matching guest
# kernel/virtiofs module, p0fix probes and the workbench RAFS/ext4 images),
# including from pre-existing partial fixture copies, without sudo.
# The host stage runs every host test including the self-contained
# fixture_freshness_test (synthetic inputs in its temp tree). gate9e pulls
# the three pinned Docker images if absent (no sudo) and runs its nested
# regression block (gate9d/gate9c/Rust/clippy/FC unit tests) by default.
#
# The runner never uses sudo and never writes build/test output into the
# repository. Legacy gates/measurement cells are labelled legacy_baseline and
# are never presented as Runtime-path evidence. Missing prerequisites append
# an explicit BLOCKED status only for a missing prerequisite (KVM,
# /dev/userfaultfd, docker, missing fixture/source/kernel/tool); any
# preparation command that actually executes and exits nonzero is a FAIL with
# its nonzero exit code propagated through main. A blocked or failed stage is
# never reported as PASS.
#
# Exit status: 0 when every requested stage ends PASS/PARTIAL/SKIPPED/BLOCKED;
# nonzero when any stage ends FAIL or an unknown stage is requested. main
# accumulates failures while continuing the remaining requested stages and
# summary generation, then exits with the aggregate status.
#
# Usage:
#   scripts/gate49-sandbox-runtime-phase0.sh [all|STAGE ...]
#   STAGES: preflight contract rust clippy build host
#           gates gate31 gate35 gate38 gate9c gate9d gate9e gate14
#           measure abba summary selftest
#
# Environment overrides:
#   PHASE0_BASE          output root (default /mnt/disk/pando-sandbox-runtime-phase0/baseline0)
#   PHASE0_P0            P0 fixture copy path (default $PHASE0_BASE/p0)
#   PHASE0_P0_SRC        source P0 fixture to copy into $PHASE0_BASE/p0
#   PHASE0_P0_ROOTFS_SRC complete base rootfs used when $PHASE0_P0/rootfs lacks /bin/bash/loader
#   PHASE0_P0_KERNEL_SRC guest vmlinuz matching host uname -r (default: /boot, apt cache, or system)
#   PHASE0_SHORT_ROOT    parent for short TMPDIR/socket paths under /mnt/disk (default /mnt/disk/p0t)
#   PHASE0_TMP           short TMPDIR (default $PHASE0_SHORT_ROOT/<8-char hash of PHASE0_BASE>)
#   FC_BIN               Firecracker binary (default: pinned release build)
#   AGENTVFS_FC_FIXTURE  existing agent-state fixture root
#   PHASE0_BUILD_RELEASE 1 (default) builds release nydusd/memsnap/store_dump/agentvfs-repo
#   PHASE0_MEASURE_INSTANCE default p162__mem (existing complete fixture)
#   PHASE0_MEASURE_SHAPE    default linear
#   PHASE0_GATE14_INSTANCE  gate14 cell instance (default $PHASE0_MEASURE_INSTANCE)
#   PHASE0_SKIP_ABBA        1 skips the instrumentation off/on ABBA stage
#   PHASE0_SKIP_GATE9C      1 skips gate9c even if prerequisites exist
#   PHASE0_GATE9E_REGRESS   0 skips the gate9e nested regression block (default 1)
set -uo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
B=${PHASE0_BASE:-/mnt/disk/pando-sandbox-runtime-phase0/baseline0}
# UNIX socket paths cap at SUN_LEN (~108 bytes including the sockaddr_un
# terminator). The evidence root path is long by design, so forked tools take
# directory/socket paths under it; tests that build socket paths from TMPDIR
# (authority_process) overflow SUN_LEN unless TMPDIR itself is short. Keep a
# deterministic, collision-free short TMPDIR/socket root under /mnt/disk.
SHORT_ROOT=${PHASE0_SHORT_ROOT:-/mnt/disk/p0t}
B_ID=$(printf '%s' "$B" | sha256sum | awk '{print substr($1,1,8)}')
TARGET=${CARGO_TARGET_DIR:-$B/target}
LOGS=$B/logs
OUT=$B/out
EVIDENCE=$B/evidence
STATUS=$B/status
TMP=${PHASE0_TMP:-$SHORT_ROOT/$B_ID}
P0=${PHASE0_P0:-$B/p0}
P0_SRC=${PHASE0_P0_SRC:-/mnt/disk/pando-sandbox-opt/fixture}
SANDBOX_BASE=${AGENTVFS_FC_SANDBOX_BASE:-$B/sandboxes}
SOCKETS=${AGENTVFS_GATE_SOCKET_ROOT:-$TMP/sock}
FC_FIXTURE_SRC=${PHASE0_FC_FIXTURE_SRC:-/mnt/disk/agentstate/fc-fixture}
FC_FIXTURE=${AGENTVFS_FC_FIXTURE:-$B/fixtures/fc-fixture}
if [[ -n ${PHASE0_P0_ROOTFS_SRC:-} ]]; then
  P0_ROOTFS_SRC=$PHASE0_P0_ROOTFS_SRC
elif [[ -x /mnt/disk/agentstate/rootfs/p162__mem/bin/bash ]]; then
  P0_ROOTFS_SRC=/mnt/disk/agentstate/rootfs/p162__mem
else
  P0_ROOTFS_SRC=$FC_FIXTURE/p162__mem/rootfs
fi
FC_BIN=${FC_BIN:-}
MEASURE_INSTANCE=${PHASE0_MEASURE_INSTANCE:-p162__mem}
GATE14_INSTANCE=${PHASE0_GATE14_INSTANCE:-$MEASURE_INSTANCE}
MEASURE_SHAPE=${PHASE0_MEASURE_SHAPE:-linear}
MEASURE_FROZEN=${PHASE0_MEASURE_FROZEN:-/mnt/disk/pando-sandbox-opt/p162-frozen}
PHASE0_BUILD_RELEASE=${PHASE0_BUILD_RELEASE:-1}
PHASE0_FALLBACK_REPO=${PHASE0_FALLBACK_REPO:-/home/zzh/agentvfs-public}
GATE9E_DOCKER_IMAGES=(dragonflyoss/scheduler:v2.5.1 dragonflyoss/client:v1.4.5 nginx:1.27-alpine)
TOOLS=$B/tools
BUILD_LOGGED=0

mkdir -p "$LOGS" "$OUT" "$EVIDENCE" "$STATUS" "$TMP" "$TARGET" \
         "$SANDBOX_BASE" "$SOCKETS" "$B/evidence" "$B/fixtures"
if [[ ${#TMP} -gt 31 ]]; then
  printf '[gate49] WARNING: TMPDIR %s is %d bytes (>31); tests that build UNIX sockets under it may hit SUN_LEN\n' \
    "$TMP" "${#TMP}" | tee -a "$LOGS/runner.log" >&2
fi

log() {
  printf '[gate49 %s] %s\n' "$(date -u +%H:%M:%S)" "$*" | tee -a "$LOGS/runner.log"
}

write_status() { # <stage> <STATUS> <rc> <note...>
  local stage=$1 state=$2 rc=$3; shift 3
  local note=${*:-}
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

read_status_field() { # <stage> <field 1=state 2=rc 3=note>
  local f="$STATUS/$1.status"
  [[ -f $f ]] || { printf ''; return; }
  awk -F'\t' -v n="$2" '{print $n}' "$f"
}

resolve_fc() {
  if [[ -n ${FC_BIN:-} ]]; then
    [[ -x $FC_BIN ]] && return 0
    return 1
  fi
  local c
  for c in \
    "$ROOT/thirdparty/firecracker/build/cargo_target/release/firecracker" \
    "$PHASE0_FALLBACK_REPO/thirdparty/firecracker/build/cargo_target/release/firecracker" \
    "$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker" \
    "$PHASE0_FALLBACK_REPO/thirdparty/firecracker/build/cargo_target/debug/firecracker" \
    "$TARGET/debug/firecracker" "$TARGET/release/firecracker"; do
    if [[ -x $c ]]; then FC_BIN=$c; return 0; fi
  done
  return 1
}

uffd_ok() {
  [[ -r /dev/userfaultfd && -w /dev/userfaultfd ]]
}

uffd_reason() {
  local perm sys
  perm=$(ls -l /dev/userfaultfd 2>&1 || true)
  sys=$(cat /proc/sys/vm/unprivileged_userfaultfd 2>/dev/null || echo '?')
  if uffd_ok; then
    printf 'available (%s; vm.unprivileged_userfaultfd=%s; no sudo in this runner)' "$perm" "$sys"
  else
    printf '/dev/userfaultfd not rw (%s; vm.unprivileged_userfaultfd=%s; no sudo in this runner)' "$perm" "$sys"
  fi
}

kvm_ok() {
  [[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]]
}

resolve_upstream_nydusd() {
  if [[ -n ${UPSTREAM_NYDUSD:-} && -x $UPSTREAM_NYDUSD ]]; then
    return 0
  fi
  local c
  for c in "$TOOLS/upstream-nydusd" \
           "$ROOT/thirdparty/nydus/target/debug/nydusd" \
           "$PHASE0_FALLBACK_REPO/thirdparty/nydus/target/debug/nydusd"; do
    if [[ -x $c ]]; then UPSTREAM_NYDUSD=$c; return 0; fi
  done
  return 1
}

resolve_nydus_image() {
  if [[ -n ${NYDUS_IMAGE_BIN:-} && -x $NYDUS_IMAGE_BIN ]]; then
    return 0
  fi
  local c
  for c in "$TOOLS/nydus-image" \
           "$ROOT/thirdparty/nydus/target/debug/nydus-image" \
           "$PHASE0_FALLBACK_REPO/thirdparty/nydus/target/debug/nydus-image" \
           "$TARGET/debug/nydus-image" "$TARGET/release/nydus-image"; do
    if [[ -x $c ]]; then NYDUS_IMAGE_BIN=$c; return 0; fi
  done
  return 1
}

bin_profile() { # prefer release for the measurement cell when present
  local p
  for p in release debug; do
    if [[ -x $TARGET/$p/nydusd && -x $TARGET/$p/memsnap && \
          -x $TARGET/$p/store_dump && -x $TARGET/$p/agentvfs-repo ]]; then
      echo "$p"; return 0
    fi
  done
  echo debug
}

export_common_env() {
  export CARGO_TARGET_DIR="$TARGET"
  export TMPDIR="$TMP"
  export PYTHONDONTWRITEBYTECODE=1
  export P0
  export AGENTVFS_FC_FIXTURE="$FC_FIXTURE"
  export AGENTVFS_FC_KERNEL="$FC_FIXTURE/vmlinuz"
  export AGENTVFS_FC_INITRD="$FC_FIXTURE/irfs.cpio.gz"
  export AGENTVFS_FC_SANDBOX_BASE="$SANDBOX_BASE"
  export AGENTVFS_GATE_SOCKET_ROOT="$SOCKETS"
  export FC_BIN="${FC_BIN:-}"
  local prof=${PHASE0_MEASURE_PROFILE:-$(bin_profile)}
  export AGENTVFS_NYDUSD_BIN="$TARGET/$prof/nydusd"
  export AGENTVFS_MEMSNAP_BIN="$TARGET/$prof/memsnap"
  export AGENTVFS_STORE_DUMP_BIN="$TARGET/$prof/store_dump"
  export AGENTVFS_AGENTVFS_REPO_BIN="$TARGET/$prof/agentvfs-repo"
  export AGENTVFS_REPO_BIN="$TARGET/$prof/agentvfs-repo"
  export AGENTVFS_FC_BIN="${FC_BIN:-}"
  if [[ -n ${UPSTREAM_NYDUSD:-} ]]; then export UPSTREAM_NYDUSD; fi
  if [[ -n ${NYDUS_IMAGE_BIN:-} ]]; then
    export NYDUS_IMAGE_BIN
    export NYDUS_IMAGE="$NYDUS_IMAGE_BIN"
  fi
  if [[ -x $TOOLS/cas-digest ]]; then export CAS_DIGEST_CPP="$TOOLS/cas-digest"; fi
}

hash_files() { # <out> <file...>
  local out=$1; shift
  if [[ $out != /dev/stdout ]]; then : > "$out"; fi
  local f
  for f in "$@"; do
    if [[ -f $f ]]; then
      printf '%s  %s\n' "$(sha256sum "$f" | awk '{print $1}')" "$f" >> "$out"
    else
      printf 'MISSING  %s\n' "$f" >> "$out"
    fi
  done
}

hash_tree() { # <label> <dir> <out>
  local label=$1 dir=$2 out=$3
  if [[ ! -d $dir ]]; then
    printf '%s\tMISSING\t%s\n' "$label" "$dir" >> "$out"
    return 0
  fi
  local tmpm
  tmpm=$(mktemp "$TMP/hash.XXXXXX")
  (
    cd "$dir" || exit 1
    find . -type f -print0 | sort -z | xargs -0 -r sha256sum
    find . -type l -printf '%p -> %l\n' | sort
  ) > "$tmpm" 2>/dev/null
  local h n
  h=$(sha256sum "$tmpm" | awk '{print $1}')
  n=$(wc -l < "$tmpm")
  rm -f "$tmpm"
  printf '%s\t%s\t%s\t%s\n' "$label" "$dir" "$h" "$n" >> "$out"
}

PREP_KIND=""
PREP_RC=0
PREP_MSG=""

prep_reset() {
  PREP_KIND=""
  PREP_RC=0
  PREP_MSG=""
}

prep_blocked() {
  PREP_KIND=BLOCKED
  PREP_RC=2
  PREP_MSG="missing prerequisite: $*"
  return 2
}

prep_failed() {
  local rc=$1
  shift
  PREP_KIND=FAIL
  PREP_RC=$rc
  PREP_MSG="$* (rc=$rc)"
  return "$rc"
}

prep_fail_report() { # <rc>
  local prc=$1
  if [[ ${PREP_KIND:-} == FAIL ]]; then
    write_status preflight FAIL "${PREP_RC:-1}" "${PREP_MSG:-preflight preparation command failed}"
    return $?
  fi
  if [[ ${PREP_KIND:-} == BLOCKED ]]; then
    write_status preflight BLOCKED 2 "${PREP_MSG:-missing preflight prerequisite}"
    return 0
  fi
  write_status preflight FAIL "$prc" "preflight preparation failed without classification (rc=$prc)"
  return $?
}

prepare_tools() { # [logf]
  local logf=${1:-"$LOGS/preflight.log"}
  prep_reset
  local rc=0
  mkdir -p "$TOOLS" "$LOGS" >>"$logf" 2>&1
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_failed "$rc" "failed to create tools/log directories"
    return "$rc"
  fi
  local tool_pair name src
  for tool_pair in \
    "cas-digest:$PHASE0_FALLBACK_REPO/build/cas-digest" \
    "nydus-image:$PHASE0_FALLBACK_REPO/thirdparty/nydus/target/debug/nydus-image" \
    "upstream-nydusd:$PHASE0_FALLBACK_REPO/thirdparty/nydus/target/debug/nydusd"; do
    name=${tool_pair%%:*}
    src=${tool_pair#*:}
    if [[ ! -x $TOOLS/$name && -x $src ]]; then
      cp -a "$src" "$TOOLS/$name" >>"$logf" 2>&1
      rc=$?
      if [[ $rc -ne 0 ]]; then
        rm -f "$TOOLS/$name" >>"$logf" 2>&1 || true
        prep_failed "$rc" "copying tool $src -> $TOOLS/$name failed"
        return "$rc"
      fi
    fi
  done
  return 0
}

prepare_p0_rootfs() { # <logf>
  local logf=$1
  prep_reset
  local src=$P0_ROOTFS_SRC
  local marker="$P0/.p0-rootfs-source"
  local have=""
  [[ -f $marker ]] && have=$(cat "$marker" 2>/dev/null || true)
  if [[ $have == "$src" ]] && \
     [[ -x $P0/rootfs/bin/bash && -x $P0/rootfs/lib64/ld-linux-x86-64.so.2 && \
        -x $P0/rootfs/usr/bin/env && -x $P0/rootfs/usr/bin/sha256sum ]]; then
    return 0
  fi
  if [[ ! -x $src/bin/bash || ! -x $src/lib64/ld-linux-x86-64.so.2 || \
        ! -x $src/usr/bin/env || ! -x $src/usr/bin/sha256sum ]]; then
    prep_blocked "complete P0 rootfs source $src (needs bin/bash, lib64/ld-linux-x86-64.so.2, usr/bin/env, usr/bin/sha256sum)"
    return 2
  fi
  log "preflight: replacing P0 rootfs with complete rootfs $src"
  local rc=0
  rm -rf "$P0/rootfs" "$P0/rootfs-10x" "$P0/blobs" "$P0/blobs-10x" >>"$logf" 2>&1
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_failed "$rc" "removing stale P0 rootfs/blobs failed"
    return "$rc"
  fi
  rm -f "$P0/boot.rafs" "$P0/boot-workbench.rafs" \
        "$P0/boot-workbench-10x.rafs" "$P0/rootfs.ext4" >>"$logf" 2>&1
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_failed "$rc" "removing stale P0 RAFS/ext4 images failed"
    return "$rc"
  fi
  mkdir -p "$P0/rootfs" >>"$logf" 2>&1
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_failed "$rc" "creating $P0/rootfs failed"
    return "$rc"
  fi
  cp -a "$src/." "$P0/rootfs/" >>"$logf" 2>&1
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_failed "$rc" "copying complete rootfs $src -> $P0/rootfs failed"
    return "$rc"
  fi
  printf 'VERSION_1_ORIGINAL\n' > "$P0/rootfs/p0probe" 2>>"$logf"
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_failed "$rc" "writing $P0/rootfs/p0probe failed"
    return "$rc"
  fi
  chmod 644 "$P0/rootfs/p0probe" >>"$logf" 2>&1
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_failed "$rc" "chmod $P0/rootfs/p0probe failed"
    return "$rc"
  fi
  printf '%s\n' "$src" > "$marker" 2>>"$logf"
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_failed "$rc" "writing $marker failed"
    return "$rc"
  fi
  return 0
}

prepare_p0_kernel() { # <logf>
  local logf=$1
  prep_reset
  local host_kver guest_kver mod_ver rc=0
  host_kver=$(uname -r)
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_failed "$rc" "uname -r failed"
    return "$rc"
  fi
  if [[ ! -e $P0/vmlinuz ]]; then
    prep_blocked "P0/vmlinuz absent in $P0"
    return 2
  fi
  guest_kver=$(file -b "$P0/vmlinuz" 2>/dev/null \
    | grep -oE 'version [0-9][0-9.]*-[0-9]+-generic' | awk '{print $2}' | head -1)
  local mod="$P0/irfs2/lib/modules/virtiofs.ko"
  mod_ver=$(modinfo -F vermagic "$mod" 2>/dev/null | awk '{print $1}' || true)
  if [[ $guest_kver == "$host_kver" && $mod_ver == "$host_kver" ]]; then
    return 0
  fi
  log "preflight: P0 guest kernel/module ($guest_kver/$mod_ver) != host $host_kver; aligning"
  if [[ $guest_kver != "$host_kver" ]]; then
    local ksrc=${PHASE0_P0_KERNEL_SRC:-}
    local ktmp=""
    if [[ -n $ksrc && ! -r $ksrc ]]; then
      prep_blocked "PHASE0_P0_KERNEL_SRC=$ksrc is not readable"
      return 2
    fi
    if [[ -z $ksrc ]]; then
      if [[ -r /boot/vmlinuz-$host_kver ]]; then
        ksrc=/boot/vmlinuz-$host_kver
      else
        local deb=""
        deb=$(ls /var/cache/apt/archives/linux-image-${host_kver}_*.deb 2>/dev/null | head -1 || true)
        if [[ -n $deb ]]; then
          ktmp="$TOOLS/kernel-extract"
          rm -rf "$ktmp" >>"$logf" 2>&1
          rc=$?
          if [[ $rc -ne 0 ]]; then
            prep_failed "$rc" "cleaning kernel extraction dir $ktmp failed"
            return "$rc"
          fi
          mkdir -p "$ktmp" >>"$logf" 2>&1
          rc=$?
          if [[ $rc -ne 0 ]]; then
            prep_failed "$rc" "creating kernel extraction dir $ktmp failed"
            return "$rc"
          fi
          dpkg-deb -x "$deb" "$ktmp" >>"$logf" 2>&1
          rc=$?
          if [[ $rc -ne 0 ]]; then
            rm -rf "$ktmp" >>"$logf" 2>&1 || true
            prep_failed "$rc" "dpkg-deb -x $deb failed"
            return "$rc"
          fi
          ksrc="$ktmp/boot/vmlinuz-$host_kver"
          if [[ ! -r $ksrc ]]; then
            rm -rf "$ktmp" >>"$logf" 2>&1 || true
            prep_failed 1 "dpkg-deb -x $deb produced no readable $ksrc"
            return 1
          fi
        fi
      fi
    fi
    if [[ -z $ksrc || ! -r $ksrc ]]; then
      rm -rf "$ktmp" >>"$logf" 2>&1 || true
      prep_blocked "matching guest kernel vmlinuz-$host_kver unavailable (no readable /boot image, apt cache deb, or PHASE0_P0_KERNEL_SRC)"
      return 2
    fi
    cp "$ksrc" "$P0/vmlinuz.tmp" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      rm -f "$P0/vmlinuz.tmp" >>"$logf" 2>&1 || true
      rm -rf "$ktmp" >>"$logf" 2>&1 || true
      prep_failed "$rc" "copying guest kernel $ksrc -> $P0/vmlinuz failed"
      return "$rc"
    fi
    chmod 600 "$P0/vmlinuz.tmp" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      rm -f "$P0/vmlinuz.tmp" >>"$logf" 2>&1 || true
      rm -rf "$ktmp" >>"$logf" 2>&1 || true
      prep_failed "$rc" "chmod $P0/vmlinuz.tmp failed"
      return "$rc"
    fi
    mv "$P0/vmlinuz.tmp" "$P0/vmlinuz" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      rm -f "$P0/vmlinuz.tmp" >>"$logf" 2>&1 || true
      rm -rf "$ktmp" >>"$logf" 2>&1 || true
      prep_failed "$rc" "installing $P0/vmlinuz failed"
      return "$rc"
    fi
    rm -rf "$ktmp" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      prep_failed "$rc" "cleaning kernel extraction dir $ktmp failed"
      return "$rc"
    fi
    log "preflight: P0/vmlinuz updated to $host_kver"
  fi
  if [[ $mod_ver != "$host_kver" ]]; then
    local msrc=""
    msrc=$(find "/lib/modules/$host_kver" -name 'virtiofs.ko*' 2>/dev/null | head -1 || true)
    if [[ -z $msrc ]]; then
      prep_blocked "no virtiofs.ko module for host $host_kver under /lib/modules"
      return 2
    fi
    mkdir -p "$(dirname "$mod")" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      prep_failed "$rc" "creating $(dirname "$mod") failed"
      return "$rc"
    fi
    local mtmp="$TOOLS/virtiofs.ko.tmp"
    case "$msrc" in
      *.zst) zstd -dq -c "$msrc" > "$mtmp" 2>>"$logf" ;;
      *.xz)  xz -dc "$msrc" > "$mtmp" 2>>"$logf" ;;
      *.gz)  gzip -dc "$msrc" > "$mtmp" 2>>"$logf" ;;
      *)     cp "$msrc" "$mtmp" >>"$logf" 2>&1 ;;
    esac
    rc=$?
    if [[ $rc -ne 0 ]]; then
      rm -f "$mtmp" >>"$logf" 2>&1 || true
      prep_failed "$rc" "decompressing module $msrc failed"
      return "$rc"
    fi
    mv "$mtmp" "$mod" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      rm -f "$mtmp" >>"$logf" 2>&1 || true
      prep_failed "$rc" "installing $mod failed"
      return "$rc"
    fi
    log "preflight: P0/irfs2 virtiofs.ko updated to $host_kver from $msrc"
  fi
  return 0
}

prepare_p0_probes() { # <logf>
  local logf=$1
  prep_reset
  local p0fix="$P0/rootfs/p0fix"
  local changed=0 rc=0
  if [[ ! -e $p0fix/orig || ! -e $p0fix/hardlink || ! -L $p0fix/symlink || \
        ! -p $p0fix/fifo || ! -S $p0fix/sock ]]; then
    log "preflight: creating P0 p0fix probes in $p0fix"
    rm -rf "$p0fix" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      prep_failed "$rc" "removing stale $p0fix failed"
      return "$rc"
    fi
    mkdir -p "$p0fix" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      prep_failed "$rc" "creating $p0fix failed"
      return "$rc"
    fi
    (
      set -e
      cd "$p0fix" || exit 1
      printf 'payload\n' > orig
      ln orig hardlink
      ln -s orig symlink
      mkfifo fifo
      python3 -c 'import socket; socket.socket(socket.AF_UNIX).bind("sock")'
    ) >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      prep_failed "$rc" "creating P0 p0fix probes failed"
      return "$rc"
    fi
    changed=1
  fi
  local xattr_now
  xattr_now=$(python3 -c 'import os,sys
try: sys.stdout.write(os.getxattr(sys.argv[1], "user.gate2").decode())
except OSError: pass' "$p0fix/xattrprobe" 2>/dev/null || true)
  if [[ $xattr_now != "gate2-xattr-value" ]]; then
    log "preflight: preparing P0 p0fix xattr probe"
    printf 'xattr probe content\n' > "$p0fix/xattrprobe" 2>>"$logf"
    rc=$?
    if [[ $rc -ne 0 ]]; then
      prep_failed "$rc" "writing $p0fix/xattrprobe failed"
      return "$rc"
    fi
    python3 -c 'import os,sys; os.setxattr(sys.argv[1], "user.gate2", sys.argv[2].encode())' \
      "$p0fix/xattrprobe" "gate2-xattr-value" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      prep_failed "$rc" "setting user.gate2 xattr on $p0fix/xattrprobe failed"
      return "$rc"
    fi
    changed=1
  fi
  if [[ $changed == 1 && -f $P0/boot-workbench.rafs ]]; then
    log "preflight: P0 p0fix changed; removing stale $P0/boot-workbench.rafs to force repack"
    rm -f "$P0/boot-workbench.rafs" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      prep_failed "$rc" "removing stale $P0/boot-workbench.rafs failed"
      return "$rc"
    fi
  fi
  return 0
}

stage_preflight() {
  local logf="$LOGS/preflight.log"
  local rc=0
  : > "$logf" 2>/dev/null
  rc=$?
  if [[ $rc -ne 0 ]]; then
    write_status preflight FAIL "$rc" "cannot create preflight log $logf (rc=$rc)"
    return $?
  fi
  log "preflight: preparing $B"
  mkdir -p "$P0" "$SANDBOX_BASE" "$SOCKETS" "$TMP" "$OUT" "$EVIDENCE" >>"$logf" 2>&1
  rc=$?
  if [[ $rc -ne 0 ]]; then
    write_status preflight FAIL "$rc" "creating preflight directories failed (rc=$rc see $logf)"
    return $?
  fi
  if [[ ! -e $P0/vmlinuz ]]; then
    if [[ -d $P0_SRC ]]; then
      log "preflight: copying P0 fixture $P0_SRC -> $P0"
      cp -a "$P0_SRC/." "$P0/" >>"$logf" 2>&1
      rc=$?
      if [[ $rc -ne 0 ]]; then
        write_status preflight FAIL "$rc" "copying P0 fixture $P0_SRC -> $P0 failed (rc=$rc see $logf)"
        return $?
      fi
    else
      log "preflight: P0 source missing: $P0_SRC"
    fi
  fi
  if [[ $FC_FIXTURE == "$B/fixtures/fc-fixture" && \
        ! -e $FC_FIXTURE/fsdig8__pytest-5631/boot.rafs && -d $FC_FIXTURE_SRC ]]; then
    log "preflight: copying fc fixture $FC_FIXTURE_SRC -> $FC_FIXTURE"
    mkdir -p "$FC_FIXTURE" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      write_status preflight FAIL "$rc" "creating fc fixture dir $FC_FIXTURE failed (rc=$rc see $logf)"
      return $?
    fi
    cp -a "$FC_FIXTURE_SRC/." "$FC_FIXTURE/" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      write_status preflight FAIL "$rc" "copying fc fixture $FC_FIXTURE_SRC -> $FC_FIXTURE failed (rc=$rc see $logf)"
      return $?
    fi
  fi
  if [[ ! -x $P0/irfs2/bin/xattr_probe && -x $P0_SRC/irfs2/bin/xattr_probe ]]; then
    mkdir -p "$P0/irfs2/bin" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      write_status preflight FAIL "$rc" "creating $P0/irfs2/bin failed (rc=$rc see $logf)"
      return $?
    fi
    cp -a "$P0_SRC/irfs2/bin/xattr_probe" "$P0/irfs2/bin/xattr_probe" >>"$logf" 2>&1
    rc=$?
    if [[ $rc -ne 0 ]]; then
      write_status preflight FAIL "$rc" "copying xattr_probe $P0_SRC/irfs2/bin/xattr_probe failed (rc=$rc see $logf)"
      return $?
    fi
  fi
  mkdir -p "$P0/workbench/bin" >>"$logf" 2>&1
  rc=$?
  if [[ $rc -ne 0 ]]; then
    write_status preflight FAIL "$rc" "creating $P0/workbench/bin failed (rc=$rc see $logf)"
    return $?
  fi
  local b
  for b in sqlite3 mini_build exec_probe vfs_bench wfile; do
    if [[ -x $P0/rootfs/usr/local/bin/$b && ! -e $P0/workbench/bin/$b ]]; then
      cp -a "$P0/rootfs/usr/local/bin/$b" "$P0/workbench/bin/$b" >>"$logf" 2>&1
      rc=$?
      if [[ $rc -ne 0 ]]; then
        write_status preflight FAIL "$rc" "copying workbench binary $b failed (rc=$rc see $logf)"
        return $?
      fi
    fi
  done
  prepare_tools "$logf"
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_fail_report "$rc"
    return $?
  fi
  resolve_fc || true
  resolve_upstream_nydusd || true
  resolve_nydus_image || true
  [[ -n ${FC_BIN:-} ]] && export FC_BIN
  export_common_env

  # Complete the P0 fixture: gate9c/gate9d switch_root into the layer and
  # need a full rootfs (bash/loader/coreutils), the p0fix probe set and the
  # workbench RAFS image (gate3-init/bench corpus/probes) in addition to the
  # base boot.rafs. Missing prerequisites are BLOCKED; executed preparation
  # command failures are FAIL with their nonzero rc propagated to main.
  prepare_p0_rootfs "$logf"
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_fail_report "$rc"
    return $?
  fi
  prepare_p0_kernel "$logf"
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_fail_report "$rc"
    return $?
  fi
  prepare_p0_probes "$logf"
  rc=$?
  if [[ $rc -ne 0 ]]; then
    prep_fail_report "$rc"
    return $?
  fi
  if [[ -z ${NYDUS_IMAGE_BIN:-} || ! -x $NYDUS_IMAGE_BIN || ! -d $P0/rootfs/usr ]]; then
    write_status preflight BLOCKED 2 "missing prerequisite: cannot build workbench fixture: nydus-image=${NYDUS_IMAGE_BIN:-missing} or $P0/rootfs/usr missing"
    return 0
  fi
  log "preflight: ensuring workbench fixture under $P0"
  local wrc=0
  OUT="$P0" CARGO_TARGET_DIR="$TARGET" NYDUS_IMAGE_BIN="$NYDUS_IMAGE_BIN" \
    NYDUS_IMAGE="$NYDUS_IMAGE_BIN" \
    bash "$ROOT/scripts/build-workbench-fixture.sh" >>"$logf" 2>&1 || wrc=$?
  if [[ $wrc -ne 0 ]]; then
    write_status preflight FAIL "$wrc" "workbench fixture build failed rc=$wrc see $logf"
    return $?
  fi

  local kvm=0 uffd=0 docker_ok=0
  kvm_ok && kvm=1
  uffd_ok && uffd=1
  docker info >/dev/null 2>&1 && docker_ok=1
  {
    echo "timestamp=$(date -u +%FT%TZ)"
    echo "root=$ROOT"
    echo "base=$B"
    echo "git_head=$(git -C "$ROOT" rev-parse HEAD)"
    echo "git_status=$(git -C "$ROOT" status --short | tr '\n' ';')"
    echo "kernel=$(uname -r)"
    echo "cpus=$(nproc)"
    echo "mem_kb=$(awk '/MemTotal/{print $2}' /proc/meminfo)"
    echo "kvm_ok=$kvm"
    echo "uffd_ok=$uffd"
    echo "uffd_reason=$(uffd_reason)"
    echo "docker_ok=$docker_ok"
    echo "docker_images=$(docker images --format '{{.Repository}}:{{.Tag}}' 2>/dev/null | paste -sd, -)"
    echo "fc_bin=${FC_BIN:-missing}"
    echo "fc_fixture=$FC_FIXTURE"
    echo "fc_fixture_src=$FC_FIXTURE_SRC"
    echo "p0=$P0"
    echo "upstream_nydusd=${UPSTREAM_NYDUSD:-missing}"
    echo "nydus_image_bin=${NYDUS_IMAGE_BIN:-missing}"
    echo "measure_profile=$(bin_profile)"
  } > "$EVIDENCE/preflight.env"
  cp "$EVIDENCE/preflight.env" "$logf"
  if [[ $uffd != 1 ]]; then
    printf 'BLOCKED uffd: %s\n' "$(uffd_reason)" > "$EVIDENCE/uffd-blocker.txt"
  else
    printf 'AVAILABLE uffd\n' > "$EVIDENCE/uffd-blocker.txt"
  fi
  # binary hashes (configured roots + any built profile binaries)
  hash_files "$EVIDENCE/binary-hashes.txt" \
    "${FC_BIN:-}" \
    "$TARGET/debug/nydusd" "$TARGET/debug/memsnap" \
    "$TARGET/debug/store_dump" "$TARGET/debug/agentvfs-repo" \
    "$TARGET/release/nydusd" "$TARGET/release/memsnap" \
    "$TARGET/release/store_dump" "$TARGET/release/agentvfs-repo" \
    "${UPSTREAM_NYDUSD:-}" "${NYDUS_IMAGE_BIN:-}" "$TOOLS/cas-digest"
  # fixture hashes: key files plus deterministic tree manifests
  {
    hash_files /dev/stdout \
      "$P0/vmlinuz" "$P0/boot.rafs" "$P0/boot-workbench.rafs" \
      "$P0/irfs2/bin/busybox" "$P0/irfs2/bin/xattr_probe" \
      "$P0/irfs2/lib/modules/virtiofs.ko" "$P0/rootfs/p0probe" \
      "$P0/rootfs/p0fix/orig" "$P0/rootfs/p0fix/hardlink" \
      "$P0/rootfs/p0fix/xattrprobe" "$P0/workbench/bench.tar" \
      "$FC_FIXTURE/vmlinuz" "$FC_FIXTURE/irfs.cpio.gz" \
      "$FC_FIXTURE/fsdig8__pytest-5631/boot.rafs" \
      "$FC_FIXTURE/p162__mem/boot.rafs" \
      "$FC_FIXTURE_SRC/vmlinuz" "$FC_FIXTURE_SRC/irfs.cpio.gz" \
      "$FC_FIXTURE_SRC/fsdig8__pytest-5631/boot.rafs"
    hash_tree p0_rootfs "$P0/rootfs" /dev/stdout
    hash_tree p0_blobs "$P0/blobs" /dev/stdout
    hash_tree p0_irfs2 "$P0/irfs2" /dev/stdout
    hash_tree fc_fixture_rootfs "$FC_FIXTURE" /dev/stdout
  } > "$EVIDENCE/fixture-hashes.txt" 2>>"$logf"
  local missing=""
  local f
  for f in "$P0/vmlinuz" "$P0/boot.rafs" "$P0/boot-workbench.rafs" \
           "$P0/irfs2/bin/busybox" "$P0/irfs2/bin/xattr_probe" \
           "$P0/irfs2/lib/modules/virtiofs.ko" "$P0/rootfs/p0probe" \
           "$P0/rootfs/p0fix/orig" "$P0/rootfs/p0fix/hardlink" \
           "$P0/rootfs/p0fix/xattrprobe" "$P0/workbench/bench.tar"; do
    [[ -e $f ]] || missing="$missing $f"
  done
  [[ -L $P0/rootfs/p0fix/symlink ]] || missing="$missing $P0/rootfs/p0fix/symlink"
  [[ -p $P0/rootfs/p0fix/fifo ]] || missing="$missing $P0/rootfs/p0fix/fifo"
  [[ -S $P0/rootfs/p0fix/sock ]] || missing="$missing $P0/rootfs/p0fix/sock"
  [[ -n $(ls -A "$P0/blobs" 2>/dev/null) ]] || missing="$missing $P0/blobs(empty)"
  for f in "$FC_FIXTURE/fsdig8__pytest-5631/boot.rafs" \
           "$FC_FIXTURE/$GATE14_INSTANCE/boot.rafs" \
           "$FC_FIXTURE/irfs.cpio.gz" "$FC_FIXTURE/vmlinuz"; do
    [[ -e $f ]] || missing="$missing $f"
  done
  if [[ -z ${FC_BIN:-} || ! -x ${FC_BIN:-} ]]; then
    missing="$missing firecracker-binary"
  fi
  if [[ -n $missing ]]; then
    write_status preflight BLOCKED 2 "missing:$missing"
    return 0
  fi
  write_status preflight PASS 0 "kvm=$kvm uffd=$uffd docker=$docker_ok fixture-ok"
  return 0
}

stage_contract() {
  local logf="$LOGS/contract.log"
  log "contract: cargo test -p agentvfs --test sandbox_runtime --locked"
  local rc=0
  (cd "$ROOT" && cargo test -p agentvfs --test sandbox_runtime --locked) \
    >"$logf" 2>&1 || rc=$?
  {
    echo "command=cargo test -p agentvfs --test sandbox_runtime --locked"
    echo "rc=$rc"
    grep -E '^test result:' "$logf" || true
  } > "$EVIDENCE/contract-summary.txt"
  find "$ROOT/src/agentvfs/tests/sandbox_runtime/fixtures" -type f -print0 \
    | sort -z | xargs -0 sha256sum > "$EVIDENCE/contract-fixtures.sha256" 2>/dev/null || true
  if [[ $rc -eq 0 && $(grep -cE '^test result: ok\. [1-9]' "$logf") -gt 0 ]]; then
    local summary
    summary=$(grep -E '^test result:' "$logf" | tail -1)
    write_status contract PASS 0 "$summary"
  else
    write_status contract FAIL "$rc" "see $logf"
  fi
}

stage_rust() {
  local logf="$LOGS/rust.log"
  log "rust: cargo test -p agentvfs --locked"
  local rc=0
  (cd "$ROOT" && cargo test -p agentvfs --locked) >"$logf" 2>&1 || rc=$?
  local summary
  summary=$(grep -E '^test result:' "$logf" | tail -1 || true)
  local passed failed ignored
  passed=$(grep -oE 'test result: [a-zA-Z]+\. [0-9]+ passed' "$logf" \
           | grep -oE '[0-9]+' | awk '{s+=$1} END{print s+0}')
  failed=$(grep -oE '[0-9]+ failed' "$logf" | awk '{s+=$1} END{print s+0}')
  ignored=$(grep -oE '[0-9]+ ignored' "$logf" | awk '{s+=$1} END{print s+0}')
  local note="passed=$passed failed=$failed ignored=$ignored"
  if [[ $rc -ne 0 ]]; then
    local nf_log="$LOGS/rust-nofailfast.log"
    local nrc=0
    (cd "$ROOT" && cargo test -p agentvfs --locked --no-fail-fast) \
      >"$nf_log" 2>&1 || nrc=$?
    local npassed nfailed nignored
    npassed=$(grep -oE 'test result: [a-zA-Z]+\. [0-9]+ passed' "$nf_log" \
              | grep -oE '[0-9]+' | awk '{s+=$1} END{print s+0}')
    nfailed=$(grep -oE '[0-9]+ failed' "$nf_log" | awk '{s+=$1} END{print s+0}')
    nignored=$(grep -oE '[0-9]+ ignored' "$nf_log" | awk '{s+=$1} END{print s+0}')
    note="$note; no-fail-fast: passed=$npassed failed=$nfailed ignored=$nignored rc=$nrc"
    local failed_tests
    failed_tests=$(grep -E '^test .* FAILED$' "$nf_log" \
      | sed 's/^test //;s/ \.\.\. FAILED$//' | paste -sd, -)
    note="$note; failed-tests=${failed_tests:-none}"
    if grep -q '/dev/userfaultfd' "$nf_log"; then
      note="$note; uffd-blocked=1"
    fi
    if grep -q 'SUN_LEN' "$nf_log"; then
      note="$note; sun-len-tmpdir=1"
    fi
  fi
  {
    echo "command=cargo test -p agentvfs --locked"
    echo "rc=$rc"
    echo "$note"
    echo "summary=$summary"
    grep -E '^test result:|^error: ' "$logf" || true
  } > "$EVIDENCE/rust-summary.txt"
  if [[ $rc -eq 0 ]]; then
    write_status rust PASS 0 "$note"
  else
    write_status rust FAIL "$rc" "$note (see $logf)"
  fi
}

stage_clippy() {
  local logf="$LOGS/clippy.log"
  local clippy_target=${PHASE0_CLIPPY_TARGET:-$B/target-clippy}
  log "clippy: cargo clippy --workspace --locked -- -D warnings (target=$clippy_target)"
  if [[ ${PHASE0_CLIPPY_CLEAN:-1} == 1 ]]; then
    rm -rf "$clippy_target"
  fi
  local rc=0
  (cd "$ROOT" && CARGO_TARGET_DIR="$clippy_target" \
    cargo clippy --workspace --locked -- -D warnings) \
    >"$logf" 2>&1 || rc=$?
  local warnings diag_warnings errors
  warnings=$(grep -cE '^warning:' "$logf" || true)
  diag_warnings=$(grep -E '^warning: ' "$logf" | grep -vcE '^warning: `' || true)
  errors=$(grep -cE '^error:' "$logf" || true)
  {
    echo "command=CARGO_TARGET_DIR=$clippy_target cargo clippy --workspace --locked -- -D warnings"
    echo "target_dir=$clippy_target"
    echo "clean_target=$([[ ${PHASE0_CLIPPY_CLEAN:-1} == 1 ]] && echo yes || echo no)"
    echo "rc=$rc"
    echo "warning_diagnostics=$diag_warnings"
    echo "warning_lines=$warnings"
    echo "error_lines=$errors"
    grep -E '^warning:|^error:|generated .* warning' "$logf" || true
  } > "$EVIDENCE/clippy-summary.txt"
  if [[ $rc -eq 0 ]]; then
    write_status clippy PASS 0 "warnings=$diag_warnings errors=$errors (fresh=$clippy_target)"
  else
    write_status clippy FAIL "$rc" "warnings=$diag_warnings errors=$errors (see $logf)"
  fi
}

stage_build() {
  local logf="$LOGS/build.log"
  : > "$logf"
  local rc=0
  log "build: debug agentvfs-repo/memsnap/store_dump + nydusd"
  (
    cd "$ROOT" || exit 1
    cargo build -p agentvfs --locked --bin agentvfs-repo --bin memsnap \
      --bin store_dump >>"$logf" 2>&1 &&
    cargo build -p nydusd --locked >>"$logf" 2>&1
  ) || rc=$?
  local rrc=0
  if [[ $PHASE0_BUILD_RELEASE == 1 ]]; then
    log "build: release agentvfs-repo/memsnap/store_dump + nydusd"
    (
      cd "$ROOT" || exit 1
      cargo build --release --locked -p nydusd >>"$logf" 2>&1 &&
      cargo build --release --locked -p agentvfs --bin agentvfs-repo \
        --bin memsnap --bin store_dump >>"$logf" 2>&1
    ) || rrc=$?
  fi
  # refresh binary hashes
  hash_files "$EVIDENCE/binary-hashes.txt" \
    "${FC_BIN:-}" \
    "$TARGET/debug/nydusd" "$TARGET/debug/memsnap" \
    "$TARGET/debug/store_dump" "$TARGET/debug/agentvfs-repo" \
    "$TARGET/release/nydusd" "$TARGET/release/memsnap" \
    "$TARGET/release/store_dump" "$TARGET/release/agentvfs-repo" \
    "${UPSTREAM_NYDUSD:-}" "${NYDUS_IMAGE_BIN:-}" "$TOOLS/cas-digest"
  if [[ $rc -eq 0 && $rrc -eq 0 ]]; then
    write_status build PASS 0 "debug/release binaries in $TARGET (release=$PHASE0_BUILD_RELEASE)"
  else
    write_status build FAIL "$rc/$rrc" "debug_rc=$rc release_rc=$rrc see $logf"
  fi
}

run_host_test() { # <name> <cmd...>
  local name=$1; shift
  local logf="$LOGS/host-$name.log"
  local rc=0
  (cd "$ROOT" && "$@") >"$logf" 2>&1 || rc=$?
  local tail_line
  tail_line=$(tail -1 "$logf" 2>/dev/null || true)
  printf '%s\t%s\t%s\t%s\n' "$name" "$rc" "$tail_line" "$logf" \
    >> "$EVIDENCE/host-tests.tsv"
  log "host: $name rc=$rc ${tail_line}"
  return $rc
}

stage_host() {
  : > "$EVIDENCE/host-tests.tsv"
  local rc=0
  log "host: Python host tests (no KVM/UFFD required except noted)"
  run_host_test phase0_measure_test \
    python3 benchmarks/agent-state/phase0_measure_test.py || rc=1
  run_host_test fc_checkpoint_test \
    python3 benchmarks/agent-state/fc_checkpoint_test.py || rc=1
  run_host_test fork_suffix_test \
    python3 benchmarks/agent-state/fork_suffix_test.py || rc=1
  run_host_test wedge_scan_test \
    python3 benchmarks/agent-state/wedge_scan_test.py || rc=1
  run_host_test fixture_freshness_test \
    python3 benchmarks/agent-state/fixture_freshness_test.py || rc=1
  (cd "$ROOT" && gcc -static -O2 -o "$TMP/rbapply" benchmarks/agent-state/rbapply.c) \
    >"$LOGS/host-rbapply-build.log" 2>&1 || rc=1
  if [[ -x $TMP/rbapply ]]; then
    export RBAPPLY="$TMP/rbapply"
    run_host_test rbapply_test \
      python3 benchmarks/agent-state/rbapply_test.py || rc=1
    unset RBAPPLY
  else
    printf '%s\t%s\t%s\t%s\n' rbapply_test FAIL 1 "rbapply build failed" \
      "$LOGS/host-rbapply-build.log" >> "$EVIDENCE/host-tests.tsv"
    rc=1
  fi
  # static script syntax checks for the gate chain this runner drives
  local syn_log="$LOGS/host-bash-n.log" syn_rc=0
  local s
  for s in gate49-sandbox-runtime-phase0.sh gate31-mixed-sandbox.sh \
           gate35-live-merge-back.sh gate38-real-sandbox-scale.sh \
           gate9c-firecracker.sh gate9d-fc-memcow.sh \
           gate9e-fc-crosshost.sh gate14-agent-state-matrix.sh \
           build-workbench-fixture.sh gate9-memsnap.sh; do
    [[ -f $ROOT/scripts/$s ]] || continue
    bash -n "$ROOT/scripts/$s" >>"$syn_log" 2>&1 || syn_rc=1
  done
  printf '%s\t%s\t%s\t%s\n' bash_n "$syn_rc" "bash -n gate scripts" "$syn_log" \
    >> "$EVIDENCE/host-tests.tsv"
  [[ $syn_rc -eq 0 ]] || rc=1
  local blocked
  blocked=$(awk -F'\t' '$2=="BLOCKED"{print $1}' "$EVIDENCE/host-tests.tsv" | paste -sd, -)
  if [[ $rc -eq 0 && -n $blocked ]]; then
    write_status host PARTIAL 0 "all runnable host tests pass; blocked=$blocked"
  elif [[ $rc -eq 0 ]]; then
    write_status host PASS 0 "all host tests pass"
  else
    write_status host FAIL 1 "see $EVIDENCE/host-tests.tsv"
  fi
}

run_simple_gate() { # <stage> <script> <pass_pattern> <skip_pattern>
  local stage=$1 script=$2 pass_pat=$3 skip_pat=$4
  local logf="$LOGS/$stage.log"
  local gdir="$OUT/$stage"
  rm -rf "$gdir"
  mkdir -p "$gdir"
  if ! kvm_ok; then
    write_status "$stage" BLOCKED 2 "KVM missing or not rw"
    return
  fi
  local rc=0
  log "$stage: OUT=$gdir P0=$P0 FC_BIN=${FC_BIN:-} bash $script"
  (
    cd "$ROOT" || exit 1
    OUT="$gdir" P0="$P0" FC_BIN="${FC_BIN:-}" BUILD_PROFILE=debug \
      CARGO_TARGET_DIR="$TARGET" TMPDIR="$TMP" \
      PYTHONDONTWRITEBYTECODE=1 \
      AGENTVFS_GATE_SOCKET_ROOT="$SOCKETS" \
      bash "$script"
  ) >"$logf" 2>&1 || rc=$?
  if [[ $rc -eq 0 ]] && grep -qE "$pass_pat" "$logf"; then
    local last
    last=$(grep -E "$pass_pat" "$logf" | tail -1)
    write_status "$stage" PASS 0 "$last"
  elif grep -qE "$skip_pat" "$logf"; then
    write_status "$stage" BLOCKED "$rc" "$(grep -E "$skip_pat" "$logf" | tail -1)"
  else
    write_status "$stage" FAIL "$rc" "see $logf"
  fi
}

stage_gate31() {
  run_simple_gate gate31 scripts/gate31-mixed-sandbox.sh \
    'GATE31_MIXED_PASS \(' 'GATE31_MIXED_SKIP'
}

stage_gate35() {
  run_simple_gate gate35 scripts/gate35-live-merge-back.sh \
    'GATE35_PASS \(' 'GATE35_SKIP'
}

stage_gate38() {
  run_simple_gate gate38 scripts/gate38-real-sandbox-scale.sh \
    'GATE38_PASS' 'GATE38_SKIP'
}

record_uffd_blocked_gate() { # <stage> [extra]
  local stage=$1 extra=${2:-}
  local logf="$LOGS/$stage.log"
  {
    echo "BLOCKED: $(uffd_reason)"
    [[ -n $extra ]] && echo "$extra"
    echo "The gate was not executed; no PASS is claimed."
  } > "$logf"
  write_status "$stage" BLOCKED 2 "$(uffd_reason)${extra:+; $extra}"
}

stage_gate9c() {
  if ! kvm_ok; then
    write_status gate9c BLOCKED 2 "KVM missing or not rw"
    return
  fi
  if [[ ${PHASE0_SKIP_GATE9C:-0} == 1 ]]; then
    write_status gate9c BLOCKED 2 "PHASE0_SKIP_GATE9C=1"
    return
  fi
  if ! uffd_ok; then
    record_uffd_blocked_gate gate9c "gate9c regression r1/r2 invoke cargo test -p agentvfs and clippy; its P0 workbench fixture is not built in this blocked run"
    return
  fi
  if ! resolve_upstream_nydusd || ! resolve_nydus_image; then
    write_status gate9c BLOCKED 2 "missing upstream nydusd or nydus-image for workbench fixture"
    return
  fi
  export UPSTREAM_NYDUSD NYDUS_IMAGE_BIN
  local logf="$LOGS/gate9c.log"
  local gdir="$OUT/gate9c"
  rm -rf "$gdir"
  mkdir -p "$gdir"
  local rc=0
  log "gate9c: OUT=$gdir P0=$P0 FC_BIN=${FC_BIN:-} bash scripts/gate9c-firecracker.sh"
  (
    cd "$ROOT" || exit 1
    OUT="$gdir" P0="$P0" FC_BIN="${FC_BIN:-}" \
      CARGO_TARGET_DIR="$TARGET" TMPDIR="$TMP" \
      PYTHONDONTWRITEBYTECODE=1 \
      UPSTREAM_NYDUSD="$UPSTREAM_NYDUSD" NYDUS_IMAGE_BIN="$NYDUS_IMAGE_BIN" \
      bash scripts/gate9c-firecracker.sh
  ) >"$logf" 2>&1 || rc=$?
  if [[ $rc -eq 0 ]] && grep -q 'GATE9C_PASS (' "$logf"; then
    write_status gate9c PASS 0 "$(grep 'GATE9C_PASS (' "$logf" | tail -1)"
  elif grep -q 'GATE9C_SKIP' "$logf"; then
    write_status gate9c BLOCKED "$rc" "$(grep 'GATE9C_SKIP' "$logf" | tail -1)"
  else
    write_status gate9c FAIL "$rc" "see $logf"
  fi
}

stage_gate9d() {
  if ! kvm_ok; then
    write_status gate9d BLOCKED 2 "KVM missing or not rw"
    return
  fi
  if ! uffd_ok; then
    record_uffd_blocked_gate gate9d
    return
  fi
  local logf="$LOGS/gate9d.log"
  local gdir="$OUT/gate9d"
  rm -rf "$gdir"
  mkdir -p "$gdir"
  local rc=0
  log "gate9d: OUT=$gdir P0=$P0 FC_BIN=${FC_BIN:-} bash scripts/gate9d-fc-memcow.sh"
  (
    cd "$ROOT" || exit 1
    OUT="$gdir" P0="$P0" FC_BIN="${FC_BIN:-}" BUILD_PROFILE=debug \
      CARGO_TARGET_DIR="$TARGET" TMPDIR="$TMP" \
      PYTHONDONTWRITEBYTECODE=1 \
      bash scripts/gate9d-fc-memcow.sh
  ) >"$logf" 2>&1 || rc=$?
  if [[ $rc -eq 0 ]] && grep -q 'GATE9D_PASS (' "$logf"; then
    write_status gate9d PASS 0 "$(grep 'GATE9D_PASS (' "$logf" | tail -1)"
  elif grep -qE 'userfaultfd not accessible|GATE9D_SKIP' "$logf"; then
    write_status gate9d BLOCKED "$rc" "$(grep -E 'userfaultfd not accessible|GATE9D_SKIP' "$logf" | tail -1)"
  else
    write_status gate9d FAIL "$rc" "see $logf"
  fi
}

stage_gate9e() {
  if ! kvm_ok; then
    write_status gate9e BLOCKED 2 "KVM missing or not rw"
    return
  fi
  if ! uffd_ok; then
    record_uffd_blocked_gate gate9e
    return
  fi
  if ! docker info >/dev/null 2>&1; then
    write_status gate9e BLOCKED 2 "docker daemon unusable"
    return
  fi
  local dlog="$LOGS/gate9e-docker-pull.log"
  : > "$dlog" 2>/dev/null || true
  local img failed_img="" failed_tail
  for img in "${GATE9E_DOCKER_IMAGES[@]}"; do
    if docker image inspect "$img" >/dev/null 2>&1; then
      continue
    fi
    log "gate9e: pulling missing docker image $img"
    if ! docker pull "$img" >> "$dlog" 2>&1; then
      failed_img=$img
      break
    fi
  done
  {
    for img in "${GATE9E_DOCKER_IMAGES[@]}"; do
      printf '%s\t%s\n' "$img" \
        "$(docker image inspect -f '{{.Id}}' "$img" 2>/dev/null || echo MISSING)"
    done
  } > "$EVIDENCE/gate9e-docker-images.txt"
  if [[ -n $failed_img ]]; then
    failed_tail=$(tail -n 2 "$dlog" 2>/dev/null | tr '\n' ' ' | sed 's/[[:space:]]*$//' || true)
    write_status gate9e BLOCKED 2 "docker pull failed for $failed_img: ${failed_tail:-see $dlog}"
    return
  fi
  local missing_imgs=""
  for img in "${GATE9E_DOCKER_IMAGES[@]}"; do
    docker image inspect "$img" >/dev/null 2>&1 || missing_imgs="$missing_imgs $img"
  done
  if [[ -n $missing_imgs ]]; then
    write_status gate9e BLOCKED 2 "docker blocked: missing images$missing_imgs"
    return
  fi
  local regress=${PHASE0_GATE9E_REGRESS:-1}
  if [[ $regress == 1 && ! -f $ROOT/thirdparty/firecracker/Cargo.toml ]]; then
    write_status gate9e BLOCKED 2 "thirdparty/firecracker submodule not initialized (required by gate9e nested r5)"
    return
  fi
  local logf="$LOGS/gate9e.log"
  local gdir="$OUT/gate9e"
  rm -rf "$gdir"
  mkdir -p "$gdir"
  local rc=0
  log "gate9e: OUT=$gdir P0=$P0 FC_BIN=${FC_BIN:-} REGRESS=$regress bash scripts/gate9e-fc-crosshost.sh"
  (
    cd "$ROOT" || exit 1
    OUT="$gdir" P0="$P0" FC_BIN="${FC_BIN:-}" \
      GATE9E_REGRESS="$regress" \
      CARGO_TARGET_DIR="$TARGET" TMPDIR="$TMP" \
      PYTHONDONTWRITEBYTECODE=1 \
      bash scripts/gate9e-fc-crosshost.sh
  ) >"$logf" 2>&1 || rc=$?
  if [[ $rc -eq 0 ]] && grep -q 'GATE9E_PASS' "$logf"; then
    write_status gate9e PASS 0 "$(grep 'GATE9E_PASS' "$logf" | tail -1)"
  else
    write_status gate9e FAIL "$rc" "see $logf"
  fi
}

stage_gate14() {
  if ! kvm_ok; then
    write_status gate14 BLOCKED 2 "KVM missing or not rw"
    return
  fi
  if ! uffd_ok; then
    record_uffd_blocked_gate gate14 "agentvfs-fc prepare requires /dev/userfaultfd before any cell"
    return
  fi
  local g14_inst=$GATE14_INSTANCE
  if [[ ! -e $FC_FIXTURE/$g14_inst/boot.rafs ]]; then
    write_status gate14 BLOCKED 2 "fixture missing: $FC_FIXTURE/$g14_inst/boot.rafs"
    return
  fi
  local logf="$LOGS/gate14.log"
  local gdir="$OUT/gate14"
  rm -rf "$gdir"
  mkdir -p "$gdir"
  local rc=0
  # gate14's harness resolves its default frozen trajectory inside the repo
  # worktree. Synthetic/extra instance trajectories (e.g. p162__mem) live in
  # the external MEASURE_FROZEN dir; when the repo worktree lacks one, stage a
  # byte-identical gate14+harness copy under the evidence root (symlinked
  # benchmark files, external frozen symlink) so the script's REPO resolves
  # there without writing into the repository.
  local g14_root="$ROOT"
  local g14_script="$ROOT/scripts/gate14-agent-state-matrix.sh"
  local frozen_repo="$ROOT/benchmarks/trajectory-gen/frozen/$g14_inst.steps.jsonl"
  local frozen_ext="$MEASURE_FROZEN/$g14_inst.steps.jsonl"
  if [[ ! -e $frozen_repo && -e $frozen_ext ]]; then
    local shadow="$gdir/shadow-repo"
    rm -rf "$shadow"
    mkdir -p "$shadow/scripts" "$shadow/benchmarks/agent-state" \
             "$shadow/benchmarks/trajectory-gen/frozen"
    cp "$ROOT/scripts/gate14-agent-state-matrix.sh" \
       "$shadow/scripts/gate14-agent-state-matrix.sh"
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
    ln -s "$frozen_ext" "$shadow/benchmarks/trajectory-gen/frozen/$g14_inst.steps.jsonl"
    g14_root="$shadow"
    g14_script="$shadow/scripts/gate14-agent-state-matrix.sh"
    log "gate14: repo frozen missing $g14_inst.steps.jsonl; using external $frozen_ext via shadow root $shadow"
  fi
  log "gate14: single legacy cell ${g14_inst} linear (UFFD available)"
  (
    cd "$g14_root" || exit 1
    OUT="$gdir" GATE14_SKIP_REGRESSION=1 GATE14_RUNS=1 GATE14_VERIF=0 \
      GATE14_INSTANCES="$g14_inst" GATE14_ARMS=agentvfs-fc \
      GATE14_SHAPES=linear \
      AGENTVFS_FC_DAX="${PHASE0_MEASURE_DAX:-0}" \
      AGENTVFS_FC_DAX_SHARED_CACHE="${PHASE0_MEASURE_DAX_SHARED_CACHE:-0}" \
      CARGO_TARGET_DIR="$TARGET" TMPDIR="$TMP" \
      PYTHONDONTWRITEBYTECODE=1 \
      bash "$g14_script"
  ) >"$logf" 2>&1 || rc=$?
  if [[ $rc -eq 0 ]] && grep -q 'GATE14_PASS' "$logf"; then
    write_status gate14 PASS 0 "$(grep 'GATE14_PASS' "$logf" | tail -1)"
  else
    write_status gate14 FAIL "$rc" "see $logf"
  fi
}

stage_gates() {
  log "gates: running KVM baseline matrix"
  local overall=0 rc=0 fn
  for fn in stage_gate31 stage_gate35 stage_gate38 stage_gate9c \
            stage_gate9d stage_gate9e stage_gate14; do
    "$fn"
    rc=$?
    if [[ $rc -ne 0 && $overall -eq 0 ]]; then overall=$rc; fi
  done
  return "$overall"
}

measure_restore_mode() {
  if uffd_ok; then
    echo "${PHASE0_MEASURE_RESTORE:-uffd}"
  else
    echo file
  fi
}

measure_verify() { # <evidence> <mode> <out_json>
  local ev=$1 mode=$2 outj=$3
  EV="$ev" MODE="$mode" OUT="$outj" CELL_DIR="$CELL_DIR" python3 - <<'PY'
import json, os, sys
from pathlib import Path
ev_path = Path(os.environ["EV"])
mode = os.environ["MODE"]
out_path = Path(os.environ["OUT"])
cell_dir = Path(os.environ.get("CELL_DIR", ""))
checks = []
errors = []
nonzero_roles = []
def check(name, ok, detail=""):
    checks.append({"name": name, "ok": bool(ok), "detail": detail})
    if not ok:
        errors.append(f"{name}: {detail}")

if not ev_path.is_file():
    check("evidence_file", False, f"missing {ev_path}")
    doc = {}
else:
    doc = json.loads(ev_path.read_text())
    check("evidence_file", True, str(ev_path))

check("schema_version", doc.get("schema_version") == "phase0-evidence-v1",
      str(doc.get("schema_version")))
check("kind_legacy_baseline", doc.get("kind") == "legacy_baseline",
      str(doc.get("kind")))
check("runtime_path_false", doc.get("runtime_path_evidence") is False,
      str(doc.get("runtime_path_evidence")))
labels = doc.get("labels") or {}
check("labels_restore_mode", labels.get("restore_mode") == mode,
      f"want={mode} got={labels.get('restore_mode')}")
check("labels_ckpt_mode", bool(labels.get("ckpt_mode")),
      str(labels.get("ckpt_mode")))
check("performance_claim_none", doc.get("improvement_claimed") is False,
      str(doc.get("improvement_claimed")))
prov = doc.get("provenance") or {}
gitp = prov.get("git") or {}
bins = prov.get("binaries") or {}
fixtures = prov.get("fixtures") or {}
check("provenance_git_head", bool(gitp.get("head") or gitp.get("rev")),
      json.dumps(gitp)[:200])
bin_hashes = [k for k, v in bins.items()
              if isinstance(v, dict) and v.get("sha256")]
check("provenance_binary_hashes", len(bin_hashes) >= 3,
      f"hashed={bin_hashes}")
fix_hashes = [k for k, v in fixtures.items()
              if isinstance(v, dict) and (v.get("sha256") or v.get("files"))]
check("provenance_fixture_hashes", len(fix_hashes) >= 1,
      f"hashed={fix_hashes}")
prep = doc.get("prepare") or {}
phases = prep.get("phases_us") or prep.get("phases") or {}
check("prepare_present", bool(prep), f"keys={sorted(prep)[:10]}")
check("prepare_total", (prep.get("total_us") or 0) > 0 or (prep.get("prepare_s") or 0) > 0,
      f"prepare_s={prep.get('prepare_s')} total_us={prep.get('total_us')}")
need_phases = ["fixture_check", "uffd_check", "sandbox_setup", "cfg_write"]
missing_phases = [p for p in need_phases if p not in phases]
check("prepare_phase_decomposition", not missing_phases,
      f"phases={sorted(phases)} missing={missing_phases}")
events_sec = doc.get("phase0_events") or {}
check("phase0_events", (events_sec.get("event_count") or 0) > 0,
      f"event_count={events_sec.get('event_count')}")
verbs = doc.get("verbs") or []
check("verbs_present", len(verbs) >= 1, f"verbs={len(verbs)}")
checkpoint_verbs = [v for v in verbs if v.get("verb") == "checkpoint"]
check("checkpoint_verbs_present", len(checkpoint_verbs) >= 1,
      f"checkpoints={len(checkpoint_verbs)}")
pause_ok = 0
pause_detail = []
for v in checkpoint_verbs:
    p = v.get("pause") or {}
    full = p.get("full_pause_window_us")
    paused = p.get("paused_interval_us")
    br = p.get("breakdown_us") or p.get("breakdown") or {}
    ok = isinstance(full, (int, float)) and full > 0 and \
         isinstance(paused, (int, float)) and paused > 0 and \
         bool(br)
    if ok:
        pause_ok += 1
    pause_detail.append({"label": v.get("label"), "full": full,
                         "paused": paused, "breakdown_keys": sorted(br)})
check("pause_window_fields", pause_ok == len(checkpoint_verbs) and pause_ok > 0,
      json.dumps(pause_detail)[:600])
watch = doc.get("watcher") or {}
watch_verbs = [v for v in verbs if v.get("watch")]
check("watcher_fields", bool(watch) and len(watch_verbs) >= 1,
      f"watcher_keys={sorted(watch)[:10]} verbs_with_watch={len(watch_verbs)}")
if watch_verbs:
    w = watch_verbs[0]["watch"]
    check("watcher_verb_detail", bool(w), json.dumps(w)[:300])
store_opens = doc.get("store_opens") or {}
opens_count = store_opens.get("count")
if opens_count is None:
    opens_count = store_opens.get("total_opens")
check("store_open_fields", isinstance(opens_count, (int, float)) and opens_count > 0,
      json.dumps(store_opens)[:400])
check("split_legs_field", "split_legs" in doc,
      str(doc.get("split_legs"))[:200])
pss = doc.get("pss") or {}
check("pss_available", pss.get("available") is True,
      f"available={pss.get('available')} sample_file={pss.get('sample_file')}")
summary = pss
if "role_peaks" not in summary:
    summary = pss.get("summary") or pss.get("summary_data") or {}
    if not summary and pss.get("summary_file"):
        p = Path(pss["summary_file"])
        if not p.is_absolute():
            p = cell_dir / p
        if p.is_file():
            summary = json.loads(p.read_text())
sample_count = summary.get("sample_count") or pss.get("sample_count") or 0
check("pss_samples", sample_count > 0, f"sample_count={sample_count}")
role_peaks = summary.get("role_peaks") or pss.get("role_peaks") or {}
canonical = ["firecracker", "nydusd", "memsnap", "server",
             "uvm-ublk-daemon", "agentvfs-repo"]
check("pss_canonical_roles", all(r in role_peaks for r in canonical),
      f"roles={sorted(role_peaks)}")
nonzero_roles = sorted(r for r, v in role_peaks.items()
                       if isinstance(v, dict) and (v.get("pss_bytes") or 0) > 0)
check("pss_observed_roles", bool(nonzero_roles),
      f"nonzero={nonzero_roles} peaks={ {r: role_peaks[r].get('pss_bytes') for r in role_peaks} }")
total_peak = summary.get("total_peak") or pss.get("total_peak") or {}
check("pss_total_peak", (total_peak.get("pss_bytes") or 0) > 0,
      json.dumps(total_peak)[:200])
sample_file = pss.get("sample_file") or pss.get("samples_file")
check("pss_sample_file", bool(sample_file), str(sample_file))
# process detail (first non-empty sample)
proc_detail = None
if sample_file:
    sp = Path(sample_file)
    if not sp.is_absolute():
        sp = cell_dir / sp
    if sp.is_file():
        for line in sp.read_text().splitlines():
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if row.get("processes"):
                proc_detail = row["processes"]
                break
check("pss_process_detail",
      bool(proc_detail) and all("pid" in x and "ppid" in x and "role" in x
                                for x in proc_detail),
      json.dumps((proc_detail or [])[:3])[:300])
check("parse_errors_empty", not doc.get("parse_errors"),
      json.dumps(doc.get("parse_errors"))[:300])
result = {
    "evidence": str(ev_path),
    "mode": mode,
    "ok": not errors,
    "checks": checks,
    "errors": errors,
    "observed_roles": nonzero_roles,
}
out_path.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
print(json.dumps({"ok": result["ok"], "checks": len(checks),
                  "errors": errors}, indent=2))
sys.exit(0 if result["ok"] else 1)
PY
}

stage_measure() {
  local mode; mode=$(measure_restore_mode)
  local profile; profile=$(bin_profile)
  export PHASE0_MEASURE_PROFILE=$profile
  export_common_env
  local logf="$LOGS/measure.log"
  local ev="$EVIDENCE/phase0-measure-cell.json"
  local fields="$EVIDENCE/phase0-fields-check.json"
  if [[ ! -e $FC_FIXTURE/$MEASURE_INSTANCE/boot.rafs ]]; then
    write_status measure BLOCKED 2 "fixture missing: $FC_FIXTURE/$MEASURE_INSTANCE/boot.rafs"
    return
  fi
  if [[ ! -x $AGENTVFS_NYDUSD_BIN || ! -x $AGENTVFS_MEMSNAP_BIN || \
        ! -x $AGENTVFS_STORE_DUMP_BIN ]]; then
    write_status measure BLOCKED 2 "binaries missing for profile=$profile in $TARGET"
    return
  fi
  local outdir="$OUT/measure-cell"
  rm -rf "$outdir"
  log "measure: instance=$MEASURE_INSTANCE shape=$MEASURE_SHAPE mode=$mode profile=$profile"
  local rc=0
  local frozen_args=()
  if [[ -n $MEASURE_FROZEN && -e $MEASURE_FROZEN ]]; then
    frozen_args=(--frozen "$MEASURE_FROZEN")
  fi
  (
    cd "$ROOT" || exit 1
    if [[ $mode == file ]]; then
      export AGENTVFS_FC_RESTORE=file
    else
      export AGENTVFS_FC_RESTORE=uffd
    fi
    export AGENTVFS_FC_DAX="${PHASE0_MEASURE_DAX:-0}"
    export AGENTVFS_FC_DAX_SHARED_CACHE="${PHASE0_MEASURE_DAX_SHARED_CACHE:-0}"
    python3 benchmarks/agent-state/phase0_measure.py \
      --adapter agentvfs-fc --instance "$MEASURE_INSTANCE" \
      --shape "$MEASURE_SHAPE" --out-dir "$outdir" \
      "${frozen_args[@]}" \
      --kind legacy_baseline --evidence-out "$ev" \
      --scenario-id "${MEASURE_INSTANCE}.agentvfs-fc.${MEASURE_SHAPE}.legacy-${mode}" \
      --label "restore_mode=$mode" \
      --label "legacy_path=$([[ $mode == file ]] && echo file_restore || echo uffd_restore)" \
      --label "uffd_available=$([[ $mode == uffd ]] && echo 1 || echo 0)" \
      --label "profile=$profile" \
      --binary "firecracker=${FC_BIN:-}" \
      --binary "nydusd=$AGENTVFS_NYDUSD_BIN" \
      --binary "memsnap=$AGENTVFS_MEMSNAP_BIN" \
      --binary "store_dump=$AGENTVFS_STORE_DUMP_BIN" \
      --binary "agentvfs_repo=$AGENTVFS_AGENTVFS_REPO_BIN" \
      --fixture "fc_fixture=$FC_FIXTURE" \
      --fixture "instance_fixture=$FC_FIXTURE/$MEASURE_INSTANCE"
  ) >"$logf" 2>&1 || rc=$?
  local vrc=0
  CELL_DIR="$outdir/${MEASURE_INSTANCE}.agentvfs-fc.${MEASURE_SHAPE}" \
    measure_verify "$ev" "$mode" "$fields" >>"$logf" 2>&1 || vrc=$?
  if [[ $rc -eq 0 && $vrc -eq 0 ]]; then
    write_status measure PASS 0 "mode=$mode profile=$profile evidence=$ev"
  else
    write_status measure FAIL "$rc/$vrc" "harness_rc=$rc verify_rc=$vrc see $logf"
  fi
}

abba_one() { # <label> <mode> <metrics:0|1> <outroot> <fixture>
  local label=$1 mode=$2 metrics=$3 outroot=$4
  local logf="$LOGS/abba-$label.log"
  local cellroot="$outroot/$label"
  rm -rf "$cellroot"
  mkdir -p "$cellroot"
  local rc=0
  local frozen_args=()
  if [[ -n $MEASURE_FROZEN && -e $MEASURE_FROZEN ]]; then
    frozen_args=(--frozen "$MEASURE_FROZEN")
  fi
  (
    cd "$ROOT" || exit 1
    if [[ $metrics == 1 ]]; then
      export AGENTVFS_PHASE0_METRICS=1
      export AGENTVFS_MEM_OPEN_TIMING=1
      export AGENTVFS_SPLIT_TIMING_LOG="$cellroot/${MEASURE_INSTANCE}.agentvfs-fc.${MEASURE_SHAPE}/run/split-legs.log"
    else
      unset AGENTVFS_PHASE0_METRICS AGENTVFS_MEM_OPEN_TIMING AGENTVFS_SPLIT_TIMING_LOG
    fi
    if [[ $mode == file ]]; then
      export AGENTVFS_FC_RESTORE=file
    else
      export AGENTVFS_FC_RESTORE=uffd
    fi
    export AGENTVFS_FC_DAX="${PHASE0_MEASURE_DAX:-0}"
    export AGENTVFS_FC_DAX_SHARED_CACHE="${PHASE0_MEASURE_DAX_SHARED_CACHE:-0}"
    python3 benchmarks/agent-state/harness.py \
      --adapter agentvfs-fc --instance "$MEASURE_INSTANCE" \
      --shape "$MEASURE_SHAPE" --out-dir "$cellroot" \
      "${frozen_args[@]}"
  ) >"$logf" 2>&1 || rc=$?
  echo "$rc" > "$outroot/$label.rc"
  log "abba $label mode=$mode metrics=$metrics rc=$rc"
  return $rc
}

stage_abba() {
  if [[ ${PHASE0_SKIP_ABBA:-0} == 1 ]]; then
    write_status abba SKIPPED 0 "PHASE0_SKIP_ABBA=1"
    return
  fi
  local mode; mode=$(measure_restore_mode)
  local profile; profile=$(bin_profile)
  export PHASE0_MEASURE_PROFILE=$profile
  export_common_env
  if [[ ! -e $FC_FIXTURE/$MEASURE_INSTANCE/boot.rafs ]]; then
    write_status abba BLOCKED 2 "fixture missing: $FC_FIXTURE/$MEASURE_INSTANCE/boot.rafs"
    return
  fi
  if [[ ! -x $AGENTVFS_NYDUSD_BIN || ! -x $AGENTVFS_MEMSNAP_BIN || \
        ! -x $AGENTVFS_STORE_DUMP_BIN ]]; then
    write_status abba BLOCKED 2 "binaries missing for profile=$profile"
    return
  fi
  local outroot="$OUT/abba"
  rm -rf "$outroot"
  mkdir -p "$outroot"
  local rc=0
  # ABBA: A=instrumentation off, B=on, B=on, A=off (same mode/binary/fixture).
  abba_one A1 "$mode" 0 "$outroot" || rc=1
  abba_one B1 "$mode" 1 "$outroot" || rc=1
  abba_one B2 "$mode" 1 "$outroot" || rc=1
  abba_one A2 "$mode" 0 "$outroot" || rc=1
  local vrc=0
  MODE="$mode" PROFILE="$profile" OUTROOT="$outroot" FIXTURE="$FC_FIXTURE" \
    INSTANCE="$MEASURE_INSTANCE" SHAPE="$MEASURE_SHAPE" \
    EVIDENCE_OUT="$EVIDENCE/abba.json" \
    COMPAT_OUT="$EVIDENCE/default-off-check.json" \
    python3 - <<'PY' >>"$LOGS/abba-verify.log" 2>&1 || vrc=$?
import csv, json, os, statistics as st
from pathlib import Path
outroot = Path(os.environ["OUTROOT"])
inst, shape = os.environ["INSTANCE"], os.environ["SHAPE"]
mode = os.environ["MODE"]
profile = os.environ["PROFILE"]
fixture = os.environ["FIXTURE"]
def cell(label):
    return outroot / label / f"{inst}.agentvfs-fc.{shape}"
def read_json(p):
    try:
        return json.loads(p.read_text())
    except Exception:
        return None
def read_perop(p):
    if not p.is_file():
        return []
    with open(p) as f:
        return list(csv.DictReader(f))
runs = {}
errors = []
for label in ("A1", "B1", "B2", "A2"):
    d = cell(label)
    sm = read_json(d / "summary.json") or {}
    perop = read_perop(d / "perop.csv")
    rc = int((outroot / f"{label}.rc").read_text().strip()) if (outroot / f"{label}.rc").is_file() else -1
    artifact_names = sorted(p.relative_to(d).as_posix() for p in d.rglob("*")
                            if p.is_file()) if d.is_dir() else []
    on = label.startswith("B")
    expected_on = ["phase0-events.jsonl", "phase0-watch.jsonl", "prepare.json"]
    present = {name: any(a.endswith(name) for a in artifact_names)
               for name in expected_on}
    if rc != 0:
        errors.append(f"{label}: harness rc={rc}")
    if not sm:
        errors.append(f"{label}: summary.json missing")
    if not perop:
        errors.append(f"{label}: perop.csv missing/empty")
    if sm.get("completeness", {}).get("ok") is not True:
        errors.append(f"{label}: completeness not ok {sm.get('completeness')}")
    if sm.get("rc_validation", {}).get("unexpected") != 0:
        errors.append(f"{label}: rc_validation unexpected {sm.get('rc_validation')}")
    if on:
        if not all(present.values()):
            errors.append(f"{label}: instrumentation-on artifacts missing {present}")
    else:
        if any(present.values()):
            errors.append(f"{label}: instrumentation-off emitted phase0 artifacts {present}")
    verbs = [(int(r["latency_us"]), r["verb"], r["status"]) for r in perop]
    ok_rows = [r for r in perop if r.get("status") == "ok"]
    if len(ok_rows) != len(perop):
        errors.append(f"{label}: non-ok verb rows {len(perop)-len(ok_rows)}")
    runs[label] = {
        "label": label,
        "instrumentation": "on" if on else "off",
        "rc": rc,
        "wall_s": sm.get("wall_s"),
        "verbs": len(perop),
        "verb_rows": [{"verb": r["verb"], "seq": r["seq"],
                       "status": r["status"],
                       "latency_us": int(r["latency_us"]),
                       "store_bytes_delta": int(r["store_bytes_delta"])}
                      for r in perop],
        "completeness": sm.get("completeness"),
        "rc_validation": sm.get("rc_validation"),
        "phase0_artifacts_present": present,
        "cell": str(d),
    }
# default-off compatibility vs instrumented B1: same verbs/seq/status shape
a1 = runs.get("A1", {})
b1 = runs.get("B1", {})
compat_ok = True
compat_errors = []
for label, run in (("A1", a1), ("B1", b1)):
    if not run or not run.get("verb_rows"):
        compat_ok = False
        compat_errors.append(f"{label}: no verb rows")
if a1.get("verb_rows") and b1.get("verb_rows"):
    a_shape = [(r["verb"], r["seq"], r["status"]) for r in a1["verb_rows"]]
    b_shape = [(r["verb"], r["seq"], r["status"]) for r in b1["verb_rows"]]
    if a_shape != b_shape:
        compat_ok = False
        compat_errors.append(f"verb shape differs off vs on: {a_shape} vs {b_shape}")
    if any(r["status"] != "ok" for r in a1["verb_rows"] + b1["verb_rows"]):
        compat_ok = False
        compat_errors.append("non-ok verb rows in compat pair")
    # default-off artifact check
    if any(a1.get("phase0_artifacts_present", {}).values()):
        compat_ok = False
        compat_errors.append("off run emitted phase0 artifacts")
    if not all(b1.get("phase0_artifacts_present", {}).values()):
        compat_ok = False
        compat_errors.append("on run missing phase0 artifacts")
perop_header = ""
a1_perop = cell("A1") / "perop.csv"
if a1_perop.is_file():
    perop_header = a1_perop.read_text().splitlines()[0]
expected_header = "baseline,instance,shape,seq,verb,latency_us,store_bytes_delta,rss_bytes_delta,status"
if perop_header != expected_header:
    compat_ok = False
    compat_errors.append(f"perop header changed: {perop_header!r}")
compat = {
    "mode": mode,
    "profile": profile,
    "off_labels": ["A1", "A2"],
    "on_labels": ["B1", "B2"],
    "perop_header": perop_header,
    "expected_perop_header": expected_header,
    "phase0_metrics_default_off_no_artifacts": compat_ok and not compat_errors,
    "ok": compat_ok and not compat_errors,
    "errors": compat_errors,
    "on_artifacts": b1.get("phase0_artifacts_present"),
    "off_artifacts": a1.get("phase0_artifacts_present"),
    "off_cell": a1.get("cell"),
    "on_cell": b1.get("cell"),
    "verb_shape_equal": ([(r["verb"], r["seq"], r["status"]) for r in a1.get("verb_rows", [])]
                         == [(r["verb"], r["seq"], r["status"]) for r in b1.get("verb_rows", [])]),
}
Path(os.environ["COMPAT_OUT"]).write_text(json.dumps(compat, indent=2, sort_keys=True) + "\n")
# ABBA summary (no improvement claim; equal scope legacy file/uffd mode)
def med_latency(run):
    vals = [r["latency_us"] for r in run.get("verb_rows", [])]
    return st.median(vals) if vals else None
summary = {
    "schema_version": "phase0-abba-v1",
    "note": "instrumentation off/on ABBA in legacy mode; measurements only, no performance claim",
    "kind": "legacy_baseline",
    "runtime_path_evidence": False,
    "mode": mode,
    "profile": profile,
    "instance": inst,
    "shape": shape,
    "fixture": fixture,
    "order": ["A1(off)", "B1(on)", "B2(on)", "A2(off)"],
    "runs": runs,
    "medians": {
        "off_wall_s": st.median([runs[x]["wall_s"] for x in ("A1", "A2") if runs.get(x, {}).get("wall_s") is not None]) if all(runs.get(x, {}).get("wall_s") is not None for x in ("A1", "A2")) else None,
        "on_wall_s": st.median([runs[x]["wall_s"] for x in ("B1", "B2") if runs.get(x, {}).get("wall_s") is not None]) if all(runs.get(x, {}).get("wall_s") is not None for x in ("B1", "B2")) else None,
        "off_verb_median_us": st.median([v for x in ("A1", "A2") for v in [med_latency(runs.get(x, {}))] if v is not None]) if any(med_latency(runs.get(x, {})) is not None for x in ("A1", "A2")) else None,
        "on_verb_median_us": st.median([v for x in ("B1", "B2") for v in [med_latency(runs.get(x, {}))] if v is not None]) if any(med_latency(runs.get(x, {})) is not None for x in ("B1", "B2")) else None,
    },
    "compat": compat,
    "errors": errors,
    "ok": not errors and compat_ok,
}
Path(os.environ["EVIDENCE_OUT"]).write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n")
print(json.dumps({"abba_ok": summary["ok"], "compat_ok": compat_ok,
                  "errors": errors + compat_errors}, indent=2))
raise SystemExit(0 if summary["ok"] else 1)
PY
  if [[ $rc -eq 0 && $vrc -eq 0 ]]; then
    write_status abba PASS 0 "mode=$mode profile=$profile evidence=$EVIDENCE/abba.json compat=$EVIDENCE/default-off-check.json"
  else
    write_status abba FAIL "$rc/$vrc" "harness_rc=$rc verify_rc=$vrc see $LOGS/abba-verify.log"
  fi
}

stage_summary() {
  OUTROOT="$B" python3 - <<'PY'
import json, os, re, subprocess, time
from pathlib import Path
B = Path(os.environ["OUTROOT"])
status_dir = B / "status"
ev = B / "evidence"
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
host_tests = []
ht = ev / "host-tests.tsv"
if ht.is_file():
    for line in ht.read_text().splitlines():
        parts = line.split("\t")
        if len(parts) >= 4:
            host_tests.append({"name": parts[0], "rc": parts[1],
                               "detail": parts[2], "log": parts[3]})
rust_summary = (ev / "rust-summary.txt").read_text() if (ev / "rust-summary.txt").is_file() else ""
clippy_summary = (ev / "clippy-summary.txt").read_text() if (ev / "clippy-summary.txt").is_file() else ""
contract_summary = (ev / "contract-summary.txt").read_text() if (ev / "contract-summary.txt").is_file() else ""
measure_fields = load("phase0-fields-check.json")
abba = load("abba.json")
compat = load("default-off-check.json")
blockers = []
uffd_p = ev / "uffd-blocker.txt"
if uffd_p.is_file() and uffd_p.read_text().strip().startswith("BLOCKED"):
    blockers.append(uffd_p.read_text().strip())
if pre.get("docker_ok") == "0":
    blockers.append("docker daemon unavailable")
images = ""
try:
    r = subprocess.run(["docker", "images", "--format", "{{.Repository}}:{{.Tag}}"],
                       capture_output=True, text=True, timeout=15)
    if r.returncode == 0:
        images = ",".join(line for line in r.stdout.splitlines() if line)
except Exception:
    pass
if not images:
    images = pre.get("docker_images", "")
for img in ("dragonflyoss/scheduler:v2.5.1", "dragonflyoss/client:v1.4.5", "nginx:1.27-alpine"):
    if img not in images:
        blockers.append(f"docker image missing: {img}")
if pre.get("kvm_ok") == "0":
    blockers.append("KVM missing/not rw")
if not (Path(pre.get("p0") or (B / "p0")) / "vmlinuz").exists():
    blockers.append("P0 fixture missing")
for t in host_tests:
    if t["rc"] == "BLOCKED":
        blockers.append(f"host test blocked: {t['name']} ({t['detail']})")
for name, info in stages.items():
    if name == "summary":
        continue
    if info["status"] in ("FAIL", "PARTIAL"):
        blockers.append(f"stage {name} {info['status']}: {info['note']}")
    elif info["status"] == "BLOCKED":
        blockers.append(f"stage {name} BLOCKED: {info['note']}")
summary = {
    "schema_version": "phase0-baseline-summary-v1",
    "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    "evidence_root": str(B),
    "runner": "scripts/gate49-sandbox-runtime-phase0.sh",
    "preflight": pre,
    "stages": stages,
    "host_tests": host_tests,
    "contract_summary": contract_summary.strip(),
    "rust_summary": rust_summary.strip(),
    "clippy_summary": clippy_summary.strip(),
    "measure_fields": measure_fields,
    "abba": abba,
    "default_off_compat": compat,
    "blockers": blockers,
    "runtime_path_evidence_claimed": False,
    "notes": [
        "Legacy baseline gates/measurement cells are regression-only, not Runtime-path evidence.",
        "No performance improvement is claimed.",
        "Blocked stages are not passes.",
    ],
}
(ev / "phase0-baseline-summary.json").write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n")
lines = ["# Phase 0 baseline execution summary", "",
         f"Evidence root: `{B}`", "",
         "| stage | status | rc | note |", "|---|---|---|---|"]
for name, info in stages.items():
    note = info["note"].replace("|", "\\|")
    lines.append(f"| {name} | {info['status']} | {info['rc']} | {note} |")
lines.append("")
if blockers:
    lines.append("## Blockers")
    for b in blockers:
        lines.append(f"- {b}")
    lines.append("")
if measure_fields:
    lines.append("## phase0_measure field check")
    lines.append(f"- ok={measure_fields.get('ok')} checks={len(measure_fields.get('checks', []))} errors={measure_fields.get('errors')}")
    lines.append(f"- observed PSS roles: {', '.join(measure_fields.get('observed_roles', []))}")
    lines.append("")
if abba:
    lines.append("## Instrumentation off/on ABBA (legacy mode, no performance claim)")
    lines.append(f"- ok={abba.get('ok')} mode={abba.get('mode')} profile={abba.get('profile')} medians={json.dumps(abba.get('medians'))}")
    lines.append("")
(ev / "phase0-baseline-summary.md").write_text("\n".join(lines) + "\n")
print("\n".join(lines))
PY
  local py_rc=$?
  if [[ $py_rc -eq 0 ]]; then
    write_status summary PASS 0 "see $EVIDENCE/phase0-baseline-summary.json / .md"
  else
    write_status summary FAIL 1 "summary generator failed rc=$py_rc"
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
  local failures=0 ok rc d t
  prep_selftest_case() {
    local dir=$1
    mkdir -p "$dir/tools" "$dir/fixtures"
    for t in cas-digest nydus-image upstream-nydusd; do
      if [[ -x $TOOLS/$t ]]; then ln -sf "$TOOLS/$t" "$dir/tools/$t"; fi
    done
  }
  selftest_bg_env() { # <case-dir>
    export PHASE0_BASE="$1" PHASE0_P0="$P0" PHASE0_P0_SRC="$P0_SRC"
    export PHASE0_P0_ROOTFS_SRC="$P0_ROOTFS_SRC"
    export AGENTVFS_FC_FIXTURE="$FC_FIXTURE" FC_BIN="${FC_BIN:-}"
    export PHASE0_SKIP_GATE9C=1
  }
  make_cargo_fail() { # <case-dir>
    mkdir -p "$1/bin"
    printf '#!/bin/sh\necho selftest-cargo-fail >&2\nexit 7\n' > "$1/bin/cargo"
    chmod +x "$1/bin/cargo"
  }

  # 1) invalid stage must return nonzero while summary still runs
  d="$root/invalid"
  prep_selftest_case "$d"
  rc=0
  (selftest_bg_env "$d"; bash "$script" summary __review_invalid_stage__) \
    > "$root/invalid.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 2 ]] || ok=0
  grep -q 'unknown stage: __review_invalid_stage__' "$root/invalid.log" || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  [[ -f $d/evidence/phase0-baseline-summary.md ]] || ok=0
  printf 'invalid_stage\t2\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))

  # 2) FAIL stage (contract cargo shim exits 7) propagates nonzero and continues to summary
  d="$root/contract-fail"
  prep_selftest_case "$d"
  make_cargo_fail "$d"
  rc=0
  (selftest_bg_env "$d"; export PATH="$d/bin:$PATH"
   bash "$script" preflight contract summary) > "$root/contract-fail.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 7 ]] || ok=0
  [[ $(cut -f1 "$d/status/contract.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  grep -q 'continuing requested stages' "$root/contract-fail.log" || ok=0
  [[ -f $d/evidence/phase0-baseline-summary.json ]] || ok=0
  python3 - "$d/evidence/phase0-baseline-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["contract"]["status"] == "FAIL", doc["stages"]["contract"]
assert any(b.startswith("stage contract FAIL:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'contract_fail\t7\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))

  # 3) mixed FAIL + explicit BLOCKED: both recorded, summary generated, aggregate nonzero
  d="$root/mixed"
  prep_selftest_case "$d"
  make_cargo_fail "$d"
  rc=0
  (selftest_bg_env "$d"; export PATH="$d/bin:$PATH"
   bash "$script" preflight contract gate9c summary) > "$root/mixed.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 7 ]] || ok=0
  [[ $(cut -f1 "$d/status/contract.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f1 "$d/status/gate9c.status" 2>/dev/null) == BLOCKED ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  python3 - "$d/evidence/phase0-baseline-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["contract"]["status"] == "FAIL", doc["stages"]["contract"]
assert doc["stages"]["gate9c"]["status"] == "BLOCKED", doc["stages"]["gate9c"]
assert any(b.startswith("stage contract FAIL:") for b in doc["blockers"]), doc["blockers"]
assert any(b.startswith("stage gate9c BLOCKED:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'mixed_fail_blocked\t7\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))

  # 4) explicit BLOCKED-only stays BLOCKED (not PASS) and exits 0
  d="$root/blocked"
  prep_selftest_case "$d"
  rc=0
  (selftest_bg_env "$d"; bash "$script" preflight gate9c summary) \
    > "$root/blocked.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 0 ]] || ok=0
  [[ $(cut -f1 "$d/status/gate9c.status" 2>/dev/null) == BLOCKED ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  python3 - "$d/evidence/phase0-baseline-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["gate9c"]["status"] == "BLOCKED", doc["stages"]["gate9c"]
assert any(b.startswith("stage gate9c BLOCKED:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'blocked_only\t0\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))

  # 5) executed preflight preparation failure (build-workbench bash fails 9)
  #    must be FAIL with rc 9, propagate through main, and still run summary
  d="$root/preflight-exec-fail"
  prep_selftest_case "$d"
  mkdir -p "$d/p0/rootfs/bin" "$d/p0/rootfs/lib64" "$d/p0/rootfs/usr/bin" \
           "$d/p0/irfs2/lib/modules" "$d/bin"
  printf '%s\n' "$P0_ROOTFS_SRC" > "$d/p0/.p0-rootfs-source"
  ln -s "$P0_ROOTFS_SRC/bin/bash" "$d/p0/rootfs/bin/bash"
  ln -s "$P0_ROOTFS_SRC/lib64/ld-linux-x86-64.so.2" "$d/p0/rootfs/lib64/ld-linux-x86-64.so.2"
  ln -s "$P0_ROOTFS_SRC/usr/bin/env" "$d/p0/rootfs/usr/bin/env"
  ln -s "$P0_ROOTFS_SRC/usr/bin/sha256sum" "$d/p0/rootfs/usr/bin/sha256sum"
  cp "$P0/vmlinuz" "$d/p0/vmlinuz"
  cp "$P0/irfs2/lib/modules/virtiofs.ko" "$d/p0/irfs2/lib/modules/virtiofs.ko"
  printf '#!/bin/sh\necho selftest-build-workbench-fail >&2\nexit 9\n' > "$d/bin/bash"
  chmod +x "$d/bin/bash"
  rc=0
  (selftest_bg_env "$d"
   export PHASE0_P0="$d/p0" PHASE0_P0_SRC="$d/no-p0-src"
   export PATH="$d/bin:$PATH"
   /bin/bash "$script" preflight summary) > "$root/preflight-exec-fail.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 9 ]] || ok=0
  [[ $(cut -f1 "$d/status/preflight.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/preflight.status" 2>/dev/null) == 9 ]] || ok=0
  grep -q 'workbench fixture build failed rc=9' "$d/status/preflight.status" 2>/dev/null || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  grep -q 'continuing requested stages' "$root/preflight-exec-fail.log" || ok=0
  python3 - "$d/evidence/phase0-baseline-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["preflight"]["status"] == "FAIL", doc["stages"]["preflight"]
assert doc["stages"]["preflight"]["rc"] == 9, doc["stages"]["preflight"]
assert any(b.startswith("stage preflight FAIL:") and "rc=9" in b
           for b in doc["blockers"]), doc["blockers"]
PY
  printf 'preflight_exec_fail\t9\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))

  # 6) real missing prerequisite (no complete P0 rootfs source) is BLOCKED,
  #    not FAIL, and does not make main exit nonzero
  d="$root/preflight-blocked-missing"
  prep_selftest_case "$d"
  rc=0
  (selftest_bg_env "$d"
   export PHASE0_P0="$d/p0" PHASE0_P0_SRC="$d/no-p0-src"
   export PHASE0_P0_ROOTFS_SRC="$d/no-rootfs-src"
   /bin/bash "$script" preflight summary) > "$root/preflight-blocked-missing.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 0 ]] || ok=0
  [[ $(cut -f1 "$d/status/preflight.status" 2>/dev/null) == BLOCKED ]] || ok=0
  grep -q 'missing prerequisite' "$d/status/preflight.status" 2>/dev/null || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  python3 - "$d/evidence/phase0-baseline-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["preflight"]["status"] == "BLOCKED", doc["stages"]["preflight"]
assert any(b.startswith("stage preflight BLOCKED:") and "missing prerequisite" in b
           for b in doc["blockers"]), doc["blockers"]
PY
  printf 'preflight_blocked_missing\t0\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))

  if [[ $failures -eq 0 ]]; then
    write_status selftest PASS 0 "cases=6 failures=0 evidence=$tsv"
  else
    write_status selftest FAIL 1 "cases=6 failures=$failures evidence=$tsv"
  fi
}

run_stage() {
  case "$1" in
    preflight) stage_preflight ;;
    contract) stage_contract ;;
    rust) stage_rust ;;
    clippy) stage_clippy ;;
    build) stage_build ;;
    host) stage_host ;;
    gate31) resolve_fc || true; export_common_env; stage_gate31 ;;
    gate35) resolve_fc || true; export_common_env; stage_gate35 ;;
    gate38) resolve_fc || true; export_common_env; stage_gate38 ;;
    gate9c) resolve_fc || true; export_common_env; stage_gate9c ;;
    gate9d) resolve_fc || true; export_common_env; stage_gate9d ;;
    gate9e) resolve_fc || true; export_common_env; stage_gate9e ;;
    gate14) resolve_fc || true; export_common_env; stage_gate14 ;;
    gates)
      resolve_fc || true; export_common_env
      stage_gates ;;
    measure)
      resolve_fc || true; export_common_env
      stage_measure ;;
    abba)
      resolve_fc || true; export_common_env
      stage_abba ;;
    summary) stage_summary ;;
    selftest) stage_selftest ;;
    *)
      echo "unknown stage: $1" >&2
      log "ERROR unknown stage: $1"
      return 2 ;;
  esac
}

main() {
  local stages=("$@")
  if [[ ${#stages[@]} -eq 0 || ${stages[0]} == all ]]; then
    stages=(preflight contract rust clippy build host gates measure abba summary)
  fi
  local overall=0 stage_rc=0 s
  # Copy external tools first so path resolution prefers the evidence-local
  # copies under $TOOLS over the fallback checkout.
  prepare_tools
  # Always resolve common paths up front.
  resolve_fc || true
  resolve_upstream_nydusd || true
  resolve_nydus_image || true
  export_common_env
  if [[ ${#stages[@]} -gt 0 && ${stages[0]} != preflight && \
        ${stages[0]} != summary ]]; then
    stage_preflight >/dev/null 2>&1
    stage_rc=$?
    if [[ $stage_rc -ne 0 && $overall -eq 0 ]]; then overall=$stage_rc; fi
    resolve_fc || true
    resolve_upstream_nydusd || true
    resolve_nydus_image || true
    export_common_env
  fi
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
