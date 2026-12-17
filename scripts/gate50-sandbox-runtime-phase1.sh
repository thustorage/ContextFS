#!/usr/bin/env bash
# Gate 50 — Phase 1 sandbox-runtime acceptance runner (staged, reproducible).
#
# Runs the Phase 1 Runtime contract/process/service/FC suites, the full Rust
# package tests and clean-target clippy, then a real Runtime `fs_only` driver
# that starts `agentvfs-sandbox serve --backend fc` over its UDS control
# socket and drives real Firecracker + nydusd (create/start/guest serial
# writes/checkpoint A/B/in-place rollback to A/checkpoint C/stop/recover/
# restart), asserting guest content, CAS lineage/head, double-writer refusal,
# stale-socket takeover, zero process/fd/socket leaks, PSS-by-role,
# store-open counts and start/ready/prepare timings. Every artifact, build
# target, TMPDIR-derived log, sandbox, log and raw evidence lives under
# /mnt/disk/pando-sandbox-runtime-phase1/accept1 (override PHASE1_BASE),
# except a short SUN_LEN-safe TMPDIR/socket root under /mnt/disk/p1t
# (override PHASE1_SHORT_ROOT) so tests that build UNIX sockets under TMPDIR
# stay below SUN_LEN.
#
# The legacy gates gate31-mixed-sandbox, gate35-live-merge-back and
# gate31-repository-process are run as explicit legacy_regression_only
# evidence (kind=legacy_regression_only, runtime_path_evidence=false); they
# are never presented as Runtime-path evidence. The Runtime-path evidence is
# the `driver` stage plus the Rust real-FC tests in the `fc` stage. No
# performance improvement is claimed: the ABBA stage toggles external
# instrumentation (PSS sampler + openat tracing) on the Runtime fs_only driver
# and records medians only.
#
# Exit status: 0 when every requested stage ends PASS/PARTIAL/SKIPPED/BLOCKED;
# nonzero when any stage ends FAIL or an unknown stage is requested. main
# accumulates failures while continuing the remaining requested stages and
# summary generation, then exits with the aggregate status.
#
# Usage:
#   scripts/gate50-sandbox-runtime-phase1.sh [all|STAGE ...]
#   STAGES: preflight build contract process service fc rust clippy driver
#           gate31 gate35 gate31-process abba selftest summary
#
# Environment overrides:
#   PHASE1_BASE          output root (default /mnt/disk/pando-sandbox-runtime-phase1/accept1)
#   PHASE1_SHORT_ROOT    parent for short TMPDIR/socket paths (default /mnt/disk/p1t)
#   PHASE1_TMP           short TMPDIR (default $PHASE1_SHORT_ROOT/<8-char hash of PHASE1_BASE>)
#   PHASE1_P0            P0 fixture (vmlinuz/boot.rafs/irfs2/blobs/rootfs)
#   FC_BIN               Firecracker binary (default: repo release/debug build)
#   PHASE1_PROFILE       debug (default) or release for worktree binaries
#   PHASE1_CLIPPY_CLEAN  1 (default) uses a fresh $PHASE1_BASE/target-clippy
#   PHASE1_SKIP_ABBA     1 skips the instrumentation off/on ABBA stage
set -uo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
B=${PHASE1_BASE:-/mnt/disk/pando-sandbox-runtime-phase1/accept1}
SHORT_ROOT=${PHASE1_SHORT_ROOT:-/mnt/disk/p1t}
B_ID=$(printf '%s' "$B" | sha256sum | awk '{print substr($1,1,8)}')
TMP=${PHASE1_TMP:-$SHORT_ROOT/$B_ID}
SOCKETS=${AGENTVFS_GATE_SOCKET_ROOT:-$TMP/sock}
TARGET=${CARGO_TARGET_DIR:-$B/target}
PROFILE=${PHASE1_PROFILE:-debug}
case "$PROFILE" in debug|release) ;; *) echo "PHASE1_PROFILE must be debug or release" >&2; exit 2;; esac
CARGO_PROFILE_ARGS=()
if [[ $PROFILE == release ]]; then CARGO_PROFILE_ARGS=(--release); fi
LOGS=$B/logs
OUT=$B/out
EVIDENCE=$B/evidence
STATUS=$B/status
TOOLS=$B/tools
TOOLS_BIN=$TOOLS/bin
FIXTURE=$B/fixture
FC_TEST_ROOT=$B/fc
DRIVER=$TOOLS/runtime_fs_only_driver.py
P0=${PHASE1_P0:-}
FC_BIN=${FC_BIN:-}
FC_FALLBACK_REPO=${PHASE1_FALLBACK_REPO:-/home/zzh/agentvfs-public}

