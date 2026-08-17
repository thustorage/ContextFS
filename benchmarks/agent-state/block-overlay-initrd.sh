#!/usr/bin/env bash
# Phase 25 block-hybrid: build the overlay block-root initramfs
# (irfs-block-overlay.cpio.gz) — the guest's workspace root is
# overlayfs(lower = RO base ext4 on vda, upper = small RW ext4 on vdb),
# with the virtio-fs CAS serve side-mounted READ-ONLY as the control plane
# (spec: docs/superpowers/specs/2026-08-17-agentvfs-phase24-block-hybrid-design.md;
# the block-mode harvest reconciles the CAS delta against the upper, so a
# guest write through the control plane would be invisible to it — RO
# enforces the recorded constraint; the workload never touches it anyway,
# the S2 v1 lesson).
#
# /init layout (s2-block-initrd.sh skeleton + the overlay pair):
#   /robase             RO ext4 from /dev/vda (the content-keyed base image)
#   /rwupper            RW ext4 from /dev/vdb (the per-VM upper image)
#   /newroot            overlayfs over (robase, /rwupper/upper, /rwupper/work)
#   /newroot/mnt/agentvfs  the virtio-fs control plane, mounted READ-ONLY
# Writability + overlay probes guard against busybox mount's silent
# fallbacks (the S2 v1 lessons). virtio_blk/virtio_mmio/overlayfs are built
# into the guest kernel; virtiofs.ko is carried for the side mount.
# guest-init.sh runs unmodified.
#
# Usage: bash benchmarks/agent-state/block-overlay-initrd.sh
set -euo pipefail

FIX=/mnt/disk/agentstate/fc-fixture
OUT="$FIX/irfs-block-overlay.cpio.gz"
GUEST_KVER=$(file "$FIX/vmlinuz" | grep -oE 'version [0-9][0-9.]*-[0-9]+-generic' | awk '{print $2}')
[ -n "$GUEST_KVER" ] || { echo "cannot read guest kernel version" >&2; exit 1; }

rm -rf "$FIX/irfs-block-overlay" && mkdir -p "$FIX/irfs-block-overlay/bin" "$FIX/irfs-block-overlay/lib/modules"
cp "$(command -v busybox)" "$FIX/irfs-block-overlay/bin/busybox"
# virtiofs.ko for the side mount; overlay.ko for the root (the stock guest
# kernel has overlayfs as a module — "No such device" without it).
for mod in fs/fuse/virtiofs.ko fs/overlayfs/overlay.ko; do
  zstd -d -c "/lib/modules/$GUEST_KVER/kernel/$mod.zst" \
    > "$FIX/irfs-block-overlay/lib/modules/$(basename "$mod")" 2>/dev/null \
    || cp "/lib/modules/$GUEST_KVER/kernel/$mod" "$FIX/irfs-block-overlay/lib/modules/"
done

cat > "$FIX/irfs-block-overlay/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
ip link set lo up 2>/dev/null || true
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
[ -e /lib/modules/overlay.ko ] && insmod /lib/modules/overlay.ko || echo "ASRUN_FATAL: no overlay.ko"
# vda = RO base image, vdb = RW upper (attach order); virtio_blk/mmio built in.
i=0; while [ ! -e /dev/vdb ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
[ -e /dev/vda ] && [ -e /dev/vdb ] || echo "ASRUN_FATAL: missing drive pair (vda/vdb)"
mkdir -p /robase /rwupper /newroot
mount -t ext4 -o ro /dev/vda /robase || echo "ASRUN_FATAL: base mount failed"
mount -t ext4 -o rw /dev/vdb /rwupper || echo "ASRUN_FATAL: upper mount failed"
# the overlay pair (upper+work live inside the vdb image).
mount -t overlay overlay -o lowerdir=/robase,upperdir=/rwupper/upper,workdir=/rwupper/work /newroot \
  || echo "ASRUN_FATAL: overlay mount failed"
# writability probe — a RO fallback must die loudly here, not mid-dig.
if ! touch /newroot/.p25rw 2>/dev/null; then echo "ASRUN_FATAL: overlay root is read-only"; else rm -f /newroot/.p25rw; fi
# the base really is the lower: a fixture sentinel must be visible.
[ -e /newroot/etc/os-release ] || echo "ASRUN_FATAL: base content not visible through the overlay"
# side mount: the virtio-fs control plane, READ-ONLY (the harvest
# reconciles the CAS delta against the upper — guest writes through the
# control plane would be invisible to it).
mkdir -p /newroot/mnt/agentvfs
mount -t virtiofs -o ro agentvfs /newroot/mnt/agentvfs || echo "ASRUN_FATAL: side virtiofs mount failed"
# /dev rides into the guest as real devtmpfs (the base image's /dev carries
# flattened device nodes as regular files) — same rule as the virtiofs flow.
mkdir -p /newroot/dev
mount -o move /dev /newroot/dev || echo "ASRUN_FATAL: mount -o move /dev failed"
[ -c /newroot/dev/null ] || echo "ASRUN_FATAL: /newroot/dev/null not a char device post-move"
exec switch_root /newroot /opt/agentstate/guest-init.sh
EOF
chmod +x "$FIX/irfs-block-overlay/init"

(cd "$FIX/irfs-block-overlay" && find . | cpio -o -H newc --quiet | gzip) > "$OUT"
echo "[p25] ready: $OUT"
