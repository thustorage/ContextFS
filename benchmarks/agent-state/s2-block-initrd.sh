#!/usr/bin/env bash
# Phase 19-S2: build the block-root initramfs (irfs-block.cpio.gz) — the
# guest's workspace root IS the RW ext4 image on the only virtio-blk
# drive (spec: docs/superpowers/specs/2026-08-15-agentvfs-phase19-block-hybrid-arm-design.md).
#
# /init layout (fc_fixture.sh skeleton + S2 changes):
#   /newroot            RW ext4 from /dev/vda — the workspace under test
#   /newroot/mnt/agentvfs  the virtio-fs serve, SIDE-MOUNTED — never touched
#                       by the workload, but the mount makes the daemon's
#                       store/commit path behave exactly as on the fs arm
#                       (S2 v1 lesson: with no guest mount at all, the
#                       store never materializes and _baseline_full's
#                       store_dump dies on an empty --list).
# A writability probe guards against busybox mount's silent RO fallback
# (the same v1 lesson: a RO-attached drive booted "fine").
# virtio_blk/virtio_mmio are built into the guest kernel; virtiofs.ko is
# carried for the side mount. guest-init.sh runs unmodified (it mounts
# only proc/sysfs/dev-shm; census markers stay off — no ascensus=1).
#
# Usage: bash benchmarks/agent-state/s2-block-initrd.sh
set -euo pipefail

FIX=/mnt/disk/agentstate/fc-fixture
OUT="$FIX/irfs-block.cpio.gz"
GUEST_KVER=$(file "$FIX/vmlinuz" | grep -oE 'version [0-9][0-9.]*-[0-9]+-generic' | awk '{print $2}')
[ -n "$GUEST_KVER" ] || { echo "cannot read guest kernel version" >&2; exit 1; }

rm -rf "$FIX/irfs-block" && mkdir -p "$FIX/irfs-block/bin" "$FIX/irfs-block/lib/modules"
cp "$(command -v busybox)" "$FIX/irfs-block/bin/busybox"
zstd -d -c "/lib/modules/$GUEST_KVER/kernel/fs/fuse/virtiofs.ko.zst" \
  > "$FIX/irfs-block/lib/modules/virtiofs.ko" 2>/dev/null \
  || cp "/lib/modules/$GUEST_KVER/kernel/fs/fuse/virtiofs.ko" "$FIX/irfs-block/lib/modules/"

cat > "$FIX/irfs-block/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
# loopback up before the real root — agent trajectories run test servers
# on 127.0.0.1
ip link set lo up 2>/dev/null || true
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
# the ONLY block drive binds as vda; virtio_blk/virtio_mmio are built in.
i=0; while [ ! -e /dev/vda ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
mkdir -p /newroot
mount -t ext4 -o rw /dev/vda /newroot || echo "ASRUN_FATAL: block root mount failed"
# writability probe — a RO fallback must die loudly here, not mid-dig.
if ! touch /newroot/.s2rw 2>/dev/null; then echo "ASRUN_FATAL: block root is read-only"; else rm -f /newroot/.s2rw; fi
# side mount: the virtio-fs control plane (unused by the workload).
mkdir -p /newroot/mnt/agentvfs
mount -t virtiofs agentvfs /newroot/mnt/agentvfs || echo "ASRUN_FATAL: side virtiofs mount failed"
# /dev rides into the guest as real devtmpfs (the rootfs carries flattened
# device nodes as regular files) — same rule as the virtiofs flow.
mkdir -p /newroot/dev
mount -o move /dev /newroot/dev || echo "ASRUN_FATAL: mount -o move /dev failed"
[ -c /newroot/dev/null ] || echo "ASRUN_FATAL: /newroot/dev/null not a char device post-move"
exec switch_root /newroot /opt/agentstate/guest-init.sh
EOF
chmod +x "$FIX/irfs-block/init"

(cd "$FIX/irfs-block" && find . | cpio -o -H newc --quiet | gzip) > "$OUT"
echo "[s2] ready: $OUT"
