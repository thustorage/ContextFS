#!/usr/bin/env bash
# build-rootfs.sh — Phase 10 guest rootfs variant for speculative-chess on
# Firecracker microVM fork (spec: docs/superpowers/specs/
# 2026-08-02-agentvfs-phase10-speculative-fork-design.md, design item 2).
#
# Builds a NEW, self-contained guest image under $P10 (default /tmp/p10):
#
#   $P10/vmlinuz                        kernel, COPIED from $P0/vmlinuz
#   $P10/initramfs-specchess.cpio.gz    initramfs with python3 + the agent
#   $P10/boot-source.json               FC PUT /boot-source body for the
#                                       composition layer (step 3)
#
# Approach — initramfs variant, NOT a rebuilt rootfs.ext4: the Firecracker
# gates boot "vmlinuz + initrd" with no block device (scripts/
# gate9c-firecracker.sh fc_config_and_start), and /tmp/p0/irfs2 is the
# busybox base tree those gates copy per initramfs. We follow the same
# pattern: base = $P0/irfs2, extended with python3, the virtio-vsock
# modules, and the benchmark bundle. This is unprivileged (no loop mounts,
# no mkfs) and matches the boot flow the phase-10 composition layer reuses.
# /tmp/p0 and the Gate 3/6 fixtures are treated READ-ONLY (sources are
# cp'ed, never written); a sanity check refuses P10 == P0.
#
# python3 provenance — copied from the HOST distro (/usr/bin/python3.12 +
# /usr/lib/python3.12 stdlib + ldd-resolved shared libraries), not apt
# download: zero network dependency, byte-known provenance, and the exact
# interpreter the host-side tests exercise. Consequence: the image tracks
# the host distro (Ubuntu 24.04 / glibc); rebuild after a distro upgrade.
# The stdlib is slimmed (no test/idlelib/tkinter/ensurepip/__pycache__).
#
# virtio-vsock: the guest kernel (stock Ubuntu 6.17, same as host) has
# CONFIG_VIRTIO_VSOCKETS=m, so the initramfs carries vsock.ko +
# vmw_vsock_virtio_transport_common.ko + vmw_vsock_virtio_transport.ko
# (zstd-decompressed from /lib/modules/$KVER; busybox insmod cannot read
# .ko.zst) and insmods them in dependency order. KVER must match
# $P0/vmlinuz.
#
# Bundle: the benchmark's src/ tree and guest/agent.py land in
# /opt/specchess/ (same relative layout as the repo, so agent.py's
# bundle-root sys.path logic finds src.game); python-chess is vendored from
# the benchmark's .venv when present — without it the agent logs a warning
# and runs its clearly-marked deterministic STUB engine. init writes
# /opt/specchess/agent.env (SPECCHESS_* from this script's environment at
# build time), loads the modules, mounts the virtio-fs layer at /mnt/vfs
# (the agent's SPECCHESS_WORK_DIR lives there — it is exported ONLY when
# the mount succeeds, so the agent never persists into an initramfs
# lookalike dir; on mount failure init reboots like the FC gates' failure
# arms), autostarts the agent, and `reboot -f`s when the agent exits (the
# FC gates' exit path: panic=1 reboot=k).
#
# Idempotent: $P10/irfs is rebuilt from scratch on every run; re-running
# produces the same artifacts from the same inputs.
#
# No-boot smoke (SMOKE=1, default): runs the BUNDLED python via the BUNDLED
# dynamic loader on the host (the gate2 "loader exec test" pattern) and
# import-checks the agent's dependencies. This does not boot Firecracker —
# the composition layer is a later step.
set -euo pipefail

P0=${P0:-/tmp/p0}
P10=${P10:-/tmp/p10}
KVER=${KVER:-6.17.0-35-generic}
BENCH=${BENCH:-$(cd "$(dirname "$0")/.." && pwd)}
PYTHON_BIN=${PYTHON_BIN:-$(command -v python3)}
SPECCHESS_PORT=${SPECCHESS_PORT:-5000}
SPECCHESS_CACHE_COST=${SPECCHESS_CACHE_COST:-0}
SPECCHESS_ENGINE=${SPECCHESS_ENGINE:-auto}
SPECCHESS_WORK_DIR=${SPECCHESS_WORK_DIR:-/mnt/vfs/work}
SMOKE=${SMOKE:-1}

IRFS=$P10/irfs
MODDIR=/lib/modules/$KVER/kernel
PYVER=$("$PYTHON_BIN" -c 'import sys; print(f"{sys.version_info.major}.{sys.version_info.minor}")')
PYLIB=$("$PYTHON_BIN" -c 'import sysconfig; print(sysconfig.get_path("stdlib"))')
# ^ e.g. /usr/lib/python3.12 — resolved via sysconfig, not guessed.

log() { echo "build-rootfs: $*"; }
die() { echo "build-rootfs: ERROR: $*" >&2; exit 1; }

