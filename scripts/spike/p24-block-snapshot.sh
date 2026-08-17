#!/usr/bin/env bash
# p24 S-b — block-drive snapshot/restore + symlink-repoint spike.
#
# Questions (19-D rollback/fork mechanisms, unverified on this FC fork):
#   (i)  RESTORE CONSISTENCY: does snapshot/create + snapshot/load work with
#        two virtio-blk drives attached, and is the guest's fs view coherent
#        after restore when base+upper ride the SAME symlink paths (upper
#        content as-of-checkpoint restored with the RAM)?
#   (ii) GENERATION ADVANCE: a fresh boot with the base symlink repointed to
#        a DIFFERENT image sees the new image (the rollback/restore-to-other-
#        root mechanism — at any real restore the RAM comes from the same
#        checkpoint as the image, so content consistency is by construction;
#        what needs proving is the FC-level rebinding).
# Also records snapshot/create and load+resume walls with drives attached.
#
# Usage: OUT=<dir> bash scripts/spike/p24-block-snapshot.sh
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p24-blocksnap}"
FIX=/mnt/disk/agentstate/fc-fixture
IID=fsdig8__pytest-5631
FC=${AGENTVFS_FC_BIN:-$ROOT/thirdparty/firecracker/build/cargo_target/release/firecracker}
[[ -x $FC ]] || FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker

if pgrep -x firecracker >/dev/null; then
  echo "leftover firecracker processes — kill them first" >&2; exit 1
fi

R=$OUT/run
rm -rf "$OUT"; mkdir -p "$R"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

# --- drive files -------------------------------------------------------------
# base symlink: arm (i) -> baseA (the fixture image, RO in place);
# arm (ii) repoints to baseB = baseA + a sentinel file (debugfs -w write —
# unprivileged, no rebuild).
cp --sparse=always "$FIX/$IID/rootfs.ext4" "$R/baseB.img"
printf 'p24b sentinel — only in image B\n' > "$R/sentinel.txt"
debugfs -w -R 'write /dev/stdin /p24b-sentinel.txt' "$R/baseB.img" < "$R/sentinel.txt" > /dev/null 2>&1
ln -sfn "$FIX/$IID/rootfs.ext4" "$R/base"
truncate -s 512M "$R/upperA.img" "$R/upperB.img"
mke2fs -q -t ext4 -F "$R/upperA.img" > /dev/null
mke2fs -q -t ext4 -F "$R/upperB.img" > /dev/null
ln -sfn "$R/upperA.img" "$R/upper"

# --- initrd: overlay root + console read-loop for post-restore checks -------
log "building spike initramfs"
SPIKE=$OUT/irfs-p24b
rm -rf "$SPIKE"; mkdir -p "$SPIKE"
( cd "$SPIKE" && zcat "$FIX/irfs.cpio.gz" | cpio -idm --quiet )
GUEST_KVER=$(file "$FIX/vmlinuz" | grep -oE 'version [0-9][0-9.]*-[0-9]+-generic' | awk '{print $2}')
zstd -d -c "/lib/modules/$GUEST_KVER/kernel/fs/overlayfs/overlay.ko.zst" \
  > "$SPIKE/lib/modules/overlay.ko" 2>/dev/null \
  || cp "/lib/modules/$GUEST_KVER/kernel/fs/overlayfs/overlay.ko" "$SPIKE/lib/modules/"
cat > "$SPIKE/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc; mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: devtmpfs failed"
ip link set lo up 2>/dev/null || true
insmod /lib/modules/overlay.ko || echo "ASRUN_FATAL: overlay.ko failed"
i=0; while [ $i -lt 200 ]; do
  [ "$(ls /sys/class/block/ 2>/dev/null | grep -c '^vd')" -ge 2 ] && break
  sleep 0.1; i=$((i+1))
