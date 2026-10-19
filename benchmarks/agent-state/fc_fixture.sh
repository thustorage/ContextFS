#!/usr/bin/env bash
# fc-fixture builder: per frozen instance, the injected rootfs -> RAFS pack,
# plus the shared initramfs (busybox + virtiofs.ko + /init).
#
# Usage: fc_fixture.sh <instance_id>
#
# Outputs (under /mnt/disk/agentstate/fc-fixture/):
#   vmlinuz                      guest kernel (host deb, downloaded once)
#   irfs.cpio.gz                 shared initramfs
#   <iid>/boot.rafs + blobs/     RAFS pack of the injected rootfs
set -euo pipefail

IID="$1"
REPO=/home/zzh/agentvfs-public
FIX=/mnt/disk/agentstate/fc-fixture
SRC=/mnt/disk/agentstate/rootfs/$IID
OUT=$FIX/$IID
NYDUS_IMAGE=$REPO/thirdparty/nydus/target/debug/nydus-image
# Phase 13: --dax (or AGENTVFS_FC_DAX=1) additionally builds the DAX variant:
# an uncompressed pack (DAX maps raw bytes) plus a dax=inode initramfs.
DAX=0
[ "${2:-}" = "--dax" ] && DAX=1
[ "${AGENTVFS_FC_DAX:-}" = "1" ] && DAX=1

# The canonical tree is required only when (re)injecting — the injected
# tree persists at $OUT/rootfs and survives the canonical tree being
# disk-cleaned (the 2026-10 era), so a driver/init refresh + repack works
# from the injected tree alone.
if [ ! -f "$OUT/rootfs/opt/agentstate/.injected" ]; then
  [ -d "$SRC" ] || { echo "canonical rootfs missing: $SRC (and no injected tree at $OUT/rootfs)" >&2; exit 1; }
fi

# --- 1. injected rootfs (never mutate the canonical copy) -------------------
if [ ! -f "$OUT/rootfs/opt/agentstate/.injected" ]; then
  echo "[fc-fixture] injecting $IID"
  rm -rf "$OUT/rootfs"
  mkdir -p "$OUT"
  cp -a "$SRC" "$OUT/rootfs"
  mkdir -p "$OUT/rootfs/opt/agentstate" "$OUT/rootfs/mirror"
  cp "$REPO/benchmarks/agent-state/replay_driver.py" "$OUT/rootfs/opt/agentstate/"
  cp "$REPO/benchmarks/agent-state/guest-init.sh" "$OUT/rootfs/opt/agentstate/"
  chmod +x "$OUT/rootfs/opt/agentstate/guest-init.sh"
  for shape in linear fanout reset; do
    ann=$(mktemp -d)
    python3 "$REPO/benchmarks/agent-state/annotate.py" \
      "$REPO/benchmarks/trajectory-gen/frozen/$IID.steps.jsonl" \
      --shape "$shape" --out-dir "$ann" >/dev/null
    cp "$ann/annotated.jsonl" "$OUT/rootfs/opt/agentstate/steps-$shape.jsonl"
    rm -rf "$ann"
  done
  envname=$(ls "$OUT/rootfs/opt/miniconda3/envs" 2>/dev/null | head -1 || true)
  echo "${envname:-testbed}" > "$OUT/rootfs/opt/agentstate/conda-env-name"
  cp -r "$REPO/benchmarks/agent-state/mirror/wheels" "$OUT/rootfs/mirror/"
  touch "$OUT/rootfs/opt/agentstate/.injected"
