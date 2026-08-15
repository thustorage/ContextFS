#!/usr/bin/env bash
# Phase 19-S1 spike: build the probe initramfs (irfs-probe.cpio.gz) that
# hash-oracles the block image against the virtio-fs serve in ONE boot
# (spec: docs/superpowers/specs/2026-08-15-agentvfs-phase19-block-hybrid-arm-design.md).
#
# The guest kernel (6.17.0-35) has VIRTIO_BLK + VIRTIO_MMIO built in — no
# block module needed. /init mounts the workspace virtiofs at /newroot
# (untouched comparison side), the probe image RO at /probe, emits three
# hash pairs + an mtime sample to the serial log, then powers off. The
# harness cell therefore "fails" post-hash (expected; the gate-scripts'
# expected-fatal pattern) — the hashes are read from the cell's guest log.
#
#   G19_S1_{VIRTIOFS,BLOCK}_META     names/types/modes/sizes (no mtimes)
#   G19_S1_{VIRTIOFS,BLOCK}_CONTENT  per-file sha256 stream, path-bound
#   G19_S1_MTIME_MISMATCH            n/50 sampled files with unequal mtimes
#
# Usage: bash benchmarks/agent-state/s1-probe-initrd.sh
set -euo pipefail

FIX=/mnt/disk/agentstate/fc-fixture
OUT="$FIX/irfs-probe.cpio.gz"
GUEST_KVER=$(file "$FIX/vmlinuz" | grep -oE 'version [0-9][0-9.]*-[0-9]+-generic' | awk '{print $2}')
[ -n "$GUEST_KVER" ] || { echo "cannot read guest kernel version" >&2; exit 1; }
echo "[s1] guest kernel: $GUEST_KVER"

rm -rf "$FIX/irfs-probe" && mkdir -p "$FIX/irfs-probe/bin" "$FIX/irfs-probe/lib/modules"
cp "$(command -v busybox)" "$FIX/irfs-probe/bin/busybox"
zstd -d -c "/lib/modules/$GUEST_KVER/kernel/fs/fuse/virtiofs.ko.zst" \
  > "$FIX/irfs-probe/lib/modules/virtiofs.ko" 2>/dev/null \
  || cp "/lib/modules/$GUEST_KVER/kernel/fs/fuse/virtiofs.ko" "$FIX/irfs-probe/lib/modules/"

cat > "$FIX/irfs-probe/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /newroot /probe
mount -t virtiofs agentvfs /newroot || echo "ASRUN_FATAL: virtiofs mount failed"

# virtio_blk + virtio_mmio are built into the guest kernel; the node may
# lag the driver bind by a beat. The probe drive is the guest's ONLY
# block device, so it binds as vda (accept vdb for future two-drive
# shapes).
i=0; while [ ! -e /dev/vda ] && [ ! -e /dev/vdb ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
VDEV=/dev/vda; [ -e /dev/vdb ] && VDEV=/dev/vdb
mount -t ext4 -o ro "$VDEV" /probe || echo "ASRUN_FATAL: probe drive mount failed ($VDEV)"

# busybox find has no -printf — the meta oracles are built from
# type-prefixed name streams + a batched stat stream instead.
meta()     { (cd "$1" && { find . -xdev -type d | sed 's/^/d /'; \
                           find . -xdev -type l | sed 's/^/l /'; \
                           find . -xdev -type f | sed 's/^/f /'; } \
               | sort | sha256sum | cut -d' ' -f1); }
metaattr() { (cd "$1" && find . -xdev -type f -exec stat -c '%a %s %n' {} + \
               | sort -k3 | sha256sum | cut -d' ' -f1); }
links()    { (cd "$1" && find . -xdev -type l | sort | while read -r l; do \
               printf '%s -> %s\n' "$l" "$(readlink "$l")"; done \
               | sha256sum | cut -d' ' -f1); }
content()  { (cd "$1" && find . -xdev -type f -print0 | sort -z \
               | xargs -0 sha256sum 2>/dev/null | sha256sum | cut -d' ' -f1); }

echo "G19_S1_VIRTIOFS_META=$(meta /newroot)"
echo "G19_S1_BLOCK_META=$(meta /probe)"
echo "G19_S1_VIRTIOFS_METAATTR=$(metaattr /newroot)"
echo "G19_S1_BLOCK_METAATTR=$(metaattr /probe)"
echo "G19_S1_VIRTIOFS_LINKS=$(links /newroot)"
echo "G19_S1_BLOCK_LINKS=$(links /probe)"
echo "G19_S1_VIRTIOFS_CONTENT=$(content /newroot)"
echo "G19_S1_BLOCK_CONTENT=$(content /probe)"

# mtime fidelity sample (mke2fs -d timestamp preservation is an open
# question; the meta hash deliberately excludes mtimes)
n=0
for f in $(cd /newroot && find . -xdev -type f | sort | head -50); do
  a=$(stat -c %Y "/newroot/$f" 2>/dev/null || echo x)
  b=$(stat -c %Y "/probe/$f" 2>/dev/null || echo y)
  [ "$a" = "$b" ] || n=$((n+1))
done
echo "G19_S1_MTIME_MISMATCH=$n/50"
echo "G19_S1_DONE"
sync
poweroff -f || echo o > /proc/sysrq-trigger
EOF
chmod +x "$FIX/irfs-probe/init"

(cd "$FIX/irfs-probe" && find . | cpio -o -H newc --quiet | gzip) > "$OUT"
echo "[s1] ready: $OUT"
echo "[s1] ride with: AGENTVFS_FC_INITRD=$OUT AGENTVFS_FC_PROBE=1 AGENTVFS_FC_PROBE_DRIVE=<img>"