# --- sanity: never touch the p0 fixtures --------------------------------------
[[ $P10 != "$P0" ]] || die "P10 must differ from P0"
case $(readlink -m "$P10") in
  "$(readlink -m "$P0")"/*) die "P10 must not live under P0" ;;
esac
[[ -f $P0/vmlinuz ]] || die "missing $P0/vmlinuz"
[[ -d $P0/irfs2 ]] || die "missing $P0/irfs2 (busybox initramfs base)"
[[ -f $MODDIR/net/vmw_vsock/vsock.ko.zst || -f $MODDIR/net/vmw_vsock/vsock.ko ]] \
  || die "no vsock modules under /lib/modules/$KVER (KVER must match \$P0/vmlinuz)"
for tool in cpio gzip zstd; do command -v "$tool" >/dev/null || die "missing $tool"; done
[[ -f $BENCH/guest/agent.py ]] || die "missing $BENCH/guest/agent.py"
[[ -d $BENCH/src ]] || die "missing $BENCH/src"

# --- 1. fresh base tree ---------------------------------------------------------
log "base: $P0/irfs2 -> $IRFS (fresh copy)"
rm -rf "$IRFS"
mkdir -p "$P10"
cp -a "$P0/irfs2" "$IRFS"
mkdir -p "$IRFS/tmp"

# --- 2. virtio-vsock modules (dependency order recorded in init below) ---------
log "vsock modules from /lib/modules/$KVER"
VSOCK_MODS=(
  net/vmw_vsock/vsock.ko
  net/vmw_vsock/vmw_vsock_virtio_transport_common.ko
  net/vmw_vsock/vmw_vsock_virtio_transport.ko
)
for mod in "${VSOCK_MODS[@]}"; do
  name=$(basename "$mod")
  if [[ -f $MODDIR/$mod.zst ]]; then
    zstd -dcq "$MODDIR/$mod.zst" > "$IRFS/lib/modules/$name"
  elif [[ -f $MODDIR/$mod ]]; then
    cp "$MODDIR/$mod" "$IRFS/lib/modules/$name"
  else
    die "missing module $MODDIR/$mod[.zst]"
  fi
done

# --- 3. python3 from the host distro ---------------------------------------------
log "python $PYVER from host distro ($PYTHON_BIN, stdlib $PYLIB)"
PYREAL=$(readlink -f "$PYTHON_BIN")
mkdir -p "$IRFS/usr/bin" "$IRFS/usr/lib"
cp "$PYREAL" "$IRFS/usr/bin/$(basename "$PYREAL")"
ln -sf "$(basename "$PYREAL")" "$IRFS/usr/bin/python3"
cp -a "$PYLIB" "$IRFS$PYLIB"
# Slim the stdlib: drop test suites, IDLE, tk, ensurepip, and bytecode caches.
rm -rf "$IRFS$PYLIB"/{test,idlelib,tkinter,ensurepip,distutils}
find "$IRFS$PYLIB" -name __pycache__ -type d -prune -exec rm -rf {} +

# Shared libraries for the interpreter and every stdlib extension module,
# resolved with ldd and copied with their absolute paths preserved.
mapfile -t LIBS < <(
  { ldd "$PYREAL"; ldd "$IRFS$PYLIB"/lib-dynload/*.so; } 2>/dev/null \
    | awk '{ for (i = 1; i <= NF; i++) if ($i ~ /^\// && $i !~ /:$/) print $i }' \
    | sort -u)
[[ ${#LIBS[@]} -gt 0 ]] || die "ldd resolved no libraries for python"
for lib in "${LIBS[@]}"; do
  [[ -e $IRFS$lib ]] || cp --parents -L "$lib" "$IRFS"
done
log "bundled ${#LIBS[@]} shared libraries"

# --- 4. the benchmark bundle -------------------------------------------------------
log "bundle: src/ + guest/agent.py -> /opt/specchess"
mkdir -p "$IRFS/opt/specchess"
cp -a "$BENCH/src" "$IRFS/opt/specchess/src"
find "$IRFS/opt/specchess/src" -name __pycache__ -type d -prune -exec rm -rf {} +
mkdir -p "$IRFS/opt/specchess/guest"
cp "$BENCH/guest/agent.py" "$IRFS/opt/specchess/guest/agent.py"

CHESS_PKG_DIR=${CHESS_PKG_DIR:-}
if [[ -z $CHESS_PKG_DIR ]]; then
  for cand in "$BENCH"/.venv/lib/python*/site-packages/chess; do
    [[ -d $cand ]] && CHESS_PKG_DIR=$cand && break
  done
fi
if [[ -n $CHESS_PKG_DIR && -d $CHESS_PKG_DIR ]]; then
  log "vendoring python-chess from $CHESS_PKG_DIR"
  cp -a "$CHESS_PKG_DIR" "$IRFS/opt/specchess/chess"
  find "$IRFS/opt/specchess/chess" -name __pycache__ -type d -prune -exec rm -rf {} +