fi
# driver/init evolve between fixture builds — refresh the injected copies so
# the pack freshness check below picks up edits (v5 fix-package lesson:
# editing guest-init.sh alone never triggered a re-pack)
cp "$REPO/benchmarks/agent-state/replay_driver.py" "$OUT/rootfs/opt/agentstate/"
cp "$REPO/benchmarks/agent-state/guest-init.sh" "$OUT/rootfs/opt/agentstate/"
# same lesson for the ANNOTATED steps: they were baked only at inject time,
# so an annotate.py (or frozen-trajectory) edit silently rode the old steps
# (20-F3's stale-trajectory cell failure). Re-annotate when either source is
# newer than the baked copy; the rbapply rebuild below forces the re-pack.
for shape in linear fanout reset; do
  src="$REPO/benchmarks/trajectory-gen/frozen/$IID.steps.jsonl"
  dst="$OUT/rootfs/opt/agentstate/steps-$shape.jsonl"
  if [ "$REPO/benchmarks/agent-state/annotate.py" -nt "$dst" ] \
     || [ "$src" -nt "$dst" ]; then
    echo "[fc-fixture] re-annotating $shape steps for $IID"
    ann=$(mktemp -d)
    python3 "$REPO/benchmarks/agent-state/annotate.py" \
      "$src" --shape "$shape" --out-dir "$ann" >/dev/null
    cp "$ann/annotated.jsonl" "$dst"
    rm -rf "$ann"
  fi
done
# the compiled rollback-apply helper (static; the driver prefers it over its
# python apply when present — Phase 34, the §4w lever)
gcc -static -O2 -Wall -Wextra -o "$OUT/rootfs/opt/agentstate/rbapply" \
  "$REPO/benchmarks/agent-state/rbapply.c"

# --- 2. RAFS pack -------------------------------------------------------------
if [ ! -f "$OUT/boot.rafs" ] || [ "$OUT/rootfs/opt/agentstate/replay_driver.py" -nt "$OUT/boot.rafs" ] \
   || [ "$OUT/rootfs/opt/agentstate/guest-init.sh" -nt "$OUT/boot.rafs" ] \
   || [ "$OUT/rootfs/opt/agentstate/rbapply" -nt "$OUT/boot.rafs" ]; then
  echo "[fc-fixture] packing RAFS for $IID"
  mkdir -p "$OUT/blobs"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$OUT/boot.rafs" -D "$OUT/blobs" "$OUT/rootfs"
fi

# --- 2b. DAX pack variant -----------------------------------------------------
# --compressor none: DAX maps the blobcache file pages straight into the
# guest, so the blob must hold raw content. (Chunk uncompressed offsets are
# inherently 4 KiB-aligned in v6 — nydus-image forces aligned_chunk for v6.)
if [ "$DAX" = "1" ]; then
  if [ ! -f "$OUT/boot-dax.rafs" ] || [ "$OUT/rootfs/opt/agentstate/replay_driver.py" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/agentstate/guest-init.sh" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/agentstate/rbapply" -nt "$OUT/boot-dax.rafs" ]; then
    echo "[fc-fixture] packing DAX RAFS (uncompressed) for $IID"
    mkdir -p "$OUT/blobs-dax"
    "$NYDUS_IMAGE" create -t dir-rafs -B "$OUT/boot-dax.rafs" -D "$OUT/blobs-dax" \
      --compressor none "$OUT/rootfs"
  fi
fi