done
BASE=; UPPER=
for d in /sys/class/block/vd*; do
  s=$(cat "$d/size"); n=${d##*/}
  if [ "$s" -gt 5000000 ]; then BASE=/dev/$n; else UPPER=/dev/$n; fi
done
[ -n "$BASE" ] && [ -n "$UPPER" ] || { echo "ASRUN_FATAL: drive discovery ($BASE $UPPER)"; }
mkdir -p /lower /upper /newroot
mount -t ext4 -o ro "$BASE" /lower || echo "ASRUN_FATAL: base mount failed"
mount -t ext4 -o rw "$UPPER" /upper || echo "ASRUN_FATAL: upper mount failed"
mkdir -p /upper/upper /upper/work
mount -t overlay overlay -o lowerdir=/lower,upperdir=/upper/upper,workdir=/upper/work /newroot \
  || echo "ASRUN_FATAL: overlay mount failed"
mkdir -p /newroot/dev
mount -o move /dev /newroot/dev || echo "ASRUN_FATAL: mount -o move /dev failed"
[ -c /newroot/dev/null ] || echo "ASRUN_FATAL: no /dev/null"
chroot /newroot /bin/bash -s <<'GUEST'
[ -f /p24b-sentinel.txt ] && echo P24B_SENTINEL_OK || echo P24B_SENTINEL_ABSENT
echo "p24b marker M1 — written pre-snapshot" > /probe_m1.txt
head -c 1000 /testbed/README.rst > /dev/null && echo P24B_BASE_READ_OK
sync
echo P24B_READY
# post-restore check channel: the host writes single letters to the serial fifo
while true; do
  read -r cmd < /dev/console || continue
  case "$cmd" in
    R)
      cat /probe_m1.txt
      head -c 1000 /testbed/README.rst > /dev/null && echo P24B_R_BASE_OK
      echo "p24b marker M2 — written post-restore" > /probe_m2.txt
      sync
      cat /probe_m2.txt
      echo P24B_RESTORE_CHECK_DONE
      ;;
  esac
done
GUEST
EOF
chmod +x "$SPIKE/init"
( cd "$SPIKE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p24b.cpio.gz"

start_fc() { # <sock>
  rm -f "$1" "$R/fifo"; : > "$R/guest.log"; : > "$R/fc.log"
  mkfifo "$R/fifo"; exec {FCFD}<>"$R/fifo"
  ( cd "$R" && exec "$FC" --api-sock "$1" --id "p24b-$$" ) <&"$FCFD" > "$R/guest.log" 2> "$R/fc.log" &
  PIDS+=($!)
  for _ in $(seq 100); do [[ -S $1 ]] && break; sleep 0.1; done
  [[ -S $1 ]] || { tail -n 20 "$R/fc.log" >&2 || true; echo "FC socket never appeared" >&2; exit 1; }
}
fcapi() { # <sock> <method> <path> [json]
  local code
  code=$(curl -sS --unix-socket "$1" -X "$2" -H 'Content-Type: application/json' \
           ${4:+--data-raw "$4"} -o /dev/null -w '%{http_code}' "http://localhost$3")
  [[ $code == 2* ]] || { echo "fc $2 $3 -> $code" >&2; exit 1; }
}
boot_cfg() { # <sock>
  fcapi "$1" PUT /machine-config '{"vcpu_count": 1, "mem_size_mib": 1024}'
  fcapi "$1" PUT /boot-source "{
    \"kernel_image_path\": \"$FIX/vmlinuz\",
    \"initrd_path\": \"$OUT/irfs-p24b.cpio.gz\",
    \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
  }"
  fcapi "$1" PUT /drives/base  "{\"drive_id\": \"base\",  \"path_on_host\": \"$R/base\", \"is_root_device\": false, \"is_read_only\": true}"
  fcapi "$1" PUT /drives/upper "{\"drive_id\": \"upper\", \"path_on_host\": \"$R/upper\", \"is_root_device\": false, \"is_read_only\": false}"
}

wait_grep() { # <log> <pattern> <timeout-s>
  local t0=$SECONDS
  until grep -q "$2" "$1" 2>/dev/null; do
    (( SECONDS - t0 > $3 )) && { tail -n 30 "$1" >&2; echo "timeout waiting for $2" >&2; exit 1; }
    grep -q 'ASRUN_FATAL' "$1" && { tail -n 30 "$1" >&2; echo "fatal in guest" >&2; exit 1; }
    sleep 1
  done
}

