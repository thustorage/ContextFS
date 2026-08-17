#!/usr/bin/env bash
# build-guest-kernel.sh — build the DAX guest kernel (vmlinuz-dax).
#
# Vanilla 6.17.13 + fuse-dax-async-removemapping.patch, configured from the
# stock guest kernel's Ubuntu config with virtiofs switched to built-in, so
# the resulting bzImage needs no initramfs module. Installs to
# $FIX/vmlinuz-dax, which gate13 and the FC adapter prefer for DAX runs
# (AGENTVFS_FC_KERNEL / G13_KERNEL override).
#
# Usage: build-guest-kernel.sh
# Env:   KBUILD (default /mnt/disk/agentstate/kbuild)
#        FIX    (default /mnt/disk/agentstate/fc-fixture)
#        BASE_CONFIG (default /boot/config-6.17.0-35-generic)
set -euo pipefail

KVER=6.17.13
KBUILD=${KBUILD:-/mnt/disk/agentstate/kbuild}
FIX=${FIX:-/mnt/disk/agentstate/fc-fixture}
BASE_CONFIG=${BASE_CONFIG:-/boot/config-6.17.0-35-generic}
PATCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/fuse-dax-async-removemapping.patch
SRC=$KBUILD/linux-$KVER

mkdir -p "$KBUILD" "$FIX"
if [ ! -d "$SRC" ]; then
  [ -f "$KBUILD/linux-$KVER.tar.xz" ] || \
    curl -fSL -o "$KBUILD/linux-$KVER.tar.xz" \
      "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$KVER.tar.xz"
  tar -C "$KBUILD" -xJf "$KBUILD/linux-$KVER.tar.xz"
fi

cd "$SRC"
if patch -p1 -R --dry-run -s < "$PATCH" >/dev/null 2>&1; then
  echo "[kernel-dax] patch already applied"
else
  patch -p1 < "$PATCH"
fi

cp "$BASE_CONFIG" .config
# virtiofs built in (no initramfs module); no debug info (build speed);
# no canonical cert files (vanilla tree); tag the release as -dax.
# OVERLAY_FS_REDIRECT_DIR=y (2026-08-17, owner call): the block-hybrid
# overlay root then supports renaming LOWER dirs (stock answers EXDEV) —
# overlayfs records the rename as a trusted.overlay.redirect xattr in the
# upper. The harvest fails loudly on that xattr (upper_harvest.rs);
# redirect reconstruction into CAS remains unfunded.
scripts/config --enable VIRTIO_FS \
  --enable OVERLAY_FS_REDIRECT_DIR \
  --disable DEBUG_INFO_DWARF5 --disable DEBUG_INFO_DWARF4 \
  --disable DEBUG_INFO_DWARF_TOOLCHAIN_DEFAULT --disable DEBUG_INFO_BTF \
  --disable DEBUG_INFO_BTF_MODULES --disable GDB_SCRIPTS --disable DEBUG_INFO \
  --set-str SYSTEM_TRUSTED_KEYS "" --set-str SYSTEM_REVOCATION_KEYS "" \
  --set-str LOCALVERSION "-dax"
make olddefconfig
make -j"$(nproc)" bzImage
# overlayfs stays a MODULE (=m): the block arm's overlay root needs the
# matching overlay.ko in irfs-block-overlay (block-overlay-initrd.sh sources
# fs/overlayfs/overlay.ko from THIS tree). `make bzImage` alone never runs
# the modules modpost, so Module.symvers is absent and a bare
# M=fs/overlayfs build cannot get modversions CRCs — build ALL modules
# (one-time cost on a fresh tree, incremental after) to keep the pair
# coherent.
make -j"$(nproc)" modules

cp arch/x86/boot/bzImage "$FIX/vmlinuz-dax"
echo "[kernel-dax] installed $FIX/vmlinuz-dax"
file "$FIX/vmlinuz-dax"
echo "[kernel-dax] overlay.ko: $SRC/fs/overlayfs/overlay.ko"