# --- 3. shared initramfs ------------------------------------------------------
# rebuilt when missing or when this script (the /init heredoc) changed
build_irfs() {
  local mopts="$1" out="$2" kmod="${3:-required}"
  # the virtiofs module must match the GUEST kernel (vmlinuz), not the
  # host's uname -r — they diverge after a host kernel upgrade (latent
  # until a 6.17-host -> 7.0-host rebuild produced an unloadable module)
  [ -f "$FIX/vmlinuz" ] || { echo "[fc-fixture] vmlinuz missing — run the kernel download first" >&2; exit 1; }
  GUEST_KVER=$(file "$FIX/vmlinuz" | grep -oE 'version [0-9][0-9.]*-[0-9]+-generic' | awk '{print $2}')
  [ -n "$GUEST_KVER" ] || { echo "[fc-fixture] cannot read guest kernel version from $FIX/vmlinuz" >&2; exit 1; }
  echo "[fc-fixture] guest kernel: $GUEST_KVER (initramfs $out, mount opts '${mopts:-none}')"
  rm -rf "$FIX/irfs" && mkdir -p "$FIX/irfs/bin" "$FIX/irfs/lib/modules"
  cp "$(command -v busybox)" "$FIX/irfs/bin/busybox"
  # Ship the guest kernel's virtiofs.ko when the host still carries it —
  # /lib/modules/<guest-kver> rots once the host kernel rotates past the
  # frozen guest kernel (p92: the 6.17.0-35 tree is a module-less leftover
  # here). kmod=required (the plain irfs — stock-kernel boots DO insmod it)
  # dies loudly; kmod=optional (the DAX irfs — only ever boots the -dax
  # kernels, whose virtiofs is BUILT IN) omits it: the init's insmod below
  # is already conditional on the file being present.
  if zstd -d -c "/lib/modules/$GUEST_KVER/kernel/fs/fuse/virtiofs.ko.zst" \
       > "$FIX/irfs/lib/modules/.virtiofs.ko.tmp" 2>/dev/null \
     || cp "/lib/modules/$GUEST_KVER/kernel/fs/fuse/virtiofs.ko" \
       "$FIX/irfs/lib/modules/.virtiofs.ko.tmp" 2>/dev/null; then
    mv "$FIX/irfs/lib/modules/.virtiofs.ko.tmp" "$FIX/irfs/lib/modules/virtiofs.ko"
  else
    rm -f "$FIX/irfs/lib/modules/.virtiofs.ko.tmp"
    if [ "$kmod" = "optional" ]; then
      echo "[fc-fixture] virtiofs.ko for $GUEST_KVER not on this host — omitting from $out (the -dax kernels have virtiofs built in)"
    else
      echo "[fc-fixture] virtiofs.ko for $GUEST_KVER not on this host and $out boots the stock kernel — cannot build" >&2
      exit 1
    fi
  fi
  sed "s/@MOUNT_OPTS@/$mopts/" > "$FIX/irfs/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
# PID 1's stdio is /dev/console even without devtmpfs — ASRUN_FATAL lines
# reach the serial log (and the harness) regardless of mount failures.
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
# loopback up before the real root — agent trajectories run test servers
# on 127.0.0.1 (docker's --network none keeps lo up; a bare guest must too)
ip link set lo up 2>/dev/null || true
# present only when the guest kernel needs the module (a -dax kernel with
# virtiofs built in simply skips this; the mount below still succeeds)
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /newroot
mount -t virtiofs @MOUNT_OPTS@ agentvfs /newroot || echo "ASRUN_FATAL: virtiofs mount failed"
# /dev must ride into the guest as real devtmpfs, not store-served files:
# the repacked rootfs carries flattened device nodes (regular files), and a
# store /dev both mis-served POSIX semaphores and let a workload delete
# /dev/null (v5 cause C). Verify loudly after the move.
mkdir -p /newroot/dev
mount -o move /dev /newroot/dev || echo "ASRUN_FATAL: mount -o move /dev failed"
[ -c /newroot/dev/null ] || echo "ASRUN_FATAL: /newroot/dev/null not a char device post-move"
exec switch_root /newroot /opt/agentstate/guest-init.sh
EOF
  chmod +x "$FIX/irfs/init"
  (cd "$FIX/irfs" && find . | cpio -o -H newc --quiet | gzip) > "$out"
}

if [ ! -f "$FIX/irfs.cpio.gz" ] || [ "${BASH_SOURCE[0]}" -nt "$FIX/irfs.cpio.gz" ]; then
  echo "[fc-fixture] building initramfs"
  build_irfs "" "$FIX/irfs.cpio.gz"
fi
# DAX variant: dax=inode — per-inode DAX driven by the daemon's FUSE_ATTR_DAX
# attr marks (base regular files only); plain `-o dax` (always mode) would
# route overlay files into the DAX fault path, which v1 declines.
# kmod=optional: this irfs only ever boots the -dax kernels (virtiofs built
# in), so a host without the stock guest kernel's module tree still builds.
if [ "$DAX" = "1" ]; then
  if [ ! -f "$FIX/irfs-dax.cpio.gz" ] || [ "${BASH_SOURCE[0]}" -nt "$FIX/irfs-dax.cpio.gz" ]; then
    echo "[fc-fixture] building DAX initramfs"
    build_irfs "-o dax=inode" "$FIX/irfs-dax.cpio.gz" optional
  fi
fi

[ -f "$FIX/vmlinuz" ] || { echo "[fc-fixture] vmlinuz missing — run the kernel download first" >&2; exit 1; }
echo "[fc-fixture] ready: $OUT"