# === arm (i): boot -> mark -> Full snapshot with drives -> restore ==========
log "arm (i): boot on baseA + upperA"
start_fc "$R/fc.sock"
boot_cfg "$R/fc.sock"
fcapi "$R/fc.sock" PUT /actions '{"action_type": "InstanceStart"}'
wait_grep "$R/guest.log" P24B_READY 300
grep -q P24B_BASE_READ_OK "$R/guest.log" && log "guest read the base image fine" || { echo "base read failed" >&2; exit 1; }
grep -q P24B_SENTINEL_ABSENT "$R/guest.log" && log "sentinel correctly absent on baseA" || { echo "sentinel state wrong on baseA" >&2; exit 1; }

fcapi "$R/fc.sock" PATCH /vm '{"state": "Paused"}'
t0=$(date +%s%N)
fcapi "$R/fc.sock" PUT /snapshot/create "{
  \"snapshot_path\": \"$R/snap.vmstate\",
  \"mem_file_path\": \"$R/snap.mem\",
  \"snapshot_type\": \"Full\"
}"
t1=$(date +%s%N)
CREATE_MS=$(( (t1 - t0) / 1000000 ))
[[ -s $R/snap.vmstate && -s $R/snap.mem ]] || { echo "snapshot files missing" >&2; exit 1; }
# the per-checkpoint upper copy — the state triple's fs-delta half
cp --sparse=always "$R/upperA.img" "$R/upper@k.img"
kill "${PIDS[-1]}" 2>/dev/null; PIDS=("${PIDS[@]:0:$((${#PIDS[@]}-1))}")
sleep 0.5
log "arm (i): snapshot/create with drives took ${CREATE_MS} ms; restoring on a fresh FC (base->baseA, upper->upper@k)"
ln -sfn "$R/upper@k.img" "$R/upper"

start_fc "$R/fc2.sock"
# snapshot/load must be the FIRST config call on the restore FC — any prior
# config is rejected ("not allowed after configuring boot-specific
# resources"; measured this run). Machine config comes from the vmstate.
t0=$(date +%s%N)
fcapi "$R/fc2.sock" PUT /snapshot/load "{
  \"snapshot_path\": \"$R/snap.vmstate\",
  \"mem_backend\": {\"backend_path\": \"$R/snap.mem\", \"backend_type\": \"File\"},
  \"resume_vm\": false
}"
t1=$(date +%s%N)
LOAD_MS=$(( (t1 - t0) / 1000000 ))
fcapi "$R/fc2.sock" PATCH /vm '{"state": "Resumed"}'
t2=$(date +%s%N)
echo R > "$R/fifo"
wait_grep "$R/guest.log" P24B_RESTORE_CHECK_DONE 60
t3=$(date +%s%N)
grep -q 'p24b marker M1' "$R/guest.log" && log "M1 (pre-snapshot upper write) present post-restore" || { echo "M1 MISSING post-restore" >&2; exit 1; }
grep -q P24B_R_BASE_OK "$R/guest.log" || { echo "base unreadable post-restore" >&2; exit 1; }
grep -q 'p24b marker M2' "$R/guest.log" || { echo "post-restore write failed" >&2; exit 1; }
log "arm (i): load ${LOAD_MS} ms + resume+check $(( (t3 - t2) / 1000000 )) ms — RESTORE CONSISTENCY PASS"
kill "${PIDS[-1]}" 2>/dev/null; PIDS=("${PIDS[@]:0:$((${#PIDS[@]}-1))}")
sleep 0.5

# === arm (ii): fresh boot with the base symlink repointed to baseB ==========
log "arm (ii): fresh boot with base -> baseB (sentinel image), fresh upper"
ln -sfn "$R/baseB.img" "$R/base"
ln -sfn "$R/upperB.img" "$R/upper"
start_fc "$R/fc3.sock"
boot_cfg "$R/fc3.sock"
fcapi "$R/fc3.sock" PUT /actions '{"action_type": "InstanceStart"}'
wait_grep "$R/guest.log" P24B_READY 300
grep -q P24B_SENTINEL_OK "$R/guest.log" \
  && log "arm (ii): sentinel present — the repointed base is served" \
  || { echo "arm (ii): sentinel MISSING — rebinding failed" >&2; exit 1; }

echo
echo "P24B_VERDICT: PASS (restore consistency + generation rebinding; create ${CREATE_MS} ms, load ${LOAD_MS} ms)"