else
  log "WARNING: python-chess not found; the agent will run its STUB engine"
fi

cat > "$IRFS/opt/specchess/agent.env" <<EOF
# Baked at image build time by build-rootfs.sh; rebuild to change.
SPECCHESS_TRANSPORT=vsock
SPECCHESS_PORT=$SPECCHESS_PORT
SPECCHESS_CACHE_COST=$SPECCHESS_CACHE_COST
SPECCHESS_ENGINE=$SPECCHESS_ENGINE
SPECCHESS_WORK_DIR=$SPECCHESS_WORK_DIR
EOF

# --- 5. init ----------------------------------------------------------------------
cat > "$IRFS/init" <<'INIT'
#!/bin/sh
# Phase 10 speculative-chess guest init: modules, the virtio-fs layer, then
# the vsock agent.
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko 2>/dev/null
# virtio-vsock, in dependency order (busybox insmod resolves nothing itself).
insmod /lib/modules/vsock.ko
insmod /lib/modules/vmw_vsock_virtio_transport_common.ko
insmod /lib/modules/vmw_vsock_virtio_transport.ko
echo "P10_VSOCK_MODULES_LOADED"
ls /dev/vsock > /dev/null 2>&1 && echo "P10_DEV_VSOCK_OK" || echo "P10_DEV_VSOCK_MISSING"
. /opt/specchess/agent.env
export SPECCHESS_TRANSPORT SPECCHESS_PORT SPECCHESS_CACHE_COST SPECCHESS_ENGINE
# The agent's work dir lives on the AgentVFS virtio-fs layer (its store is
# the M3 merge target). Export SPECCHESS_WORK_DIR only when the mount
# succeeded: never let the agent persist into an initramfs lookalike.
mkdir -p /mnt/vfs
if mount -t virtiofs agentvfs /mnt/vfs; then
  echo "P10_VFS_MOUNT_OK"
  export SPECCHESS_WORK_DIR
else
  echo "P10_VFS_MOUNT_FAILED"
  reboot -f
  exec /bin/sh
fi
echo "P10_AGENT_START port=$SPECCHESS_PORT cache_cost=$SPECCHESS_CACHE_COST engine=$SPECCHESS_ENGINE work_dir=$SPECCHESS_WORK_DIR"
/usr/bin/python3 /opt/specchess/guest/agent.py
rc=$?
echo "P10_AGENT_EXITED rc=$rc"
sync
reboot -f
INIT
chmod +x "$IRFS/init"

# --- 6. pack + boot artifacts -------------------------------------------------------
log "packing initramfs"
cp "$P0/vmlinuz" "$P10/vmlinuz"
chmod 644 "$P10/vmlinuz"
( cd "$IRFS" && find . -print | cpio -o -H newc --quiet | gzip > "$P10/initramfs-specchess.cpio.gz" )
cat > "$P10/boot-source.json" <<EOF
{
  "kernel_image_path": "$P10/vmlinuz",
  "initrd_path": "$P10/initramfs-specchess.cpio.gz",
  "boot_args": "console=ttyS0 reboot=k panic=1 pci=off"
}
EOF

# --- 7. no-boot smoke: bundled loader + bundled python ------------------------------
if [[ $SMOKE == 1 ]]; then
  LOADER=$IRFS/lib64/ld-linux-x86-64.so.2
  [[ -x $LOADER ]] || die "smoke: bundled loader missing at $LOADER"
  LIBPATH=$IRFS/lib/x86_64-linux-gnu:$IRFS/usr/lib/x86_64-linux-gnu
  log "smoke: bundled python via bundled loader"
  if [[ -d $IRFS/opt/specchess/chess ]]; then
    GAME_CHECK='
from src.game import GameState
state = GameState.initial().apply("e2e4")
import chess
assert chess.Board(state.fen).fullmove_number == 1'
  else
    # Without vendored python-chess the agent runs its stub engine; src.game
    # is not importable, so the smoke reduces to stdlib + syntax checks.
    GAME_CHECK=''
  fi
  "$LOADER" --library-path "$LIBPATH" "$IRFS/usr/bin/$(basename "$PYREAL")" -I -c "
import sys
sys.path.insert(0, '$IRFS/opt/specchess')
import socket, json, struct, hashlib, logging, time
assert hasattr(socket, 'AF_VSOCK'), 'bundled python lacks AF_VSOCK'
$GAME_CHECK
compile(open('$IRFS/opt/specchess/guest/agent.py').read(), 'agent.py', 'exec')
print('SMOKE_OK python=' + sys.version.split()[0])
" || die "smoke check failed"
fi

log "done:"
ls -la "$P10/vmlinuz" "$P10/initramfs-specchess.cpio.gz" "$P10/boot-source.json"
du -sh "$IRFS"
echo "build-rootfs: boot with FC PUT /boot-source = $P10/boot-source.json"
