#!/usr/bin/env bash
# p24 S-a — harvest-fidelity spike (spec-to-be:
# docs/superpowers/specs/2026-08-17-agentvfs-phase24-block-hybrid-design.md).
#
# Question: can the host, unprivileged, reconstruct the guest's merged view
# from an overlayfs UPPER ext4 image alone (debugfs state-merge), exactly —
# whiteouts, opaque dirs, hardlinks, symlinks, xattrs, ns mtimes, uid/gid?
#
# Shape: FC guest boots with two virtio-blk drives — vda = RO base ext4
# (the fsdig8 fixture image), vdb = RW empty ext4 upper — root = overlayfs
# lower+upper. The guest runs p24-battery.py (fixed deterministic op set:
# copy-up append, whiteout delete, dir whiteout+opaque recreate, file and
# dir renames, truncate, hardlink, symlink, xattr, chown, pure-upper ops),
# then walks the merged root with p24-walker.py. Host side: pause, harvest
# the upper image into a pristine tree copy, and run the same battery on a
# second pristine copy. Three-way oracle (uid/gid-normalized):
#   guest-merged == host-harvest-reconstruction == host-logical-reference
# plus a metadata sidecar check (harvest manifest uid/gid/mode/mtime vs the
# guest's own walk lines, extracted from the upper as /tmp/mergelist.txt).
#
# No nydusd, no CAS store — S-a isolates the debugfs harvest path only
# (CAS ingestion of the delta is existing machinery).
#
# Usage: OUT=<dir> bash scripts/spike/p24-harvest-fidelity.sh
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p24-harvest}"
FIX=/mnt/disk/agentstate/fc-fixture
IID=fsdig8__pytest-5631
BASE_IMG="$FIX/$IID/rootfs.ext4"
FC=${AGENTVFS_FC_BIN:-$ROOT/thirdparty/firecracker/build/cargo_target/release/firecracker}
[[ -x $FC ]] || FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
HERE="$ROOT/scripts/spike"

if pgrep -x firecracker >/dev/null; then
  echo "leftover firecracker processes — kill them first" >&2; exit 1
fi
[[ -f $BASE_IMG && -f $FIX/vmlinuz && -f $FIX/irfs.cpio.gz ]] \
  || { echo "fixture incomplete ($BASE_IMG / vmlinuz / irfs.cpio.gz)" >&2; exit 1; }

R=$OUT/run
rm -rf "$OUT"; mkdir -p "$R"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

# --- drives: fixture base in place (RO — never mutated), fresh upper -------
truncate -s 512M "$R/upper.img"
mke2fs -q -t ext4 -F "$R/upper.img"

# --- spike initrd: overlay root over the two block drives -------------------
log "building spike initramfs"
SPIKE=$OUT/irfs-p24a
rm -rf "$SPIKE"; mkdir -p "$SPIKE"
( cd "$SPIKE" && zcat "$FIX/irfs.cpio.gz" | cpio -idm --quiet )
cp "$HERE/p24-battery.py" "$SPIKE/battery.py"
cp "$HERE/p24-walker.py" "$SPIKE/walker.py"
# overlayfs is a module in the guest kernel (CONFIG_OVERLAY_FS=m) — carry it
# the same way fc_fixture.sh carries virtiofs.ko (kernel-matched)
GUEST_KVER=$(file "$FIX/vmlinuz" | grep -oE 'version [0-9][0-9.]*-[0-9]+-generic' | awk '{print $2}')
zstd -d -c "/lib/modules/$GUEST_KVER/kernel/fs/overlayfs/overlay.ko.zst" \
  > "$SPIKE/lib/modules/overlay.ko" 2>/dev/null \
  || cp "/lib/modules/$GUEST_KVER/kernel/fs/overlayfs/overlay.ko" "$SPIKE/lib/modules/"
