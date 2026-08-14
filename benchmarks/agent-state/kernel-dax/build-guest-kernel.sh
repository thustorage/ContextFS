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
PATCH=$(dirname "${BASH_SOURCE[0]}")/fuse-dax-async-removemapping.patch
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
scripts/config --enable VIRTIO_FS \
  --disable DEBUG_INFO_DWARF5 --disable DEBUG_INFO_DWARF4 \
  --disable DEBUG_INFO_DWARF_TOOLCHAIN_DEFAULT --disable DEBUG_INFO_BTF \
  --disable DEBUG_INFO_BTF_MODULES --disable GDB_SCRIPTS --disable DEBUG_INFO \
  --set-str SYSTEM_TRUSTED_KEYS "" --set-str SYSTEM_REVOCATION_KEYS "" \
  --set-str LOCALVERSION "-dax"
make olddefconfig
make -j"$(nproc)" bzImage

cp arch/x86/boot/bzImage "$FIX/vmlinuz-dax"
echo "[kernel-dax] installed $FIX/vmlinuz-dax"
file "$FIX/vmlinuz-dax"