mkdir -p "$LOGS" "$OUT" "$EVIDENCE" "$STATUS" "$TARGET" "$TMP" "$SOCKETS" "$TOOLS" "$FIXTURE"
if [[ ${#TMP} -gt 31 ]]; then
  printf '[gate50] WARNING: TMPDIR %s is %d bytes (>31); tests that build UNIX sockets under it may hit SUN_LEN\n' \
    "$TMP" "${#TMP}" | tee -a "$LOGS/runner.log" >&2
fi

log() {
  printf '[gate50 %s] %s\n' "$(date -u +%H:%M:%S)" "$*" | tee -a "$LOGS/runner.log"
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

read_status_field() { # <stage> <field 1=state 2=rc 3=note>
  local f="$STATUS/$1.status"
  [[ -f $f ]] || { printf ''; return; }
  awk -F'\t' -v n="$2" '{print $n}' "$f"
}

kvm_ok() {
  [[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]]
}

uffd_ok() {
  [[ -r /dev/userfaultfd && -w /dev/userfaultfd ]]
}

p0_complete() { # <dir>
  local d=${1:-}
  [[ -n $d ]] || return 1
  [[ -f $d/vmlinuz && -f $d/boot.rafs && -f $d/irfs2/bin/busybox && \
     -f $d/irfs2/lib/modules/virtiofs.ko && -d $d/blobs && \
     -n $(ls -A "$d/blobs" 2>/dev/null) && -f $d/rootfs/p0probe ]] || return 1
}

resolve_p0() {
  if [[ -n $P0 ]]; then
    return 0
  fi
  local c
  for c in \
    /mnt/disk/pando-sandbox-runtime-phase0/final0/p0 \
    /mnt/disk/pando-sandbox-opt/fixture \
    /tmp/p0; do
    if p0_complete "$c"; then P0=$c; return 0; fi
  done
  return 1
}

resolve_fc() {
  if [[ -n $FC_BIN ]]; then
    [[ -x $FC_BIN ]] && return 0
    return 1
  fi
  local c
  for c in \
    "$ROOT/thirdparty/firecracker/build/cargo_target/release/firecracker" \
    "$FC_FALLBACK_REPO/thirdparty/firecracker/build/cargo_target/release/firecracker" \
    "$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker" \
    "$FC_FALLBACK_REPO/thirdparty/firecracker/build/cargo_target/debug/firecracker" \
    "$TARGET/debug/firecracker" "$TARGET/release/firecracker"; do
    if [[ -x $c ]]; then FC_BIN=$c; return 0; fi
  done
  return 1
}

built_bin_path() { echo "$TARGET/$PROFILE/$1"; }
nydusd_bin_path() { echo "$TOOLS_BIN/nydusd"; }
sandbox_bin_path() { echo "$TOOLS_BIN/agentvfs-sandbox"; }
repo_bin_path() { echo "$TOOLS_BIN/agentvfs-repo"; }
store_dump_bin_path() { echo "$TOOLS_BIN/store_dump"; }
firecracker_bin_path() { echo "$TOOLS_BIN/firecracker"; }

publish_immutable_binaries() {
  mkdir -p "$TOOLS_BIN" || return 1
  local name src dst
  for name in agentvfs-sandbox nydusd agentvfs-repo store_dump; do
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
  for pair in \
    "agentvfs-sandbox:$(built_bin_path agentvfs-sandbox):$(sandbox_bin_path)" \
    "nydusd:$(built_bin_path nydusd):$(nydusd_bin_path)" \
    "agentvfs-repo:$(built_bin_path agentvfs-repo):$(repo_bin_path)" \
    "store_dump:$(built_bin_path store_dump):$(store_dump_bin_path)"; do
    name=${pair%%:*}
    src=${pair#*:}
    dst=${src#*:}
    src=${src%%:*}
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

record_exec_hashes() { # <outfile>
  local out=$1
  : > "$out" || return 1
  local b
  for b in "$(sandbox_bin_path)" "$(nydusd_bin_path)" "$(firecracker_bin_path)" \
           "$(repo_bin_path)" "$(store_dump_bin_path)"; do
    if [[ ! -x $b ]]; then
      log "record_exec_hashes: missing executable $b"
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
      cp -a "$src" "$TOOLS/$name" >>"$LOGS/preflight.log" 2>&1 || rc=1
    fi
  done
  return $rc
}

export_common_env() {
  export CARGO_TARGET_DIR="$TARGET"
  export TMPDIR="$TMP"
  export PYTHONDONTWRITEBYTECODE=1
  export P0
  export FC_BIN
  export AGENTVFS_FC_P0="$P0"
  export AGENTVFS_FC_REQUIRE_REAL=1
  export AGENTVFS_FC_TEST_ROOT="$FC_TEST_ROOT"
  local fc_exec
  fc_exec=$(firecracker_bin_path)
  [[ -x $fc_exec ]] || fc_exec="$FC_BIN"
  export AGENTVFS_FC_BIN="$fc_exec"
  export AGENTVFS_NYDUSD_BIN="$(nydusd_bin_path)"
  export AGENTVFS_GATE_SOCKET_ROOT="$SOCKETS"
  export AGENTVFS_SANDBOX_BIN="$(sandbox_bin_path)"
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

write_driver_script() {
  mkdir -p "$TOOLS"
  cat > "$DRIVER" <<'PY'
#!/usr/bin/env python3
"""Real Runtime fs_only driver for gate50.

Drives the actual `agentvfs-sandbox serve --backend fc` binary over its UDS
line-JSON control socket with real nydusd + Firecracker and a real guest:
create -> start/guest-ready -> guest serial writes -> checkpoint A ->
guest writes -> checkpoint B -> in-place rollback A -> checkpoint C ->
boundary/double-writer checks -> stop -> leak/fd checks -> recover ->
graceful shutdown -> stale-socket takeover restart -> status/recover.

When --metrics 1, an external PSS sampler (50 ms) and an strace openat trace
record PSS by role and store-open counts. No performance claim is derived.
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
    if base == "firecracker":
        return "firecracker"
    if base == "nydusd":
        return "nydusd"
    if base == "agentvfs-sandbox":
        return "runtime"
    return None


def scan_role_processes(base, include_runtime=True):
    needle = str(base)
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
        if any(needle in arg for arg in parts):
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
        deadline = time.monotonic() + 5.0
        while written < len(payload):
            try:
                written += os.write(fd, payload[written:])
            except BlockingIOError:
                if time.monotonic() >= deadline:
                    raise CheckError(f"guest fifo blocked writing {line!r}")
                time.sleep(0.01)
    finally:
        os.close(fd)


def guest_write(ev, fifo, scanner, path, content, timeout=10):
    guest_send(fifo, f"WRITE {path} {content}")
    ack = scanner.wait_prefix(f"WRITE_ACK {path}", timeout)
    ev.check(f"guest_write:{path}", ack == f"WRITE_ACK {path}", ack)


def guest_read(ev, fifo, scanner, path, expected, timeout=10):
    guest_send(fifo, f"READ {path}")
    prefix = f"READ_ACK {path} "
    line = scanner.wait_prefix(prefix, timeout)
    ev.check(f"guest_read:{path}", line is not None and line[len(prefix):] == expected,
             f"got={line!r} expected={expected!r}")


def guest_ping(ev, fifo, scanner, timeout=5):
    guest_send(fifo, "PING")
    line = scanner.wait_prefix("GUEST_PONG", timeout)
    ev.check("guest_ping", line is not None, line)


def unix_http_json(path, method, request_path, timeout=5):
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(timeout)
    try:
        sock.connect(str(path))
        req = (
            f"{method} {request_path} HTTP/1.1\r\n"
            "Host: localhost\r\nConnection: close\r\n\r\n"
        ).encode()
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


def runtime_request(sock_path, op_id, sandbox_id, generation, body, timeout=120):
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
    finally:
        sock.close()
    raw = b"".join(chunks).decode("utf-8", "replace").strip()
    if not raw:
        raise CheckError(f"runtime returned empty response for {op_id}")
    first = raw.splitlines()[0]
    response = json.loads(first)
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


def start_server(base, sandbox_bin, rt_sock, state_dir, metrics, label):
    stderr_path = base / f"serve-{label}.stderr.log"
    stderr_handle = open(stderr_path, "wb")
    serve = [
        str(sandbox_bin), "serve",
        "--socket", str(rt_sock),
        "--state-dir", str(state_dir),
        "--workers", "4",
        "--backend", "fc",
    ]
    strace_log = base / f"strace-{label}.log"
    if metrics:
        cmd = [
            "strace", "-f", "-e", "trace=openat,openat2,open", "-o",
            str(strace_log),
        ] + serve
    else:
        cmd = serve
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.DEVNULL,
        stderr=stderr_handle,
        start_new_session=True,
    )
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
        server_pid = wait_for(find_child, 5.0, 0.01)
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

    ok = wait_for(sock_ready, 8.0, 0.01)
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


def make_config(base, nydusd, firecracker, p0, initrd, prefix="", store=None, cache=None, boot=None):
    sb = base / (prefix + "sb")
    sdir = base / (prefix + "s")
    st = store if store is not None else base / (prefix + "store")
    ca = cache if cache is not None else base / (prefix + "cache")
    bt = boot if boot is not None else base / "boot.rafs"
    return {
        "sandbox_dir": str(sb),
        "store": str(st),
        "branch": "main",
        "bootstrap": str(bt),
        "nydusd": {
            "binary": str(nydusd),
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
            "vcpu_count": 1,
            "mem_size_mib": 512,
        },
        "mem": {"capture": "fs_only"},
        "socket_dir": str(sdir),
        "pool": {"fc_warm": 0},
        "timeouts": {
            "ready_ms": 30000,
            "quiesce_ms": 30000,
            "land_ms": 120000,
            "operation_ms": 60000,
        },
        "kill_escalation": {"term_grace_ms": 3000, "kill_grace_ms": 3000},
    }


def build_initrd(base, p0):
    irfs = base / "irfs"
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


def parse_strace_opens(trace_path, store, pid_roles):
    by_role = collections.Counter()
    by_path = collections.Counter()
    attempted_failed = 0
    total = 0
    lines = 0
    if not trace_path.is_file():
        return {
            "available": False, "reason": "trace file missing",
            "total_store_opens": 0, "by_role": {}, "by_path": {},
        }
    store_s = str(store)
    for line in trace_path.read_text(errors="replace").splitlines():
        lines += 1
        match = re.match(r"^(?:\[pid\s+)?(\d+)\]?\s+(.*)$", line)
        if not match:
            continue
        pid = int(match.group(1))
        rest = match.group(2)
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
        role = pid_roles.get(pid, "other")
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
        "pid_roles": {str(k): v for k, v in sorted(pid_roles.items())},
    }


class Sampler(threading.Thread):
    def __init__(self, base, server_pid, samples_path):
        super().__init__(daemon=True)
        self.base = str(base)
        self.server_pid = server_pid
        self.samples_path = pathlib.Path(samples_path)
        self.stop_event = threading.Event()
        self.samples = []
        self.tick_totals = []
        self.tid_roles = {}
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
                elif not any(self.base in arg for arg in parts):
                    continue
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
        roles = sorted({row["role"] for row in self.samples} | {"runtime", "nydusd", "firecracker"})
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


def write_summary(base, doc):
    (base / "summary.json").write_text(json.dumps(doc, indent=2, sort_keys=True) + "\n")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", required=True)
    parser.add_argument("--p0", required=True)
    parser.add_argument("--nydusd", required=True)
    parser.add_argument("--firecracker", required=True)
    parser.add_argument("--sandbox", required=True)
    parser.add_argument("--store-dump", default="")
    parser.add_argument("--metrics", type=int, default=1)
    args = parser.parse_args()

    base = pathlib.Path(args.base).resolve()
    if base.exists():
        shutil.rmtree(base)
    base.mkdir(parents=True)
    p0 = pathlib.Path(args.p0).resolve()
    nydusd = pathlib.Path(args.nydusd).resolve()
    firecracker = pathlib.Path(args.firecracker).resolve()
    sandbox = pathlib.Path(args.sandbox).resolve()
    store_dump = pathlib.Path(args.store_dump).resolve() if args.store_dump else None
    metrics_enabled = bool(args.metrics)

    ev = Evidence(base)
    summary = {
        "schema_version": "phase1-runtime-fs-only-driver-v1",
        "result": "fail",
        "runtime_path": True,
        "driver": "agentvfs-sandbox serve --backend fc (UDS control) + real Firecracker + real nydusd + real guest",
        "base": str(base),
        "p0": str(p0),
        "nydusd_bin": str(nydusd),
        "firecracker_bin": str(firecracker),
        "sandbox_bin": str(sandbox),
        "store_dump_bin": str(store_dump) if store_dump is not None else None,
        "binary_hashes": {},
        "instrumentation": metrics_enabled,
        "checks": [],
    }
    server = None
    server2 = None
    sampler = None
    pid_roles = {}
    try:
        ev.log(f"driver: p0={p0} nydusd={nydusd} firecracker={firecracker} sandbox={sandbox} store_dump={store_dump} metrics={metrics_enabled}")
        for label, path in [("p0", p0), ("nydusd", nydusd), ("firecracker", firecracker),
                            ("sandbox", sandbox), ("store_dump", store_dump)]:
            if path is None:
                continue
            ev.check(f"binary_or_fixture_exists:{label}", path.exists(), str(path))
        for label, path in [("nydusd", nydusd), ("firecracker", firecracker),
                            ("sandbox", sandbox), ("store_dump", store_dump)]:
            if path is None:
                continue
            ev.check(f"binary_executable:{label}", os.access(path, os.X_OK), str(path))
        binary_paths = {"agentvfs-sandbox": sandbox, "nydusd": nydusd, "firecracker": firecracker}
        if store_dump is not None:
            binary_paths["store_dump"] = store_dump
        binary_hashes = {}
        for label, path in sorted(binary_paths.items()):
            binary_hashes[label] = {"path": str(path), "sha256": sha256_file(path)}
        summary["binary_hashes"] = binary_hashes
        ev.log("binary hashes: " + json.dumps(binary_hashes, sort_keys=True))
        initrd = build_initrd(base, p0)
        shutil.copyfile(p0 / "boot.rafs", base / "boot.rafs")
        state_dir = base / "state"
        state_dir.mkdir(parents=True, exist_ok=True)
        rt_sock = base / "rt.sock"
        rt_sock_s = str(rt_sock)
        ev.check("socket_paths_fit_sun_len", len(str(base / "s" / "vhost.sock")) <= 107,
                 f"path={base / 's' / 'vhost.sock'} bytes={len(str(base / 's' / 'vhost.sock'))}")
        config = make_config(base, nydusd, firecracker, p0, initrd)
        config_path = base / "config.json"
        config_path.write_text(json.dumps(config, indent=2, sort_keys=True) + "\n")
        second_config = make_config(
            base, nydusd, firecracker, p0, initrd,
            prefix="sb2-", store=base / "store", cache=base / "cache2",
        )
        (base / "config-second.json").write_text(json.dumps(second_config, indent=2, sort_keys=True) + "\n")

        timings = {}
        commits = {}
        checks_lifecycle = {}

        # ---- start Runtime server over UDS ---------------------------------
        server = start_server(base, sandbox, rt_sock, state_dir, metrics_enabled, "primary")
        pid_roles[server.server_pid] = "runtime"
        ev.check("server_socket_mode_0600",
                 (os.stat(rt_sock).st_mode & 0o777) == 0o600,
                 oct(os.stat(rt_sock).st_mode & 0o777))
        baseline_fds = read_fd_targets(server.server_pid)
        ev.log(f"server pid={server.server_pid} baseline_fds={len(baseline_fds)}")
        if metrics_enabled:
            sampler = Sampler(base, server.server_pid, base / "pss-samples.jsonl")
            sampler.start()

        # second Runtime service on the same state dir must be refused
        sec_sock = base / "rt-second.sock"
        second = subprocess.run(
            [str(sandbox), "serve", "--socket", str(sec_sock), "--state-dir", str(state_dir),
             "--workers", "2", "--backend", "fc"],
            capture_output=True, text=True, timeout=15,
        )
        second_text = second.stdout + second.stderr
        (base / "ops" / "second-server.txt").write_text(second_text)
        ev.check("runtime_lease_refuses_second_server",
                 second.returncode != 0 and "writer_lease_held" in second_text,
                 f"rc={second.returncode} out={second_text[-400:]}")
        ev.check("second_server_no_live_socket", not os.path.exists(sec_sock), str(sec_sock))

        # ---- create --------------------------------------------------------
        op_id = "driver-create"
        create_t0 = now_us()
        req, resp = runtime_request(rt_sock, op_id, "sb-driver", 1,
                                    {"kind": "create", "config": config})
        create_us = now_us() - create_t0
        ev.record_op(op_id, req, resp)
        ev.check("create_ok", resp.get("status") == "ok", resp)
        rec = resp.get("receipt", {})
        ev.check("create_receipt",
                 rec.get("kind") == "lifecycle" and rec.get("operation") == "create"
                 and rec.get("state") == "preparing", rec)
        ev.log(f"create: ok Preparing create_us={create_us}")
        time.sleep(0.05)
        records = read_process_records(state_dir, base / "s")
        ev.check("create_nydusd_record", records.get("nydusd", {}).get("status") == "running", records)
        nydusd_pid = records["nydusd"]["pid"]
        pid_roles[nydusd_pid] = "nydusd"
        ev.check("nydusd_alive", nydusd_pid and os.path.exists(f"/proc/{nydusd_pid}"), nydusd_pid)
        ev.check("nydusd_sockets",
                 os.path.exists(base / "s" / "vhost.sock") and os.path.exists(base / "s" / "api.sock"),
                 f"{base / 's'}")
        cfg_path = base / "sb" / "nydusd-cfg.json"
        ev.check("nydusd_config_mode_0600",
                 cfg_path.is_file() and (os.stat(cfg_path).st_mode & 0o777) == 0o600,
                 oct(os.stat(cfg_path).st_mode & 0o777) if cfg_path.exists() else "missing")
        cfg_text = cfg_path.read_text() if cfg_path.exists() else ""
        ev.check("nydusd_config_fs_only",
                 '"store"' in cfg_text and "memserve" not in cfg_text
                 and '"block"' not in cfg_text and '"dax"' not in cfg_text, cfg_text[:300])

        # ---- start / guest ready ------------------------------------------
        op_id = "driver-start"
        start_t0 = now_us()
        req, resp = runtime_request(rt_sock, op_id, "sb-driver", 1, {"kind": "start"})
        start_ready_us = now_us() - start_t0
        ev.record_op(op_id, req, resp)
        ev.check("start_ok", resp.get("status") == "ok", resp)
        rec = resp.get("receipt", {})
        ev.check("start_receipt",
                 rec.get("kind") == "lifecycle" and rec.get("operation") == "start"
                 and rec.get("state") == "running", rec)
        ev.check("guest_ready_marker",
                 "FC1_GUEST_READY" in (base / "sb" / "guest.log").read_text(errors="replace")
                 if (base / "sb" / "guest.log").exists() else False,
                 base / "sb" / "guest.log")
        records = read_process_records(state_dir, base / "s")
        fc_pid = records.get("firecracker", {}).get("pid")
        nydusd_pid = records.get("nydusd", {}).get("pid")
        ev.check("start_process_records",
                 records.get("firecracker", {}).get("status") == "running"
                 and records.get("nydusd", {}).get("status") == "running", records)
        pid_roles[fc_pid] = "firecracker"
        pid_roles[nydusd_pid] = "nydusd"
        ev.check("firecracker_alive", fc_pid and os.path.exists(f"/proc/{fc_pid}"), fc_pid)
        ev.check("nydusd_alive_after_start", nydusd_pid and os.path.exists(f"/proc/{nydusd_pid}"), nydusd_pid)
        fifo = base / "sb" / "fifo"
        ev.check("fifo_and_fc_socket",
                 fifo.exists() and os.path.exists(base / "s" / "fc.sock")
                 and (os.stat(fifo).st_mode & 0o777) == 0o600,
                 f"fifo={fifo} mode={oct(os.stat(fifo).st_mode & 0o777) if fifo.exists() else 'missing'}")
        ev.log(f"start: ok Running guest_ready_us={start_ready_us} fc_pid={fc_pid} nydusd_pid={nydusd_pid}")

        scanner = LogScanner(base / "sb" / "guest.log", from_end=True)
        guest_ping(ev, fifo, scanner)

        # ---- stage A writes + checkpoint A --------------------------------
        guest_write(ev, fifo, scanner, "/guest-a.txt", "FC1_A_V1")
        guest_write(ev, fifo, scanner, "/guest-dir/note.txt", "FC1_NOTE_V1")
        guest_read(ev, fifo, scanner, "/guest-a.txt", "FC1_A_V1")
        guest_read(ev, fifo, scanner, "/guest-dir/note.txt", "FC1_NOTE_V1")

        def do_checkpoint(tag):
            op_id = f"driver-ckpt-{tag}"
            req, resp = runtime_request(rt_sock, op_id, "sb-driver", 1, {"kind": "checkpoint"})
            ev.record_op(op_id, req, resp)
            ev.check(f"checkpoint_{tag}_ok", resp.get("status") == "ok", resp)
            receipt = resp.get("receipt", {})
            ev.check(f"checkpoint_{tag}_receipt",
                     receipt.get("kind") == "checkpoint"
                     and receipt.get("state") == "running"
                     and receipt.get("watermark") == "published"
                     and receipt.get("manifest") is None
                     and receipt.get("manifest_depth") is None
                     and receipt.get("runtime_snapshot_ref") is None
                     and receipt.get("runtime_compat") is None, receipt)
            commit = receipt.get("commit")
            tree = receipt.get("tree_root")
            ev.check(f"checkpoint_{tag}_hash_shape",
                     isinstance(commit, str) and len(commit) == 64
                     and isinstance(tree, str) and len(tree) == 64
                     and set(commit) != {"0"}, f"commit={commit} tree={tree}")
            tm = receipt.get("timings", {})
            ev.check(f"checkpoint_{tag}_timings",
                     tm.get("total_us", 0) > 0 and tm.get("prepare_fs_us", 0) > 0
                     and tm.get("pause_us", 0) > 0 and tm.get("resume_us", 0) > 0, tm)
            status = unix_http_json(base / "s" / "api.sock", "GET", "/api/v2/agentvfs/status")
            ev.check(f"checkpoint_{tag}_nydusd_status",
                     status.get("branch") == "main" and status.get("commit") == commit
                     and status.get("head") == tree, status)
            _, sresp = runtime_request(rt_sock, f"driver-status-{tag}", "sb-driver", 1, {"kind": "status"})
            ev.check(f"checkpoint_{tag}_runtime_status",
                     sresp.get("status") == "ok"
                     and sresp.get("receipt", {}).get("last_published", {}).get("commit") == commit,
                     sresp)
            return receipt, tm

        checkpoint_a, tm_a = do_checkpoint("a")
        commit_a = checkpoint_a["commit"]
        tree_a = checkpoint_a["tree_root"]
        timings["checkpoint_a"] = tm_a
        commits.update({"a": commit_a, "tree_a": tree_a})
        ev.log(f"checkpoint A: commit={commit_a[:12]} tree={tree_a[:12]} timings={tm_a}")

        # ---- stage B writes + checkpoint B --------------------------------
        guest_write(ev, fifo, scanner, "/guest-a.txt", "FC1_A_DIRTY")
        guest_write(ev, fifo, scanner, "/guest-b.txt", "FC1_B_V1")
        guest_read(ev, fifo, scanner, "/guest-a.txt", "FC1_A_DIRTY")
        guest_read(ev, fifo, scanner, "/guest-b.txt", "FC1_B_V1")
        checkpoint_b, tm_b = do_checkpoint("b")
        commit_b = checkpoint_b["commit"]
        tree_b = checkpoint_b["tree_root"]
        timings["checkpoint_b"] = tm_b
        commits.update({"b": commit_b, "tree_b": tree_b})
        ev.check("checkpoint_b_advanced",
                 commit_b != commit_a and tree_b != tree_a
                 and checkpoint_b.get("lineage_advanced") is True,
                 f"a={commit_a[:12]} b={commit_b[:12]}")
        ev.log(f"checkpoint B: commit={commit_b[:12]} tree={tree_b[:12]} timings={tm_b}")

        # ---- rollback in-place to A ---------------------------------------
        records_before_rb = read_process_records(state_dir, base / "s")
        op_id = "driver-rollback-a"
        req, resp = runtime_request(
            rt_sock, op_id, "sb-driver", 1,
            {"kind": "rollback", "target": {"commit": commit_a, "manifest": None, "generation": 1},
             "mode": "inplace"},
        )
        ev.record_op(op_id, req, resp)
        ev.check("rollback_a_ok", resp.get("status") == "ok", resp)
        rb = resp.get("receipt", {})
        ev.check("rollback_a_receipt",
                 rb.get("kind") == "rollback" and rb.get("state") == "running"
                 and rb.get("target_commit") == commit_a and rb.get("target_manifest") is None
                 and rb.get("mode") == "inplace" and rb.get("generation") == 1
                 and isinstance(rb.get("resume_token"), str) and rb.get("resume_token"), rb)
        rb_tm = rb.get("timings", {})
        ev.check("rollback_a_timings",
                 rb_tm.get("drain_us", 0) > 0 and rb_tm.get("fs_us", 0) > 0
                 and rb_tm.get("resume_us", 0) > 0 and rb_tm.get("total_us", 0) > 0, rb_tm)
        timings["rollback_a"] = rb_tm
        guest_log_text = (base / "sb" / "guest.log").read_text(errors="replace")
        ev.check("rollback_drain_go_ack",
                 "RBDRAIN_SYNCED seq=1" in guest_log_text and "GO_ACK seq=1" in guest_log_text
                 and "RBDRAIN_WATCHDOG" not in guest_log_text, guest_log_text[-800:])
        records_after_rb = read_process_records(state_dir, base / "s")
        ev.check("rollback_same_process_identities",
                 records_after_rb.get("firecracker", {}).get("pid") == records_before_rb.get("firecracker", {}).get("pid")
                 and records_after_rb.get("nydusd", {}).get("pid") == records_before_rb.get("nydusd", {}).get("pid"),
                 f"before={records_before_rb} after={records_after_rb}")
        status = unix_http_json(base / "s" / "api.sock", "GET", "/api/v2/agentvfs/status")
        ev.check("rollback_a_nydusd_status",
                 status.get("branch") == "main" and status.get("commit") == commit_a
                 and status.get("head") == tree_a, status)
        guest_read(ev, fifo, scanner, "/guest-a.txt", "FC1_A_V1")
        guest_read(ev, fifo, scanner, "/guest-b.txt", "<missing>")
        guest_read(ev, fifo, scanner, "/guest-dir/note.txt", "FC1_NOTE_V1")
        ev.log(f"rollback A: drain_us={rb_tm.get('drain_us')} fs_us={rb_tm.get('fs_us')} resume_us={rb_tm.get('resume_us')}")

        # ---- stage C writes + checkpoint C --------------------------------
        guest_write(ev, fifo, scanner, "/guest-c.txt", "FC1_C_V1")
        guest_read(ev, fifo, scanner, "/guest-c.txt", "FC1_C_V1")
        checkpoint_c, tm_c = do_checkpoint("c")
        commit_c = checkpoint_c["commit"]
        tree_c = checkpoint_c["tree_root"]
        timings["checkpoint_c"] = tm_c
        commits.update({"c": commit_c, "tree_c": tree_c})
        ev.check("checkpoint_c_advanced",
                 commit_c not in (commit_a, commit_b) and tree_c not in (tree_a, tree_b)
                 and checkpoint_c.get("lineage_advanced") is True,
                 f"c={commit_c[:12]}")
        ev.log(f"checkpoint C: commit={commit_c[:12]} tree={tree_c[:12]} timings={tm_c}")

        # ---- fs_only boundaries + second-writer refusal -------------------
        boundary_cases = [
            ("restore", {"kind": "restore", "target": {"commit": commit_a, "manifest": None, "generation": 1}}),
            ("land", {"kind": "land", "artifact": {
                "operation_id": "driver-land", "manifest": "55" * 32, "manifest_depth": 1}}),
            ("fork", {"kind": "fork", "parent": {"commit": commit_a, "manifest": None, "generation": 1},
                      "children": [{"sandbox_id": "sb-child", "generation": 1}]}),
            ("rollback_restore", {"kind": "rollback",
                                  "target": {"commit": commit_a, "manifest": None, "generation": 1},
                                  "mode": "restore"}),
        ]
        boundaries = {}
        for name, body in boundary_cases:
            oid = f"driver-boundary-{name}"
            req, resp = runtime_request(rt_sock, oid, "sb-driver", 1, body)
            ev.record_op(oid, req, resp)
            kind = resp.get("error", {}).get("kind")
            boundaries[name] = kind
            ev.check(f"boundary_{name}_not_implemented",
                     resp.get("status") == "error" and kind == "not_implemented", resp)
        # unknown rollback target must be rejected (not NotImplemented)
        oid = "driver-rollback-unknown"
        req, resp = runtime_request(
            rt_sock, oid, "sb-driver", 1,
            {"kind": "rollback", "target": {"commit": "ab" * 32, "manifest": None, "generation": 1},
             "mode": "inplace"},
        )
        ev.record_op(oid, req, resp)
        boundaries["rollback_unknown"] = resp.get("error", {}).get("kind")
        ev.check("boundary_rollback_unknown_rejected",
                 resp.get("status") == "error"
                 and resp.get("error", {}).get("kind") == "invalid_state", resp)

        # second sandbox on the same store while nydusd holds writer.lock
        oid = "driver-create-second"
        req, resp = runtime_request(rt_sock, oid, "sb-second", 1,
                                    {"kind": "create", "config": second_config})
        ev.record_op(oid, req, resp)
        second_err = resp.get("error", {}).get("kind")
        ev.check("double_writer_second_sandbox_refused",
                 resp.get("status") == "error" and second_err == "writer_lease_held", resp)
        ev.log(f"boundaries: {boundaries}; double-writer second sandbox refused: {second_err}")

        # ---- status burst + stop ------------------------------------------
        records_running = read_process_records(state_dir, base / "s")
        run_fc_pid = records_running.get("firecracker", {}).get("pid")
        run_nydusd_pid = records_running.get("nydusd", {}).get("pid")
        oid = "driver-stop"
        req, resp = runtime_request(rt_sock, oid, "sb-driver", 1, {"kind": "stop"})
        ev.record_op(oid, req, resp)
        ev.check("stop_ok", resp.get("status") == "ok" and resp.get("receipt", {}).get("state") == "stopped", resp)
        ev.check("stop_processes_gone",
                 wait_for(lambda: not os.path.exists(f"/proc/{run_fc_pid}")
                          and not os.path.exists(f"/proc/{run_nydusd_pid}"), 5.0),
                 f"fc={run_fc_pid} nydusd={run_nydusd_pid}")
        leaked_procs = wait_for(lambda: scan_role_processes(base, include_runtime=False) == [],
                                3.0)
        sandbox_procs = scan_role_processes(base, include_runtime=False)
        ev.check("stop_no_sandbox_process_leaks", not sandbox_procs and bool(leaked_procs),
                 sandbox_procs)
        sockets_after_stop = {
            "vhost": os.path.lexists(base / "s" / "vhost.sock"),
            "nydusd_api": os.path.lexists(base / "s" / "api.sock"),
            "fc_api": os.path.lexists(base / "s" / "fc.sock"),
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
        records_stopped = read_process_records(state_dir, base / "s")
        ev.check("stop_process_records_stopped",
                 records_stopped.get("firecracker", {}).get("status") == "stopped"
                 and records_stopped.get("nydusd", {}).get("status") == "stopped", records_stopped)

        # fd leak checks on the live server after stop
        fds_after_stop = read_fd_targets(server.server_pid)
        stale_fds = [target for target in fds_after_stop.values()
                     if target.startswith(str(base)) and not os.path.exists(target)]
        ev.check("stop_no_stale_server_fds", not stale_fds, stale_fds)
        ev.log(f"server fds: baseline={len(baseline_fds)} after_stop={len(fds_after_stop)}")

        # ---- recover -------------------------------------------------------
        op_id = "driver-recover"
        recover_t0 = now_us()
        req, resp = runtime_request(rt_sock, op_id, "sb-driver", 1, {"kind": "recover"})
        recover_us = now_us() - recover_t0
        timings["recover_us"] = recover_us
        ev.record_op(op_id, req, resp)
        ev.check("recover_ok", resp.get("status") == "ok", resp)
        recovery = resp.get("receipt", {})
        ev.check("recover_receipt",
                 recovery.get("kind") == "recovery"
                 and recovery.get("committed_truth") == "cas"
                 and recovery.get("head") == commit_c
                 and recovery.get("lineage_advanced") is False
                 and recovery.get("fabricated_publication") is False
                 and recovery.get("pending", {}).get("kind") == "none", recovery)
        recovered_commits = sorted(cp.get("commit") for cp in recovery.get("checkpoints", []))
        ev.check("recover_cas_lineage",
                 recovered_commits == sorted([commit_c, commit_a])
                 and commit_b in recovery.get("orphaned_commits", []),
                 f"commits={recovered_commits} orphaned={recovery.get('orphaned_commits')}")
        _, sresp = runtime_request(rt_sock, "driver-status-recovered", "sb-driver", 1, {"kind": "status"})
        ev.check("recover_status_stopped",
                 sresp.get("status") == "ok"
                 and sresp.get("receipt", {}).get("state") == "stopped"
                 and sresp.get("receipt", {}).get("last_published", {}).get("commit") == commit_c,
                 sresp)

        # status burst fd stability
        fds_before_burst = read_fd_targets(server.server_pid)
        burst_t0 = now_us()
        for index in range(20):
            _, sresp = runtime_request(rt_sock, f"driver-burst-{index}", "sb-driver", 1, {"kind": "status"})
            if sresp.get("status") != "ok":
                raise CheckError(f"status burst {index} failed: {sresp}")
        burst_us = now_us() - burst_t0
        timings["status_burst_20_us"] = burst_us
        fds_after_burst = read_fd_targets(server.server_pid)
        stale_after_burst = [target for target in fds_after_burst.values()
                             if target.startswith(str(base)) and not os.path.exists(target)]
        ev.check("status_burst_no_fd_growth",
                 len(fds_after_burst) == len(fds_before_burst)
                 and len(fds_after_burst) == len(fds_after_stop),
                 f"before={len(fds_before_burst)} after={len(fds_after_burst)} stop={len(fds_after_stop)}")
        ev.check("status_burst_no_stale_fds", not stale_after_burst, stale_after_burst)
        ev.log(f"recover: CAS head={commit_c[:12]} checkpoints=C+A orphaned=B; status burst 20 in {burst_us}us")

        # ---- graceful shutdown -> stale socket -> restart -----------------
        sampler_tid_roles = {}
        if sampler is not None:
            sampler_tid_roles = dict(sampler.tid_roles)
            sampler_result = sampler.finish()
            sampler = None
        else:
            sampler_result = None
        # stop sampler before server exit so no post-exit race
        primary_server_pid = server.server_pid

        rc1 = stop_server(server)
        ev.check("server_graceful_shutdown",
                 rc1 == 0 and not os.path.exists(rt_sock_s),
                 f"rc={rc1} socket_exists={os.path.exists(rt_sock_s)}")
        after_shutdown_procs = wait_for(
            lambda: scan_role_processes(base, include_runtime=True) == [], 3.0)
        leaked_after_shutdown = scan_role_processes(base, include_runtime=True)
        ev.check("shutdown_no_process_leaks", bool(after_shutdown_procs), leaked_after_shutdown)
        server = None

        # create a stale socket file and restart the Runtime on the same state dir
        stale = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        stale.bind(rt_sock_s)
        stale.close()
        ev.check("stale_socket_file_present", os.path.lexists(rt_sock_s), rt_sock_s)
        server2 = start_server(base, sandbox, rt_sock, state_dir, False, "restart")
        ev.check("stale_socket_takeover", server2.server_pid > 0, f"pid={server2.server_pid}")
        _, sresp = runtime_request(rt_sock, "driver-status-after-restart", "sb-driver", 1, {"kind": "status"})
        ev.record_op("driver-status-after-restart", {"op": "status"}, sresp)
        ev.check("restart_status_stopped",
                 sresp.get("status") == "ok"
                 and sresp.get("receipt", {}).get("state") == "stopped"
                 and sresp.get("receipt", {}).get("last_published", {}).get("commit") == commit_c,
                 sresp)
        op_id = "driver-recover-after-restart"
        req, resp = runtime_request(rt_sock, op_id, "sb-driver", 1, {"kind": "recover"})
        ev.record_op(op_id, req, resp)
        ev.check("restart_recover_ok", resp.get("status") == "ok", resp)
        rr = resp.get("receipt", {})
        rr_commits = sorted(cp.get("commit") for cp in rr.get("checkpoints", []))
        ev.check("restart_recover_cas_truth",
                 rr.get("committed_truth") == "cas" and rr.get("head") == commit_c
                 and rr_commits == sorted([commit_c, commit_a])
                 and rr.get("fabricated_publication") is False, rr)
        rc2 = stop_server(server2)
        ev.check("restart_server_graceful_shutdown",
                 rc2 == 0 and not os.path.exists(rt_sock_s),
                 f"rc={rc2} socket_exists={os.path.exists(rt_sock_s)}")
        server2 = None
        post_procs = scan_role_processes(base, include_runtime=True)
        ev.check("final_no_process_leaks", not post_procs, post_procs)

        # ---- metrics --------------------------------------------------------
        pss = sampler_result
        store_opens = None
        if metrics_enabled:
            trace_roles = dict(sampler_tid_roles)
            trace_roles.update(pid_roles)
            store_opens = parse_strace_opens(
                base / "strace-primary.log", base / "store", trace_roles)
        summary["metrics"] = {
            "instrumentation": metrics_enabled,
            "pss": pss if metrics_enabled else None,
            "store_opens": store_opens if metrics_enabled else None,
        }
        all_timings = {
            "create_us": create_us,
            "start_ready_us": start_ready_us,
            "recover_us": recover_us,
            "status_burst_20_us": burst_us,
        }
        all_timings.update({k: v for k, v in timings.items()
                            if k.startswith("checkpoint") or k.startswith("rollback")})
        summary["timings"] = all_timings
        summary["commits"] = commits
        summary["pids"] = {k: v for k, v in sorted(pid_roles.items())}
        summary["guest"] = {
            "ping": True,
            "a": "FC1_A_V1",
            "b_dirty": "FC1_A_DIRTY",
            "c": "FC1_C_V1",
            "rollback_a_reads": {"guest-a.txt": "FC1_A_V1", "guest-b.txt": "<missing>"},
        }
        summary["boundaries"] = boundaries
        summary["double_writer"] = {
            "second_server_rc": second.returncode,
            "second_server_refused": "writer_lease_held" in second_text,
            "second_sandbox_error_kind": second_err,
            "writer_lock_free_after_stop": lock_free,
        }
        summary["stale_socket_takeover"] = True
        summary["restart"] = {
            "status_after_restart": "stopped",
            "last_published_after_restart": commit_c,
            "recover_head_after_restart": rr.get("head"),
            "recover_checkpoints_after_restart": rr_commits,
        }
        summary["leaks"] = {
            "sandbox_processes_after_stop": sandbox_procs,
            "processes_after_shutdown": leaked_after_shutdown,
            "processes_after_restart_shutdown": post_procs,
            "sockets_after_stop": sockets_after_stop,
            "runtime_socket_after_shutdown": os.path.exists(rt_sock_s),
            "stale_server_fds_after_stop": stale_fds,
            "stale_server_fds_after_status_burst": stale_after_burst,
            "server_fd_baseline": len(baseline_fds),
            "server_fd_after_stop": len(fds_after_stop),
            "server_fd_after_status_burst": len(fds_after_burst),
        }
        if metrics_enabled:
            ev.check("metrics_pss_available",
                     pss and pss.get("sample_count", 0) > 0, pss)
            roles = (pss or {}).get("role_stats", {})
            ev.check("metrics_pss_roles",
                     all(roles.get(role, {}).get("samples", 0) > 0
                         and roles.get(role, {}).get("pss_peak_bytes", 0) > 0
                         for role in ("runtime", "nydusd", "firecracker")), roles)
            ev.check("metrics_store_opens",
                     store_opens and store_opens.get("total_store_opens", 0) > 0, store_opens)
        summary["result"] = "pass"
        summary["checks"] = ev.checks
        summary["evidence_dir"] = str(base)
        write_summary(base, summary)
        ev.log("RESULT: PASS")
        return 0
    except Exception as error:  # noqa: BLE001
        ev.log(f"FAIL: {error}")
        summary["result"] = "fail"
        summary["error"] = str(error)
        summary["checks"] = ev.checks
        summary["evidence_dir"] = str(base)
        if "timings" not in summary:
            summary["timings"] = {}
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
        # best-effort cleanup of any sandbox-role process scoped to this base
        for proc in scan_role_processes(base, include_runtime=True):
            try:
                os.kill(proc["pid"], signal.SIGKILL)
            except OSError:
                pass


if __name__ == "__main__":
    sys.exit(main())
PY
  chmod +x "$DRIVER"
}

stage_preflight() {
  local logf="$LOGS/preflight.log"
  : > "$logf"
  resolve_p0 || true
  resolve_fc || true
  prepare_tools || true
  local missing tools_missing t
  missing=$(prereq_missing)
  tools_missing=""
  for t in python3 cpio gzip curl strace sha256sum git cargo; do
    command -v "$t" >/dev/null 2>&1 || tools_missing="$tools_missing $t"
  done
  [[ -x $TOOLS/nydus-image ]] || tools_missing="$tools_missing nydus-image"
  [[ -x $TOOLS/cas-digest ]] || tools_missing="$tools_missing cas-digest"
  local src_base branch wt_dirty kvm=0 uffd=0
  src_base=$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)
  branch=$(git -C "$ROOT" rev-parse --abbrev-ref HEAD 2>/dev/null || echo unknown)
  wt_dirty=$(git -C "$ROOT" status --porcelain 2>/dev/null | wc -l | tr -d ' ')
  kvm_ok && kvm=1 || true
  uffd_ok && uffd=1 || true
  mkdir -p "$TOOLS" "$TOOLS_BIN" "$TMP" "$SOCKETS" "$FIXTURE" "$FC_TEST_ROOT"
  write_driver_script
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
    echo "repo_bin=$(repo_bin_path)"
    echo "store_dump_bin=$(store_dump_bin_path)"
    echo "source_base=$src_base"
    echo "branch=$branch"
    echo "worktree=$ROOT"
    echo "worktree_dirty_files=$wt_dirty"
    echo "kvm_ok=$kvm"
    echo "uffd_ok=$uffd"
    echo "path_bytes=$(printf '%s' "$B" | wc -c | tr -d ' ')"
  } > "$EVIDENCE/preflight.env"
  hash_files "$EVIDENCE/fixture-hashes.txt" \
    "$P0/vmlinuz" "$P0/boot.rafs" "$P0/irfs2/bin/busybox" \
    "$P0/irfs2/lib/modules/virtiofs.ko" "$P0/rootfs/p0probe"
  if [[ -x $(firecracker_bin_path) && -x $(nydusd_bin_path) && \
        -x $(sandbox_bin_path) && -x $(repo_bin_path) && \
        -x $(store_dump_bin_path) ]]; then
    hash_files "$EVIDENCE/binary-hashes.txt" \
      "$(firecracker_bin_path)" "$(nydusd_bin_path)" "$(sandbox_bin_path)" \
      "$(repo_bin_path)" "$(store_dump_bin_path)"
  else
    rm -f "$EVIDENCE/binary-hashes.txt"
  fi
  hash_files "$EVIDENCE/runner-hashes.txt" "$ROOT/scripts/gate50-sandbox-runtime-phase1.sh"
  {
    echo "fixture_hashes=$EVIDENCE/fixture-hashes.txt"
    echo "binary_hashes=$EVIDENCE/binary-hashes.txt"
  } >> "$EVIDENCE/preflight.env" 2>/dev/null || true
  local all_missing="${missing}${tools_missing}"
  if [[ -n $all_missing ]]; then
    write_status preflight BLOCKED 2 "missing:${all_missing}"
    return 0
  fi
  write_status preflight PASS 0 "kvm=1 p0=$P0 fc=$FC_BIN profile=$PROFILE source=$src_base"
}

ensure_binaries() {
  local need=0 name
  for name in agentvfs-sandbox nydusd agentvfs-repo store_dump; do
    [[ -x $(built_bin_path "$name") ]] || need=1
  done
  if [[ $need == 1 ]]; then
    log "build: auto-building $PROFILE runtime binaries"
    local rc=0
    (
      cd "$ROOT" || exit 1
      cargo build --locked ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"} -p agentvfs \
        --bin agentvfs-sandbox --bin agentvfs-repo --bin store_dump &&
      cargo build --locked ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"} -p nydusd
    ) >>"$LOGS/build-auto.log" 2>&1 || rc=$?
    [[ $rc -eq 0 ]] || return "$rc"
  fi
  for name in agentvfs-sandbox nydusd agentvfs-repo store_dump; do
    [[ -x $(built_bin_path "$name") ]] || return 1
  done
  if [[ ! -x $(nydusd_bin_path) || ! -x $(sandbox_bin_path) || \
        ! -x $(repo_bin_path) || ! -x $(store_dump_bin_path) || \
        ! -x $(firecracker_bin_path) ]]; then
    publish_immutable_binaries || return 1
  fi
  export AGENTVFS_NYDUSD_BIN="$(nydusd_bin_path)"
  export AGENTVFS_FC_BIN="$(firecracker_bin_path)"
  export AGENTVFS_SANDBOX_BIN="$(sandbox_bin_path)"
  [[ -x $(firecracker_bin_path) && -x $(nydusd_bin_path) && \
     -x $(sandbox_bin_path) && -x $(repo_bin_path) && \
     -x $(store_dump_bin_path) ]]
}

stage_build() {
  local logf="$LOGS/build.log"
  : > "$logf"
  if ! command -v cargo >/dev/null 2>&1; then
    write_status build BLOCKED 2 "cargo not installed"
    return 0
  fi
  log "build: $PROFILE worktree binaries (agentvfs-sandbox/agentvfs-repo/store_dump + nydusd)"
  local rc=0
  (
    cd "$ROOT" || exit 1
    cargo build --locked ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"} -p agentvfs \
      --bin agentvfs-sandbox --bin agentvfs-repo --bin store_dump &&
    cargo build --locked ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"} -p nydusd
  ) >>"$logf" 2>&1 || rc=$?
  local publish_rc=0
  if [[ $rc -eq 0 ]]; then
    publish_immutable_binaries >>"$logf" 2>&1 || publish_rc=$?
    if [[ $publish_rc -eq 0 ]]; then
      write_binary_copies_manifest "$EVIDENCE/binary-copies.tsv" >>"$logf" 2>&1 || publish_rc=$?
    fi
  fi
  hash_files "$EVIDENCE/binary-hashes.txt" \
    "$(firecracker_bin_path)" "$(nydusd_bin_path)" "$(sandbox_bin_path)" \
    "$(repo_bin_path)" "$(store_dump_bin_path)"
  hash_files "$EVIDENCE/runner-hashes.txt" "$ROOT/scripts/gate50-sandbox-runtime-phase1.sh"
  if [[ $rc -eq 0 && $publish_rc -eq 0 && \
        -x $(firecracker_bin_path) && -x $(sandbox_bin_path) && \
        -x $(nydusd_bin_path) && -x $(repo_bin_path) && \
        -x $(store_dump_bin_path) ]]; then
    write_status build PASS 0 "profile=$PROFILE target=$TARGET immutable_copies=$TOOLS_BIN binaries=sandbox,nydusd,repo,store_dump,firecracker"
  else
    local fail_rc=$rc
    if [[ $fail_rc -eq 0 && $publish_rc -ne 0 ]]; then fail_rc=$publish_rc; fi
    write_status build FAIL "$fail_rc" "profile=$PROFILE rc=$rc publish_rc=$publish_rc see $logf"
  fi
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

stage_target_suite() { # <stage> <target> <min_passed>
  local stage=$1 target=$2 min=$3
  if ! command -v cargo >/dev/null 2>&1; then
    write_status "$stage" BLOCKED 2 "cargo not installed"
    return 0
  fi
  run_cargo_target_test "$stage" "$target"
  if [[ $TEST_RC -eq 0 && $TEST_FAILED -eq 0 && $TEST_PASSED -ge $min ]]; then
    write_status "$stage" PASS 0 "passed=$TEST_PASSED failed=$TEST_FAILED ignored=$TEST_IGNORED target=$target"
  else
    write_status "$stage" FAIL "$TEST_RC" "passed=$TEST_PASSED failed=$TEST_FAILED ignored=$TEST_IGNORED (min=$min) see $LOGS/$stage.log"
  fi
}

stage_contract() { stage_target_suite contract sandbox_runtime 40; }
stage_process() { stage_target_suite process sandbox_runtime_process 31; }
stage_service() { stage_target_suite service sandbox_runtime_service 42; }

stage_fc() {
  local missing
  missing=$(prereq_missing)
  if [[ -n $missing ]]; then
    write_status fc BLOCKED 2 "missing prerequisite: $missing"
    return 0
  fi
  if ! command -v cargo >/dev/null 2>&1; then
    write_status fc BLOCKED 2 "cargo not installed"
    return 0
  fi
  if ! ensure_binaries; then
    write_status fc FAIL 1 "runtime binary auto-build failed; see $LOGS/build-auto.log"
    return 1
  fi
  mkdir -p "$FC_TEST_ROOT"
  if ! record_exec_hashes "$EVIDENCE/fc-exec-hashes.txt"; then
    write_status fc FAIL 1 "exec hash recording failed"
    return 1
  fi
  rm -rf "$FC_TEST_ROOT/real-life" "$FC_TEST_ROOT/real-kill" \
         "$FC_TEST_ROOT/real-persist-create" "$FC_TEST_ROOT/real-persist-start"
  run_cargo_target_test fc sandbox_runtime_fc
  local real_count
  real_count=$(grep -c '^real::real_kvm_' "$EVIDENCE/fc-tests.tsv" 2>/dev/null || echo 0)
  local check_rc=0
  FC_ROOT="$FC_TEST_ROOT" OUT="$EVIDENCE/fc-evidence-check.json" \
    python3 - <<'PY' || check_rc=$?
import json, os, pathlib, stat
root = pathlib.Path(os.environ["FC_ROOT"])
errors = []
dirs = ["real-life", "real-kill", "real-persist-create", "real-persist-start"]
summaries = {}
for name in dirs:
    path = root / name / "summary.json"
    if not path.is_file():
        errors.append(f"{name}: summary.json missing")
        continue
    try:
        doc = json.loads(path.read_text())
    except Exception as exc:
        errors.append(f"{name}: bad summary json: {exc}")
        continue
    summaries[name] = {"result": doc.get("result"), "scenario": doc.get("scenario"),
                       "evidence_dir": str(root / name)}
    if doc.get("result") != "pass":
        errors.append(f"{name}: result={doc.get('result')}")
    if not (root / name / "transcript.log").is_file():
        errors.append(f"{name}: transcript.log missing")
leaks = []
for entry in os.scandir("/proc"):
    if not entry.name.isdigit():
        continue
    pid = int(entry.name)
    if pid == os.getpid():
        continue
    try:
        raw = pathlib.Path(f"/proc/{pid}/cmdline").read_bytes()
    except OSError:
        continue
    parts = [p.decode("utf-8", "replace") for p in raw.split(b"\0") if p]
    if not parts:
        continue
    base = os.path.basename(parts[0])
    if base not in ("nydusd", "firecracker", "agentvfs-sandbox"):
        continue
    if any(str(root) in arg for arg in parts):
        leaks.append({"pid": pid, "role": base, "argv": parts[:4]})
if leaks:
    errors.append(f"leaked processes: {leaks}")
sockets = []
for name in dirs:
    d = root / name
    if not d.is_dir():
        continue
    for dirpath, _, files in os.walk(d):
        for fname in files:
            p = pathlib.Path(dirpath) / fname
            try:
                mode = p.stat().st_mode
            except OSError:
                continue
            if stat.S_ISSOCK(mode) or stat.S_ISFIFO(mode):
                sockets.append(str(p))
if sockets:
    errors.append(f"leftover sockets/fifos in real evidence dirs: {sockets[:10]}")
result = {"ok": not errors, "errors": errors, "summaries": summaries,
          "leaked_processes": leaks, "leftover_sockets_or_fifos": sockets,
          "legacy_note": "real FC tests are Runtime-path evidence"}
pathlib.Path(os.environ["OUT"]).write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
print(json.dumps({"ok": result["ok"], "errors": errors}, indent=2))
raise SystemExit(0 if result["ok"] else 1)
PY
  if [[ $TEST_RC -eq 0 && $TEST_FAILED -eq 0 && $TEST_PASSED -ge 30 && \
        $real_count -ge 4 && $check_rc -eq 0 ]]; then
    write_status fc PASS 0 \
      "passed=$TEST_PASSED failed=$TEST_FAILED ignored=$TEST_IGNORED real_kvm=$real_count exec_hashes=$EVIDENCE/fc-exec-hashes.txt evidence=$FC_TEST_ROOT"
  else
    local fail_rc=$TEST_RC
    if [[ $fail_rc -eq 0 && $check_rc -ne 0 ]]; then fail_rc=$check_rc; fi
    write_status fc FAIL "$fail_rc" \
      "passed=$TEST_PASSED failed=$TEST_FAILED real_kvm=$real_count check_rc=$check_rc see $LOGS/fc.log"
  fi
}

stage_rust() {
  if ! command -v cargo >/dev/null 2>&1; then
    write_status rust BLOCKED 2 "cargo not installed"
    return 0
  fi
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
  if [[ $rc -eq 0 && $failed -eq 0 && $passed -ge 1300 ]]; then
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
  local clippy_target=${PHASE1_CLIPPY_TARGET:-$B/target-clippy}
  log "clippy: cargo clippy --workspace --locked -- -D warnings (target=$clippy_target)"
  if [[ ${PHASE1_CLIPPY_CLEAN:-1} == 1 ]]; then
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
    echo "clean_target=$([[ ${PHASE1_CLIPPY_CLEAN:-1} == 1 ]] && echo yes || echo no)"
    echo "rc=$rc"
    echo "warning_diagnostics=$diag_warnings"
    echo "warning_lines=$warnings"
    echo "error_lines=$errors"
    grep -E '^warning:|^error:|generated .* warning' "$logf" || true
  } > "$EVIDENCE/clippy-summary.txt"
  if [[ $rc -eq 0 ]]; then
    write_status clippy PASS 0 "warnings=$diag_warnings errors=$errors (clean=$([[ ${PHASE1_CLIPPY_CLEAN:-1} == 1 ]] && echo yes || echo no))"
  else
    write_status clippy FAIL "$rc" "warnings=$diag_warnings errors=$errors (see $logf)"
  fi
}

driver_args() { # <base> <metrics>
  local base=$1 metrics=$2
  printf '%s\n' \
    --base "$base" \
    --p0 "$P0" \
    --nydusd "$(nydusd_bin_path)" \
    --firecracker "$(firecracker_bin_path)" \
    --sandbox "$(sandbox_bin_path)" \
    --store-dump "$(store_dump_bin_path)" \
    --metrics "$metrics"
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
  rm -rf "$base"
  log "driver: real Runtime fs_only lifecycle (agentvfs-sandbox serve --backend fc, UDS)"
  if ! record_exec_hashes "$EVIDENCE/driver-exec-hashes.txt"; then
    write_status driver FAIL 1 "exec hash recording failed"
    return 1
  fi
  local rc=0
  local -a dargs
  mapfile -t dargs < <(driver_args "$base" 1)
  (cd "$ROOT" && python3 "$DRIVER" "${dargs[@]}") >"$LOGS/driver.log" 2>&1 || rc=$?
  if [[ -f $base/summary.json ]]; then
    cp "$base/summary.json" "$EVIDENCE/runtime-fs-only-driver.json"
  fi
  local vrc=0
  DRIVER_SUMMARY="$EVIDENCE/runtime-fs-only-driver.json" \
    DRIVER_CHECK="$EVIDENCE/driver-check.json" \
    METRICS_OUT="$EVIDENCE/phase1-metrics.json" \
    DRIVER_EXEC_HASHES="$EVIDENCE/driver-exec-hashes.txt" \
    BIN_DIR="$TOOLS_BIN" \
    python3 - <<'PY' || vrc=$?
import hashlib, json, os, pathlib
summary_path = pathlib.Path(os.environ["DRIVER_SUMMARY"])
check_path = pathlib.Path(os.environ["DRIVER_CHECK"])
metrics_path = pathlib.Path(os.environ["METRICS_OUT"])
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
        "create_ok", "start_ok", "guest_ready_marker", "guest_ping",
        "guest_read:/guest-a.txt", "checkpoint_a_ok", "checkpoint_b_ok",
        "rollback_a_ok", "checkpoint_c_ok", "double_writer_second_sandbox_refused",
        "boundary_restore_not_implemented", "boundary_land_not_implemented",
        "boundary_fork_not_implemented", "boundary_rollback_restore_not_implemented",
        "stop_ok", "stop_no_sandbox_process_leaks", "stop_sockets_and_fifo_removed",
        "stop_writer_lock_free", "stop_no_stale_server_fds", "recover_ok",
        "recover_cas_lineage", "status_burst_no_fd_growth", "status_burst_no_stale_fds",
        "stale_socket_takeover", "restart_status_stopped", "restart_recover_ok",
        "final_no_process_leaks", "metrics_pss_available", "metrics_pss_roles",
        "metrics_store_opens",
    ]
    missing_checks = [name for name in required_checks if checks_by_name.get(name) is not True]
    if missing_checks:
        errors.append(f"driver missing required checks: {missing_checks}")
    timings = doc.get("timings", {})
    for key in ("create_us", "start_ready_us", "recover_us"):
        if not isinstance(timings.get(key), (int, float)) or timings.get(key, 0) <= 0:
            errors.append(f"timing {key} missing/non-positive: {timings.get(key)}")
    for ckpt in ("checkpoint_a", "checkpoint_b", "checkpoint_c"):
        tm = timings.get(ckpt, {})
        for field in ("total_us", "prepare_fs_us", "pause_us", "resume_us"):
            if not isinstance(tm.get(field), (int, float)) or tm.get(field, 0) <= 0:
                errors.append(f"{ckpt}.{field} missing/non-positive: {tm.get(field)}")
    rbtm = timings.get("rollback_a", {})
    for field in ("total_us", "drain_us", "fs_us", "resume_us"):
        if not isinstance(rbtm.get(field), (int, float)) or rbtm.get(field, 0) <= 0:
            errors.append(f"rollback_a.{field} missing/non-positive: {rbtm.get(field)}")
    leaks = doc.get("leaks", {})
    if leaks.get("sandbox_processes_after_stop") or leaks.get("processes_after_shutdown") \
       or leaks.get("processes_after_restart_shutdown"):
        errors.append(f"driver leaked processes: {leaks}")
    if any(leaks.get("sockets_after_stop", {}).values()) or leaks.get("runtime_socket_after_shutdown"):
        errors.append(f"driver leaked sockets: {leaks}")
    if leaks.get("stale_server_fds_after_stop") or leaks.get("stale_server_fds_after_status_burst"):
        errors.append(f"driver stale server fds: {leaks}")
    dw = doc.get("double_writer", {})
    if not (dw.get("second_server_refused") and dw.get("second_sandbox_error_kind") == "writer_lease_held"
            and dw.get("writer_lock_free_after_stop")):
        errors.append(f"double-writer flags not all true: {dw}")
    if doc.get("stale_socket_takeover") is not True:
        errors.append("stale_socket_takeover not true")
    boundaries = doc.get("boundaries", {})
    for name in ("restore", "land", "fork", "rollback_restore"):
        if boundaries.get(name) != "not_implemented":
            errors.append(f"boundary {name}={boundaries.get(name)}")
    if boundaries.get("rollback_unknown") != "invalid_state":
        errors.append(f"boundary rollback_unknown={boundaries.get('rollback_unknown')}")
    metrics = doc.get("metrics", {})
    pss = metrics.get("pss")
    store_opens = metrics.get("store_opens")
    if metrics.get("instrumentation") is not True or not pss or pss.get("sample_count", 0) <= 0:
        errors.append(f"PSS metrics missing: {pss}")
    if pss:
        roles = pss.get("role_stats", {})
        for role in ("runtime", "nydusd", "firecracker"):
            if roles.get(role, {}).get("samples", 0) <= 0 or roles.get(role, {}).get("pss_peak_bytes", 0) <= 0:
                errors.append(f"PSS role {role} not observed: {roles.get(role)}")
    if not store_opens or store_opens.get("total_store_opens", 0) <= 0:
        errors.append(f"store-open metrics missing: {store_opens}")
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
            if exec_hashes.get(str(pathlib.Path(info["path"])) ) != digest:
                errors.append(f"driver binary {label} not matched by exec hash file: {info['path']}")
    leak_counts = {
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
    }
    metrics_doc = {
        "schema_version": "phase1-runtime-fs-only-metrics-v1",
        "runtime_path_evidence": True,
        "source": "evidence/runtime-fs-only-driver.json",
        "timings": timings,
        "pss": pss,
        "store_opens": store_opens,
        "leak_counts": leak_counts,
        "no_improvement_claim": True,
        "notes": [
            "Start/ready/prepare are wall/receipt timings from the real Runtime fs_only driver.",
            "PSS is sampled externally at 50 ms per role (runtime/nydusd/firecracker).",
            "Store opens are counted from strace openat/openat2/open calls under the sandbox store.",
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
  if [[ $rc -eq 0 && $vrc -eq 0 ]]; then
    write_status driver PASS 0 "result=pass metrics=$EVIDENCE/phase1-metrics.json exec_hashes=$EVIDENCE/driver-exec-hashes.txt evidence=$EVIDENCE/runtime-fs-only-driver.json"
  else
    local fail_rc=$rc
    if [[ $fail_rc -eq 0 && $vrc -ne 0 ]]; then fail_rc=$vrc; fi
    write_status driver FAIL "$fail_rc" "driver_rc=$rc verify_rc=$vrc see $LOGS/driver.log"
  fi
}

run_legacy_gate() { # <stage> <script> <pass_regex> <skip_regex> <outname>
  local stage=$1 script=$2 pass_pat=$3 skip_pat=$4 outname=$5
  local missing
  missing=$(prereq_missing)
  if [[ -n $missing ]]; then
    write_status "$stage" BLOCKED 2 "missing prerequisite: $missing; legacy_regression_only=true runtime_path_evidence=false"
    return 0
  fi
  if ! ensure_binaries; then
    write_status "$stage" FAIL 1 "runtime binary auto-build failed; legacy_regression_only=true runtime_path_evidence=false"
    return 1
  fi
  local logf="$LOGS/$stage.log"
  local gdir="$OUT/$outname"
  rm -rf "$gdir"
  mkdir -p "$gdir"
  local gate_fc
  gate_fc=$(firecracker_bin_path)
  [[ -x $gate_fc ]] || gate_fc=$FC_BIN
  local rc=0
  log "$stage: legacy regression gate (NOT Runtime-path evidence) OUT=$gdir bash $script"
  (
    cd "$ROOT" || exit 1
    OUT="$gdir" P0="$P0" FC_BIN="$gate_fc" BUILD_PROFILE=debug \
      CARGO_TARGET_DIR="$TARGET" TMPDIR="$TMP" \
      PYTHONDONTWRITEBYTECODE=1 AGENTVFS_GATE_SOCKET_ROOT="$SOCKETS" \
      bash "$ROOT/scripts/$script"
  ) >"$logf" 2>&1 || rc=$?
  local pass_line=""
  pass_line=$(grep -E "$pass_pat" "$logf" | tail -1 || true)
  {
    echo "command=bash scripts/$script"
    echo "kind=legacy_regression_only"
    echo "runtime_path_evidence=false"
    echo "rc=$rc"
    echo "out=$gdir"
    echo "pass_line=$pass_line"
    grep -E "$pass_pat" "$logf" | tail -3 || true
  } > "$EVIDENCE/$stage-summary.txt"
  if [[ $rc -eq 0 ]] && grep -qE "$pass_pat" "$logf"; then
    write_status "$stage" PASS 0 "legacy_regression_only=true runtime_path_evidence=false $pass_line"
  elif grep -qE "$skip_pat" "$logf"; then
    write_status "$stage" BLOCKED "$rc" "legacy_regression_only=true runtime_path_evidence=false $(grep -E "$skip_pat" "$logf" | tail -1)"
  else
    write_status "$stage" FAIL "$rc" "legacy_regression_only=true runtime_path_evidence=false see $logf"
  fi
}

stage_gate31() {
  run_legacy_gate gate31 gate31-mixed-sandbox.sh \
    'GATE31_MIXED_PASS \(' 'GATE31_MIXED_SKIP' g31
}

stage_gate35() {
  run_legacy_gate gate35 gate35-live-merge-back.sh \
    'GATE35_PASS \(' 'GATE35_SKIP' g35
}

stage_gate31_process() {
  run_legacy_gate gate31-process gate31-repository-process.sh \
    'GATE31_PROCESS_PASS' 'GATE31_PROCESS_SKIP' gp
}

abba_one() { # <label> <metrics> <root>
  local label=$1 metrics=$2 root=$3
  local base="$root/$label"
  rm -rf "$base"
  local logf="$LOGS/abba-$label.log"
  log "abba $label metrics=$metrics"
  if ! record_exec_hashes "$EVIDENCE/abba-$label-exec-hashes.txt"; then
    echo "1" > "$root/$label.rc"
    return 1
  fi
  local rc=0
  local -a dargs
  mapfile -t dargs < <(driver_args "$base" "$metrics")
  (cd "$ROOT" && python3 "$DRIVER" "${dargs[@]}") >"$logf" 2>&1 || rc=$?
  echo "$rc" > "$root/$label.rc"
  return $rc
}

stage_abba() {
  if [[ ${PHASE1_SKIP_ABBA:-0} == 1 ]]; then
    write_status abba SKIPPED 0 "PHASE1_SKIP_ABBA=1"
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
    metrics_doc = doc.get("metrics", {})
    pss = metrics_doc.get("pss")
    store_opens = metrics_doc.get("store_opens")
    if metrics_doc.get("instrumentation") is not bool(metrics):
        errors.append(f"{label}: instrumentation flag {metrics_doc.get('instrumentation')} != {bool(metrics)}")
    if metrics:
        if not pss or pss.get("sample_count", 0) <= 0:
            errors.append(f"{label}: PSS missing on instrumented run")
        if not store_opens or store_opens.get("total_store_opens", 0) <= 0:
            errors.append(f"{label}: store opens missing on instrumented run")
    else:
        if pss is not None or store_opens is not None:
            errors.append(f"{label}: instrumentation-off run emitted pss/store_opens")
    timings = doc.get("timings", {})
    ckpts = [timings.get(k, {}).get("total_us", 0) for k in ("checkpoint_a", "checkpoint_b", "checkpoint_c")]
    rb = timings.get("rollback_a", {}).get("total_us", 0)
    commits = doc.get("commits", {})
    shape_ok = bool(
        commits.get("a") and commits.get("b") and commits.get("c")
        and commits.get("a") != commits.get("b")
        and commits.get("c") not in (commits.get("a"), commits.get("b"))
    )
    if not shape_ok:
        errors.append(f"{label}: commit shape not distinct: {commits}")
    if not all(isinstance(v, (int, float)) and v > 0 for v in [timings.get("create_us", 0), timings.get("start_ready_us", 0), rb, *ckpts]):
        errors.append(f"{label}: required timings missing: create={timings.get('create_us')} start={timings.get('start_ready_us')} ckpts={ckpts} rb={rb}")
    checks = doc.get("checks", [])
    if not checks or not all(c.get("ok") is True for c in checks):
        errors.append(f"{label}: checks failed/missing")
    binary_hashes = doc.get("binary_hashes")
    if not isinstance(binary_hashes, dict) or not binary_hashes:
        errors.append(f"{label}: binary_hashes missing")
        binary_hashes = {}
    else:
        for bname, info in sorted(binary_hashes.items()):
            if not isinstance(info, dict) or not info.get("path") or not info.get("sha256"):
                errors.append(f"{label}: binary hash entry malformed: {bname}: {info}")
                continue
            bpath = pathlib.Path(info["path"]).resolve()
            if not str(bpath).startswith(str(bin_dir) + "/"):
                errors.append(f"{label}: binary {bname} not under immutable bin dir: {bpath}")
            if not bpath.is_file():
                errors.append(f"{label}: binary {bname} missing: {bpath}")
                continue
            current = sha256_file(bpath)
            if current != info["sha256"]:
                errors.append(f"{label}: binary {bname} hash mismatch: recorded={info['sha256'][:12]} current={current[:12]}")
    runs[label] = {
        "label": label,
        "metrics": "on" if metrics else "off",
        "rc": rc,
        "result": doc.get("result"),
        "checks": len(checks),
        "timings": timings,
        "checkpoint_total_median_us": int(st.median(ckpts)) if all(ckpts) else None,
        "commit_shape_ok": shape_ok,
        "commits": commits,
        "binary_hashes": binary_hashes,
        "pss_sample_count": (pss or {}).get("sample_count") if pss else None,
        "store_opens_total": (store_opens or {}).get("total_store_opens") if store_opens else None,
        "leaks": doc.get("leaks"),
        "cell": str(base),
    }
def med(values):
    values = [v for v in values if isinstance(v, (int, float))]
    return st.median(values) if values else None
off = ["A1", "A2"]
on = ["B1", "B2"]
medians = {
    "off_create_us": med([runs.get(x, {}).get("timings", {}).get("create_us") for x in off]),
    "on_create_us": med([runs.get(x, {}).get("timings", {}).get("create_us") for x in on]),
    "off_start_ready_us": med([runs.get(x, {}).get("timings", {}).get("start_ready_us") for x in off]),
    "on_start_ready_us": med([runs.get(x, {}).get("timings", {}).get("start_ready_us") for x in on]),
    "off_checkpoint_total_median_us": med([runs.get(x, {}).get("checkpoint_total_median_us") for x in off]),
    "on_checkpoint_total_median_us": med([runs.get(x, {}).get("checkpoint_total_median_us") for x in on]),
    "off_rollback_total_us": med([runs.get(x, {}).get("timings", {}).get("rollback_a", {}).get("total_us") for x in off]),
    "on_rollback_total_us": med([runs.get(x, {}).get("timings", {}).get("rollback_a", {}).get("total_us") for x in on]),
}
# exact commit hashes if deterministic across cells (recorded, not required)
commit_sets = [runs[x]["commits"] for x in ("A1", "B1", "B2", "A2") if runs.get(x)]
hashes_equal = len(commit_sets) == 4 and all(c == commit_sets[0] for c in commit_sets)
doc = {
    "schema_version": "phase1-abba-v1",
    "kind": "runtime_fs_only",
    "runtime_path_evidence": True,
    "mode": "external_instrumentation_off_on",
    "order": ["A1(metrics off)", "B1(metrics on)", "B2(metrics on)", "A2(metrics off)"],
    "note": ("Instrumentation off/on ABBA on the real Runtime fs_only driver (PSS sampler + openat tracing); "
             "measurements only, no performance improvement claim. Not an equal-scope Phase 0 comparison."),
    "no_improvement_claim": True,
    "commit_hashes_equal_across_cells": hashes_equal,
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
    write_status abba FAIL "$fail_rc" "abba_rc=$rc verify_rc=$vrc see $LOGS/abba-verify.log"
  fi
}

stage_summary() {
  local vrc=0
  B="$B" EVIDENCE="$EVIDENCE" STATUS="$STATUS" LOGS="$LOGS" ROOT="$ROOT" \
    python3 - <<'PY' || vrc=$?
import hashlib, json, os, re, time
from pathlib import Path
B = Path(os.environ["B"])
ev = Path(os.environ["EVIDENCE"])
status_dir = Path(os.environ["STATUS"])
logs = Path(os.environ["LOGS"])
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
driver = load("runtime-fs-only-driver.json")
driver_check = load("driver-check.json")
metrics = load("phase1-metrics.json")
abba = load("abba.json")
fc_evidence = load("fc-evidence-check.json")
def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()
provenance_errors = []
provenance_files = {}
immutable_bin_dir = (B / "tools" / "bin").resolve()
hash_file_names = ["binary-hashes.txt", "driver-exec-hashes.txt", "fc-exec-hashes.txt"]
hash_file_names += sorted(p.name for p in ev.glob("abba-*-exec-hashes.txt"))
for hname in hash_file_names:
    hp = ev / hname
    if not hp.is_file():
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
    if entries == 0:
        provenance_errors.append(f"{hname}: empty hash file")
    provenance_files[hname] = {"entries": entries}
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
driver_provenance_map = None
if driver:
    driver_provenance_map = check_summary_binary_hashes("driver", driver.get("binary_hashes"))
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
    if driver_provenance_map and abba_maps:
        first = next(iter(abba_maps.values()))
        if json.dumps(driver_provenance_map, sort_keys=True) != json.dumps(first, sort_keys=True):
            provenance_errors.append("driver and abba executed different binary hash sets")
legacy_entries = {}
for stage in ("gate31", "gate35", "gate31-process"):
    info = stages.get(stage)
    legacy_entries[stage] = {
        "status": info["status"] if info else "MISSING",
        "kind": "legacy_regression_only",
        "runtime_path_evidence": False,
        "note": info["note"] if info else "",
    }
# Build set of passed test names from stage logs
passed = set()
for stage in ("contract", "process", "service", "fc", "rust"):
    log = logs / f"{stage}.log"
    if log.is_file():
        for line in log.read_text(errors="replace").splitlines():
            m = re.match(r"^test (.+) \.\.\. ok$", line)
            if m:
                passed.add(m.group(1))
def test_present(name):
    return any(t == name or t.endswith("::" + name) for t in passed)
driver_checks = {}
if driver:
    for c in driver.get("checks", []):
        driver_checks[c.get("name")] = c.get("ok") is True
coverage_spec = {
    "real_runtime_fs_only_driver": {
        "stages": ["driver", "fc"],
        "tests": [
            "real::real_kvm_fs_only_lifecycle_checkpoint_rollback_stop_recover",
        ],
        "driver_checks": [
            "create_ok", "start_ok", "guest_ready_marker", "guest_ping",
            "guest_read:/guest-a.txt", "checkpoint_a_ok", "checkpoint_b_ok",
            "rollback_a_ok", "checkpoint_c_ok", "recover_ok", "restart_recover_ok",
        ],
        "evidence": ["evidence/runtime-fs-only-driver.json", "evidence/driver-check.json"],
    },
    "no_process_fd_socket_leaks": {
        "stages": ["driver", "fc", "process", "service"],
        "tests": [
            "supervisor::many_sandboxes_release_all_pidfds_and_spawn_no_threads",
            "supervisor::supervisor_drop_kills_and_reaps_leftover_children",
            "server::fixed_worker_pool_serves_other_sandboxes_and_does_not_leak_threads_or_fds",
            "real::real_kvm_fs_only_lifecycle_checkpoint_rollback_stop_recover",
        ],
        "driver_checks": [
            "stop_no_sandbox_process_leaks", "stop_sockets_and_fifo_removed",
            "stop_no_stale_server_fds", "status_burst_no_fd_growth",
            "status_burst_no_stale_fds", "shutdown_no_process_leaks", "final_no_process_leaks",
        ],
        "evidence": ["evidence/driver-check.json", "evidence/fc-evidence-check.json"],
    },
    "stale_socket": {
        "stages": ["driver", "process", "service"],
        "tests": [
            "sockets::stale_socket_probe_and_cleanup_safety",
            "server::stale_socket_is_replaced_and_live_or_non_socket_paths_are_refused",
        ],
        "driver_checks": ["stale_socket_takeover", "server_graceful_shutdown"],
        "evidence": ["evidence/driver-check.json"],
    },
    "pid_reuse": {
        "stages": ["process", "fc"],
        "tests": [
            "state::recovery_classifies_stopped_exited_zombie_alive_and_pid_reuse",
            "backend_mock::mock_orphan_cleanup_pid_reuse_writer_lock_and_recover_boundaries",
            "zombie::real_service_pid_reused_leader_with_group_descendants_not_signalled",
        ],
        "driver_checks": [],
        "evidence": ["evidence/process-tests.tsv", "evidence/fc-tests.tsv"],
    },
    "kill_9": {
        "stages": ["process", "fc"],
        "tests": [
            "lease::runtime_lease_is_released_by_kernel_after_kill9_and_restart",
            "supervisor::kill_sigkill_reaps_and_reap_is_idempotent",
            "real::real_kvm_kill_stop_truth_and_failed_recover_orphan_cleanup",
            "real::real_kvm_create_persist_failure_sigkill_restart_cleanup",
            "real::real_kvm_start_persist_failure_sigkill_restart_cleanup",
        ],
        "driver_checks": [],
        "evidence": ["evidence/process-tests.tsv", "evidence/fc-tests.tsv"],
    },
    "double_writer": {
        "stages": ["driver", "process", "service", "fc"],
        "tests": [
            "lease::runtime_lease_is_nonblocking_and_double_writer_refused",
            "restart::runtime_service_lease_refuses_a_second_live_instance",
            "real::real_kvm_fs_only_lifecycle_checkpoint_rollback_stop_recover",
        ],
        "driver_checks": [
            "runtime_lease_refuses_second_server", "double_writer_second_sandbox_refused",
            "stop_writer_lock_free",
        ],
        "evidence": ["evidence/driver-check.json"],
    },
    "restart": {
        "stages": ["driver", "process", "service", "fc"],
        "tests": [
            "state::restart_recovery_rebuilds_state_cleans_stale_socket_and_reuses_lease",
            "restart::restart_retains_replayable_receipts_and_status",
            "restart::restart_classifies_active_state_failed_and_recovers_from_cas",
            "real::real_kvm_create_persist_failure_sigkill_restart_cleanup",
            "real::real_kvm_start_persist_failure_sigkill_restart_cleanup",
        ],
        "driver_checks": [
            "restart_status_stopped", "restart_recover_ok", "restart_recover_cas_truth",
            "restart_server_graceful_shutdown",
        ],
        "evidence": ["evidence/driver-check.json"],
    },
    "fault_injection": {
        "stages": ["process", "service", "fc"],
        "tests": [
            "faults::ready_timeout_kills_and_reaps_child",
            "faults::spawn_failures_and_invalid_specs_are_structured",
            "faults::state_write_failure_is_atomic_and_leaves_no_temp_file",
            "persistence_windows::create_prepares_transition_before_backend_and_final_commit_failure_is_cleanable",
            "persistence_windows::create_state_file_persist_failure_keeps_failed_config_and_cleanup",
            "persistence_windows::start_final_commit_failure_keeps_failed_and_recover_executes",
            "persistence_windows::start_state_file_persist_failure_keeps_failed_and_recover_cleans",
            "state_bound::checkpoint_persistence_failure_rolls_back_in_memory_commit",
            "state_bound::stop_cleans_backend_when_state_write_fails",
            "state_bound::post_rename_permission_fault_removes_new_operation_record_and_blocks_replay",
            "state_bound::kill_cleans_backend_when_state_write_fails",
            "backend_mock::mock_start_and_checkpoint_http_failures",
            "backend_mock::mock_rollback_guest_drain_timeout_and_watchdog",
            "backend_mock::mock_http_status_failure_during_create_timeout_and_recover",
            "backend_mock::mock_spawn_merge_persistence_failure_cleans_spawned_process",
            "real::real_kvm_start_persist_failure_sigkill_restart_cleanup",
        ],
        "driver_checks": [],
        "evidence": ["evidence/process-tests.tsv", "evidence/service-tests.tsv", "evidence/fc-tests.tsv"],
    },
    "legacy_gate31_35_regression": {
        "stages": ["gate31", "gate35", "gate31-process"],
        "tests": [],
        "driver_checks": [],
        "evidence": ["evidence/gate31-summary.txt", "evidence/gate35-summary.txt", "evidence/gate31-process-summary.txt"],
        "legacy_only": True,
    },
}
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
    if spec.get("legacy_only"):
        for stage in spec["stages"]:
            info = legacy_entries.get(stage, {})
            if info.get("runtime_path_evidence") is not False:
                missing.append(f"{stage} not marked legacy_regression_only")
    coverage[req] = {
        "ok": not missing,
        "missing": missing,
        "stages": spec["stages"],
        "tests": spec["tests"],
        "driver_checks": spec["driver_checks"],
        "evidence": spec["evidence"],
        "runtime_path_evidence": not spec.get("legacy_only", False),
    }
metrics_ok = bool(metrics and metrics.get("runtime_path_evidence") is True
                  and metrics.get("timings", {}).get("start_ready_us", 0) > 0
                  and metrics.get("pss", {}).get("sample_count", 0) > 0
                  and metrics.get("store_opens", {}).get("total_store_opens", 0) > 0)
abba_ok = bool(abba and abba.get("ok") is True
               and abba.get("no_improvement_claim") is True
               and abba.get("runtime_path_evidence") is True)
blockers = []
if pre.get("kvm_ok") == "0":
    blockers.append("KVM missing/not rw")
for stage, info in stages.items():
    if stage == "summary":
        continue
    if info["status"] in ("FAIL", "PARTIAL", "BLOCKED"):
        blockers.append(f"stage {stage} {info['status']}: {info['note']}")
for req, info in coverage.items():
    if not info["ok"]:
        blockers.append(f"coverage {req} missing: {info['missing']}")
if not metrics_ok:
    blockers.append("metrics collection incomplete/missing (start/ready/PSS/store-open)")
if not abba_ok:
    blockers.append("ABBA verification incomplete/failed")
if driver and driver.get("result") != "pass":
    blockers.append(f"driver failed: {driver.get('error')}")
for err in provenance_errors:
    blockers.append(f"binary provenance: {err}")
summary = {
    "schema_version": "phase1-acceptance-summary-v1",
    "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    "evidence_root": str(B),
    "runner": "scripts/gate50-sandbox-runtime-phase1.sh",
    "preflight": pre,
    "stages": stages,
    "test_summaries": {
        k: (ev / f"{k}-summary.txt").read_text().strip()
        for k in ("contract", "process", "service", "fc", "rust", "clippy")
        if (ev / f"{k}-summary.txt").is_file()
    },
    "driver": {
        "result": driver.get("result") if driver else None,
        "checks": len(driver.get("checks", [])) if driver else 0,
        "summary": "evidence/runtime-fs-only-driver.json",
        "metrics": "evidence/phase1-metrics.json",
        "check": driver_check,
    },
    "metrics_ok": metrics_ok,
    "metrics": metrics,
    "abba": abba,
    "abba_ok": abba_ok,
    "fc_evidence": fc_evidence,
    "legacy_gates": legacy_entries,
    "legacy_gates_note": "legacy gates are legacy_regression_only and are not Runtime-path evidence",
    "provenance": {
        "ok": not provenance_errors,
        "errors": provenance_errors,
        "files": provenance_files,
        "immutable_bin_dir": str(immutable_bin_dir),
    },
    "coverage": coverage,
    "blockers": blockers,
    "runtime_path_evidence_claimed": bool(driver and driver.get("result") == "pass"
                                          and stages.get("driver", {}).get("status") == "PASS"),
    "phase2_claimed": False,
    "notes": [
        "Runtime-path evidence: real Runtime fs_only driver (driver stage) and real FC Rust tests (fc stage).",
        "Legacy gate31/gate35/gate31-process are regression-only, never Runtime-path evidence.",
        "start/ready/prepare, PSS by role and store-open counts are recorded; ABBA toggles external instrumentation only.",
        "No performance improvement is claimed; Phase 2 is not claimed.",
    ],
    "unmet_items": sorted({b for b in blockers}),
}
(ev / "phase1-acceptance-summary.json").write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n")
lines = ["# Phase 1 acceptance summary", "",
         f"Evidence root: `{B}`", f"Source base: `{pre.get('source_base', 'unknown')}` branch `{pre.get('branch', 'unknown')}`", "",
         "| stage | status | rc | note |", "|---|---|---|---|"]
for name, info in stages.items():
    note = info["note"].replace("|", "\\|")
    lines.append(f"| {name} | {info['status']} | {info['rc']} | {note} |")
if driver:
    tm = driver.get("timings", {})
    lines += ["", "## Real Runtime fs_only driver",
              f"- result={driver.get('result')} checks={len(driver.get('checks', []))} evidence=`evidence/runtime-fs-only-driver.json`",
              f"- start_ready_us={tm.get('start_ready_us')} create_us={tm.get('create_us')} recover_us={tm.get('recover_us')}"]
    for ckpt in ("checkpoint_a", "checkpoint_b", "checkpoint_c", "rollback_a"):
        t = tm.get(ckpt, {})
        lines.append(f"- {ckpt}: total_us={t.get('total_us')} prepare_fs_us={t.get('prepare_fs_us', '-')} pause_us={t.get('pause_us', '-')} drain_us={t.get('drain_us', '-')} resume_us={t.get('resume_us')}")
    pss = (driver.get("metrics") or {}).get("pss") or {}
    if pss:
        roles = pss.get("role_stats", {})
        lines.append("- PSS peak by role: " + ", ".join(
            f"{role}={roles.get(role, {}).get('pss_peak_bytes')}" for role in ("runtime", "nydusd", "firecracker")))
        lines.append(f"- PSS sample_count={pss.get('sample_count')} total_peak_bytes={pss.get('total_peak_bytes')}")
    so = (driver.get("metrics") or {}).get("store_opens") or {}
    if so:
        lines.append(f"- store_opens={so.get('total_store_opens')} by_role={json.dumps(so.get('by_role'))} by_path={json.dumps(so.get('by_path'))}")
if abba:
    lines += ["", "## Instrumentation off/on ABBA (no performance claim)",
              f"- ok={abba.get('ok')} no_improvement_claim={abba.get('no_improvement_claim')} medians={json.dumps(abba.get('medians'))}"]
lines += ["", "## Legacy gates (legacy_regression_only, NOT Runtime-path evidence)"]
for stage, info in legacy_entries.items():
    lines.append(f"- {stage}: {info['status']} (runtime_path_evidence=false)")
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
lines += ["", "Phase 2 is not claimed."]
(ev / "phase1-acceptance-summary.md").write_text("\n".join(lines) + "\n")
print("\n".join(lines))
if provenance_errors:
    print(json.dumps({"provenance_ok": False, "errors": provenance_errors}, indent=2))
    raise SystemExit(1)
PY
  if [[ $vrc -eq 0 ]]; then
    write_status summary PASS 0 "see $EVIDENCE/phase1-acceptance-summary.json / .md"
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
  # 1) invalid stage returns 2 while summary still runs
  d="$root/invalid"
  mkdir -p "$d"
  rc=0
  (PHASE1_BASE="$d" bash "$script" summary __review_invalid_stage__) >"$root/invalid.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 2 ]] || ok=0
  grep -q 'unknown stage: __review_invalid_stage__' "$root/invalid.log" || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  [[ -f $d/evidence/phase1-acceptance-summary.md ]] || ok=0
  printf 'invalid_stage\t2\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 2) FAIL stage propagates rc and continues to summary
  d="$root/contract-fail"
  mkdir -p "$d/bin"
  printf '#!/bin/sh\necho selftest-cargo-fail >&2\nexit 7\n' > "$d/bin/cargo"
  chmod +x "$d/bin/cargo"
  rc=0
  (PHASE1_BASE="$d" PATH="$d/bin:$PATH" bash "$script" contract summary) >"$root/contract-fail.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 7 ]] || ok=0
  [[ $(cut -f1 "$d/status/contract.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/contract.status" 2>/dev/null) == 7 ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  grep -q 'continuing requested stages' "$root/contract-fail.log" || ok=0
  python3 - "$d/evidence/phase1-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["contract"]["status"] == "FAIL", doc["stages"]["contract"]
assert any(b.startswith("stage contract FAIL:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'contract_fail\t7\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 3) missing P0 prerequisite is BLOCKED (not PASS) and exits 0
  d="$root/preflight-blocked"
  mkdir -p "$d"
  rc=0
  (PHASE1_BASE="$d" PHASE1_P0="$d/no-p0" bash "$script" preflight summary) >"$root/preflight-blocked.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 0 ]] || ok=0
  [[ $(cut -f1 "$d/status/preflight.status" 2>/dev/null) == BLOCKED ]] || ok=0
  grep -q 'missing prerequisite\|missing:' "$d/status/preflight.status" 2>/dev/null || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  python3 - "$d/evidence/phase1-acceptance-summary.json" <<'PY' || ok=0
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
  (PHASE1_BASE="$d" PHASE1_P0="$d/no-p0" bash "$script" driver summary) >"$root/driver-blocked.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 0 ]] || ok=0
  [[ $(cut -f1 "$d/status/driver.status" 2>/dev/null) == BLOCKED ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  python3 - "$d/evidence/phase1-acceptance-summary.json" <<'PY' || ok=0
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
  for t in cas-digest nydus-image upstream-nydusd; do
    [[ -x $TOOLS/$t ]] && ln -sf "$TOOLS/$t" "$d/tools/$t"
  done
  for b in agentvfs-sandbox nydusd agentvfs-repo store_dump; do
    printf '#!/bin/sh\nexit 0\n' > "$d/fake-target/debug/$b"
    chmod +x "$d/fake-target/debug/$b"
  done
  printf '#!/bin/sh\nexit 0\n' > "$d/fake-fc"
  chmod +x "$d/fake-fc"
  cat > "$d/bin/python3" <<'PYSH'
#!/bin/bash
if [[ $# -gt 0 && $1 == *runtime_fs_only_driver.py ]]; then
  base=""; sandbox=""; nydusd=""; fc=""; sdup=""
  shift
  while (($#)); do
    case "$1" in
      --base) base=$2; shift 2;;
      --sandbox) sandbox=$2; shift 2;;
      --nydusd) nydusd=$2; shift 2;;
      --firecracker) fc=$2; shift 2;;
      --store-dump) sdup=$2; shift 2;;
      --p0|--metrics) shift 2;;
      *) shift;;
    esac
  done
  mkdir -p "$base"
  h_sandbox=$(sha256sum "$sandbox" | awk '{print $1}')
  h_nydusd=$(sha256sum "$nydusd" | awk '{print $1}')
  h_fc=$(sha256sum "$fc" | awk '{print $1}')
  h_sdup=$(sha256sum "$sdup" | awk '{print $1}')
  cat > "$base/summary.json" <<JSON
{
  "schema_version": "phase1-runtime-fs-only-driver-v1",
  "result": "pass",
  "base": "$base",
  "binary_hashes": {
    "agentvfs-sandbox": {"path": "$sandbox", "sha256": "$h_sandbox"},
    "nydusd": {"path": "$nydusd", "sha256": "$h_nydusd"},
    "firecracker": {"path": "$fc", "sha256": "$h_fc"},
    "store_dump": {"path": "$sdup", "sha256": "$h_sdup"}
  },
  "checks": [{"name": "create_ok", "ok": true}],
  "timings": {},
  "metrics": {"instrumentation": true, "pss": null, "store_opens": null},
  "leaks": {},
  "double_writer": {},
  "boundaries": {}
}
JSON
  exit 0
fi
exec /usr/bin/python3 "$@"
PYSH
  chmod +x "$d/bin/python3"
  rc=0
  (PHASE1_BASE="$d" CARGO_TARGET_DIR="$d/fake-target" FC_BIN="$d/fake-fc" \
    PATH="$d/bin:$PATH" bash "$script" driver summary) >"$root/driver-verify-fail.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/driver.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/driver.status" 2>/dev/null) == 1 ]] || ok=0
  grep -q 'verify_rc=1' "$d/status/driver.status" 2>/dev/null || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  python3 - "$d/evidence/phase1-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["driver"]["status"] == "FAIL", doc["stages"]["driver"]
assert doc["stages"]["driver"]["rc"] == 1, doc["stages"]["driver"]
assert any(b.startswith("stage driver FAIL:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'driver_verify_fail\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 6) FC execution success + verification failure records check_rc=1, not 0
  d="$root/fc-verify-fail"
  mkdir -p "$d/bin" "$d/fake-target/debug" "$d/tools"
  for t in cas-digest nydus-image upstream-nydusd; do
    [[ -x $TOOLS/$t ]] && ln -sf "$TOOLS/$t" "$d/tools/$t"
  done
  for b in agentvfs-sandbox nydusd agentvfs-repo store_dump; do
    printf '#!/bin/sh\nexit 0\n' > "$d/fake-target/debug/$b"
    chmod +x "$d/fake-target/debug/$b"
  done
  printf '#!/bin/sh\nexit 0\n' > "$d/fake-fc"
  chmod +x "$d/fake-fc"
  cat > "$d/bin/cargo" <<'SH'
#!/bin/bash
case "$*" in
  *sandbox_runtime_fc*)
    cat <<'OUT'
test real::real_kvm_fs_only_lifecycle_checkpoint_rollback_stop_recover ... ok
test real::real_kvm_kill_stop_truth_and_failed_recover_orphan_cleanup ... ok
test real::real_kvm_create_persist_failure_sigkill_restart_cleanup ... ok
test real::real_kvm_start_persist_failure_sigkill_restart_cleanup ... ok
test result: ok. 30 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
OUT
    exit 0;;
esac
exit 0
SH
  chmod +x "$d/bin/cargo"
  rc=0
  (PHASE1_BASE="$d" CARGO_TARGET_DIR="$d/fake-target" FC_BIN="$d/fake-fc" \
    PATH="$d/bin:$PATH" bash "$script" fc summary) >"$root/fc-verify-fail.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/fc.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/fc.status" 2>/dev/null) == 1 ]] || ok=0
  grep -q 'check_rc=1' "$d/status/fc.status" 2>/dev/null || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  python3 - "$d/evidence/phase1-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["fc"]["status"] == "FAIL", doc["stages"]["fc"]
assert doc["stages"]["fc"]["rc"] == 1, doc["stages"]["fc"]
assert any(b.startswith("stage fc FAIL:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'fc_verify_fail\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 7) summary rejects a current execution-file hash mismatch (must FAIL)
  d="$root/provenance-mismatch"
  mkdir -p "$d/tools" "$d/evidence"
  for t in cas-digest nydus-image upstream-nydusd; do
    [[ -x $TOOLS/$t ]] && ln -sf "$TOOLS/$t" "$d/tools/$t"
  done
  printf 'payload\n' > "$d/payload.bin"
  bad=$(printf '%064d' 0)
  printf '%s  %s\n' "$bad" "$d/payload.bin" > "$d/evidence/driver-exec-hashes.txt"
  rc=0
  (PHASE1_BASE="$d" bash "$script" summary) >"$root/provenance-mismatch.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/summary.status" 2>/dev/null) == 1 ]] || ok=0
  python3 - "$d/evidence/phase1-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["provenance"]["ok"] is False, doc["provenance"]
assert any("sha256 mismatch" in e for e in doc["provenance"]["errors"]), doc["provenance"]
assert any(b.startswith("binary provenance:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'provenance_mismatch\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  # 8) Cargo execution rc=0 but insufficient passed count persists FAIL rc=1 in
  #    stage status and summary, with a nonzero aggregate invocation rc
  d="$root/count-insufficient"
  mkdir -p "$d/bin" "$d/tools"
  for t in cas-digest nydus-image upstream-nydusd; do
    [[ -x $TOOLS/$t ]] && ln -sf "$TOOLS/$t" "$d/tools/$t"
  done
  cat > "$d/bin/cargo" <<'SH'
#!/bin/sh
cat <<'OUT'
test result: ok. 39 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
OUT
exit 0
SH
  chmod +x "$d/bin/cargo"
  rc=0
  (PHASE1_BASE="$d" PATH="$d/bin:$PATH" bash "$script" contract summary) >"$root/count-insufficient.log" 2>&1 || rc=$?
  ok=1
  [[ $rc -eq 1 ]] || ok=0
  [[ $(cut -f1 "$d/status/contract.status" 2>/dev/null) == FAIL ]] || ok=0
  [[ $(cut -f2 "$d/status/contract.status" 2>/dev/null) == 1 ]] || ok=0
  grep -q 'STAGE contract: FAIL (rc=1)' "$root/count-insufficient.log" || ok=0
  [[ $(cut -f1 "$d/status/summary.status" 2>/dev/null) == PASS ]] || ok=0
  python3 - "$d/evidence/phase1-acceptance-summary.json" <<'PY' || ok=0
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["stages"]["contract"]["status"] == "FAIL", doc["stages"]["contract"]
assert doc["stages"]["contract"]["rc"] == 1, doc["stages"]["contract"]
assert any(b.startswith("stage contract FAIL:") for b in doc["blockers"]), doc["blockers"]
PY
  printf 'count_insufficient\t1\t%s\t%s\n' "$rc" "$ok" >> "$tsv"
  [[ $ok == 1 ]] || failures=$((failures+1))
  if [[ $failures -eq 0 ]]; then
    write_status selftest PASS 0 "cases=8 failures=0 evidence=$tsv"
  else
    write_status selftest FAIL 1 "cases=8 failures=$failures evidence=$tsv"
  fi
}

sweep_runner_processes() {
  local proc pid comm cmd
  for proc in /proc/[0-9]*; do
    pid=${proc#/proc/}
    [[ $pid == "$$" ]] && continue
    comm=$(cat "$proc/comm" 2>/dev/null || true)
    case "$comm" in
      nydusd|firecracker|agentvfs-sandbo|agentvfs-sandbox|agentvfs-repo) ;;
      *) continue ;;
    esac
    cmd=$(tr '\0' ' ' <"$proc/cmdline" 2>/dev/null || true)
    case "$cmd" in
      *"$B"*) kill -9 "$pid" 2>/dev/null || true ;;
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
    preflight) resolve_p0 || true; resolve_fc || true; export_common_env; stage_preflight ;;
    build) export_common_env; stage_build ;;
    contract) export_common_env; stage_contract ;;
    process) export_common_env; stage_process ;;
    service) export_common_env; stage_service ;;
    fc) resolve_p0 || true; resolve_fc || true; export_common_env; stage_fc ;;
    rust) export_common_env; stage_rust ;;
    clippy) export_common_env; stage_clippy ;;
    driver) resolve_p0 || true; resolve_fc || true; export_common_env; stage_driver ;;
    gate31) resolve_p0 || true; resolve_fc || true; export_common_env; stage_gate31 ;;
    gate35) resolve_p0 || true; resolve_fc || true; export_common_env; stage_gate35 ;;
    gate31-process) resolve_p0 || true; resolve_fc || true; export_common_env; stage_gate31_process ;;
    abba) resolve_p0 || true; resolve_fc || true; export_common_env; stage_abba ;;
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
    stages=(preflight build contract process service fc rust clippy driver gate31 gate35 gate31-process abba selftest summary)
    rm -rf "$STATUS" "$OUT" "$EVIDENCE" "$LOGS"
    mkdir -p "$STATUS" "$OUT" "$EVIDENCE" "$LOGS" "$TARGET" "$TMP" "$SOCKETS" "$TOOLS" "$FIXTURE" "$FC_TEST_ROOT"
  fi
  write_driver_script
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