cat > "$SPIKE/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: devtmpfs failed"
ip link set lo up 2>/dev/null || true
insmod /lib/modules/overlay.ko || echo "ASRUN_FATAL: overlay.ko failed"
# two virtio-blk drives, identified by SIZE (vd letter order is attach-order,
# never assume it): base = 4 GiB fixture image, upper = 512 MiB empty
i=0; while [ $i -lt 200 ]; do
  [ "$(ls /sys/class/block/ 2>/dev/null | grep -c '^vd')" -ge 2 ] && break
  sleep 0.1; i=$((i+1))
done
BASE=; UPPER=
for d in /sys/class/block/vd*; do
  s=$(cat "$d/size")
  n=${d##*/}
  if [ "$s" -gt 5000000 ]; then BASE=/dev/$n; else UPPER=/dev/$n; fi
done
[ -n "$BASE" ] && [ -n "$UPPER" ] || { echo "ASRUN_FATAL: drive discovery ($BASE $UPPER)"; }
mkdir -p /lower /upper /newroot
mount -t ext4 -o ro "$BASE" /lower || echo "ASRUN_FATAL: base mount failed"
mount -t ext4 -o rw "$UPPER" /upper || echo "ASRUN_FATAL: upper mount failed"
touch /upper/.w && rm -f /upper/.w || echo "ASRUN_FATAL: upper not writable"
mkdir -p /upper/upper /upper/work
mount -t overlay overlay -o lowerdir=/lower,upperdir=/upper/upper,workdir=/upper/work /newroot \
  || echo "ASRUN_FATAL: overlay mount failed"
mkdir -p /newroot/dev /newroot/tmp
mount -o move /dev /newroot/dev || echo "ASRUN_FATAL: mount -o move /dev failed"
[ -c /newroot/dev/null ] || echo "ASRUN_FATAL: /newroot/dev/null not a char device post-move"
cp /battery.py /walker.py /newroot/tmp/
chroot /newroot /opt/miniconda3/bin/python3 /tmp/battery.py / \
  && chroot /newroot /opt/miniconda3/bin/python3 /tmp/walker.py / /tmp/mergelist.txt \
  && sync && echo P24A_BATTERY_DONE \
  || echo "ASRUN_FATAL: battery/walk chain failed"
while :; do sleep 60; done
EOF
chmod +x "$SPIKE/init"
( cd "$SPIKE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p24a.cpio.gz"

# --- boot ------------------------------------------------------------------
log "starting firecracker (1 vcpu / 1024 MiB, two drives)"
rm -f "$R/fc.sock" "$R/fifo"; : > "$R/guest.log"; : > "$R/fc.log"
mkfifo "$R/fifo"
exec {FCFD}<>"$R/fifo"
( cd "$R" && exec "$FC" --api-sock "$R/fc.sock" --id "p24a-$$" ) \
  <&"$FCFD" > "$R/guest.log" 2> "$R/fc.log" &
PIDS+=($!)
for _ in $(seq 100); do [[ -S $R/fc.sock ]] && break; sleep 0.1; done
[[ -S $R/fc.sock ]] || { tail -n 20 "$R/fc.log" >&2 || true; echo "FC socket never appeared" >&2; exit 1; }

fc_must() {
  local code
  code=$(curl -sS --unix-socket "$R/fc.sock" -X "$1" -H 'Content-Type: application/json' \
           --data-raw "$3" -o /dev/null -w '%{http_code}' "http://localhost$2")
  [[ $code == 2* ]] || { echo "fc $1 $2 -> $code" >&2; exit 1; }
}
fc_must PUT /machine-config '{"vcpu_count": 1, "mem_size_mib": 1024}'
fc_must PUT /boot-source "{
  \"kernel_image_path\": \"$FIX/vmlinuz\",
  \"initrd_path\": \"$OUT/irfs-p24a.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
}"
fc_must PUT /drives/base  "{\"drive_id\": \"base\",  \"path_on_host\": \"$BASE_IMG\", \"is_root_device\": false, \"is_read_only\": true}"
fc_must PUT /drives/upper "{\"drive_id\": \"upper\", \"path_on_host\": \"$R/upper.img\", \"is_root_device\": false, \"is_read_only\": false}"
fc_must PUT /actions '{"action_type": "InstanceStart"}'

log "waiting for the battery (capped 300 s)"
t0=$SECONDS
until grep -q P24A_BATTERY_DONE "$R/guest.log" 2>/dev/null; do
  if (( SECONDS - t0 > 300 )); then tail -n 40 "$R/guest.log" >&2; echo "battery never finished" >&2; exit 1; fi
  grep -q 'ASRUN_FATAL' "$R/guest.log" && { tail -n 30 "$R/guest.log" >&2; echo "fatal in guest" >&2; exit 1; }
  sleep 2
done
GWALK=$(grep -o 'WALK_SHA=[0-9a-f]* WALK_SHA_NG=[0-9a-f]* entries=[0-9]*' "$R/guest.log" | tail -1 || true)
[[ -n $GWALK ]] || { echo "battery marked done but no guest walk line" >&2; exit 1; }
log "battery done in $((SECONDS - t0)) s; guest $GWALK"
fc_must PATCH /vm '{"state": "Paused"}'

# --- host harvest -----------------------------------------------------------
# References materialize FROM THE BASE IMAGE (not the fixture tree — the
# tree drifts out of band; S1's /lost+found delta and a wheels-dir regen
# both bit the cp -a route). rdump-fix preserves symlink mtimes + hardlink
# groups that plain rdump loses.
log "harvesting the upper image (guest paused)"
mkdir -p "$R/refharvest"
python3 "$HERE/p24-rdump-fix.py" "$BASE_IMG" "$R/refharvest" > /dev/null
t0=$SECONDS
python3 "$HERE/p24-harvest.py" "$R/upper.img" --upper-dir /upper \
  --apply-to "$R/refharvest" --work "$R/hw" --manifest "$R/manifest.json" \
  --check-against "$R/refharvest/tmp/mergelist.txt" \
  > "$R/harvest.log" 2>&1 || { cat "$R/harvest.log" >&2; echo "harvest failed" >&2; exit 1; }
cat "$R/harvest.log"
log "harvest applied in $((SECONDS - t0)) s"

# --- oracles ----------------------------------------------------------------
HWALK=$(python3 "$HERE/p24-walker.py" "$R/refharvest" | tail -1)
log "harvest reconstruction: $HWALK"

mkdir -p "$R/ref2"
python3 "$HERE/p24-rdump-fix.py" "$BASE_IMG" "$R/ref2" > /dev/null
# same names as the initrd carries (guest: /tmp/battery.py + /tmp/walker.py)
cp "$HERE/p24-battery.py" "$R/ref2/tmp/battery.py"
cp "$HERE/p24-walker.py" "$R/ref2/tmp/walker.py"
python3 "$HERE/p24-battery.py" "$R/ref2" > /dev/null
RWALK=$(python3 "$HERE/p24-walker.py" "$R/ref2" | tail -1)
log "logical reference:        $RWALK"

G_NG=$(echo "$GWALK" | grep -o 'WALK_SHA_NG=[0-9a-f]*' | cut -d= -f2)
H_NG=$(echo "$HWALK" | grep -o 'WALK_SHA_NG=[0-9a-f]*' | cut -d= -f2)
R_NG=$(echo "$RWALK" | grep -o 'WALK_SHA_NG=[0-9a-f]*' | cut -d= -f2)
echo
echo "guest merged : $G_NG"
echo "harvest      : $H_NG"
echo "reference    : $R_NG"
ok=1
[[ $G_NG == $H_NG ]] || { ok=0; echo "MISMATCH: guest vs harvest"; }
[[ $G_NG == $R_NG ]] || { ok=0; echo "MISMATCH: guest vs logical reference"; }
grep -q METADATA_CHECK_OK "$R/harvest.log" || { ok=0; echo "metadata sidecar check failed"; }
[[ $ok == 1 ]] && echo "P24A_VERDICT: FIDELITY PASS" || { echo "P24A_VERDICT: FAIL"; exit 1; }
