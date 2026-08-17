#!/usr/bin/env bash
# p26 diagnostic: guest write+fsync -> FC pause -> host upper copy visibility.
# The gate24 tree oracle found the block arm's committed probe.bin one
# checkpoint behind the fs arm's; this spike isolates the write-visibility
# boundary without the harness: boot the overlay shape, write+fsync a file
# in the guest, pause, copy the upper host-side, and compare what the copy
# holds vs what the guest fsync'd.
#
# VERDICT (2026-08-17, guest kernel 6.17.0-35, overlayfs over ext4 on
# virtio-blk, vendored FC fork, Sync engine): create+fsync LANDS; in-place
# overwrite+fsync does NOT reliably land by the pause (the paused copy held
# the pre-overwrite content); a guest sync ALWAYS lands. The block arm's
# checkpoints are therefore sync-points: replay_driver.py runs os.sync()
# before checkpoint/fork verbs when the cmdline carries asblocksync=1
# (Phase 26; gate24 oracles go clean with it).
#
# Usage: OUT=<dir> bash scripts/spike/p26-upper-visibility.sh
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
FIX=/mnt/disk/agentstate/fc-fixture
OUT="${OUT:-/mnt/disk/agentstate/p26-vis}"
R=$OUT/run
rm -rf "$OUT"; mkdir -p "$R"
FC="$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker"
PIDS=()
trap 'kill ${PIDS[@]} 2>/dev/null || true' EXIT

# initrd: the p24b shape + a python fsync writer
SPIKE=$OUT/irfs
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
mount -t devtmpfs devtmpfs /dev
insmod /lib/modules/overlay.ko
i=0; while [ $i -lt 200 ]; do
  [ "$(ls /sys/class/block/ 2>/dev/null | grep -c '^vd')" -ge 2 ] && break
  sleep 0.1; i=$((i+1))
done
BASE=; UPPER=
for d in /sys/class/block/vd*; do
  s=$(cat "$d/size"); n=${d##*/}
  if [ "$s" -gt 5000000 ]; then BASE=/dev/$n; else UPPER=/dev/$n; fi
done
mkdir -p /lower /upper /newroot
mount -t ext4 -o ro "$BASE" /lower
mount -t ext4 -o rw "$UPPER" /upper
mkdir -p /upper/upper /upper/work
mount -t overlay overlay -o lowerdir=/lower,upperdir=/upper/upper,workdir=/upper/work /newroot
mkdir -p /newroot/dev; mount -o move /dev /newroot/dev
chroot /newroot /bin/bash -s <<'GUEST'
python3 - <<'PYEOF'
import os, sys
fd = os.open("/testbed/p26vis-fsync.txt", os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o644)
os.write(fd, b"FSYNC_CONTENT_C1")
os.fsync(fd)
os.close(fd)
print("P26V_FSYNC_WRITTEN", flush=True)
fd = os.open("/testbed/p26vis-sync.txt", os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o644)
os.write(fd, b"SYNC_CONTENT_C1")
os.close(fd)
os.sync()
print("P26V_SYNC_WRITTEN", flush=True)
PYEOF
echo P26V_READY
while true; do
  read -r cmd < /dev/console || continue
  if [ "$cmd" = W ]; then
    python3 - <<'PYEOF'
import os
# (a) the in-place overwrite of the existing upper file (the dig pattern)
fd = os.open("/testbed/p26vis-fsync.txt", os.O_WRONLY | os.O_TRUNC, 0o644)
os.write(fd, b"FSYNC_CONTENT_C2")
os.fsync(fd)
os.close(fd)
# (b) control: a fresh create in the same dir
fd = os.open("/testbed/p26vis-phase2.txt", os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o644)
os.write(fd, b"P2_CREATED")
os.fsync(fd)
os.close(fd)
# (c) bypass the overlay entirely: vdb dual-mounted at /mnt2
os.makedirs("/mnt2", exist_ok=True)
import subprocess
subprocess.run(["mount", "-t", "ext4", "-o", "rw", "/dev/vdb", "/mnt2"], check=True)
fd = os.open("/mnt2/upper/testbed/p26vis-direct.txt", os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o644)
os.write(fd, b"DIRECT_VDB_C2")
os.fsync(fd)
os.close(fd)
subprocess.run(["sync"], check=True)
# what the guest sees reading the overwritten file back:
with open("/testbed/p26vis-fsync.txt", "rb") as f:
    print("P26V_GUEST_READBACK", f.read(), flush=True)
print("P26V_W2_WRITTEN", flush=True)
PYEOF
  fi
  if [ "$cmd" = V ]; then
    python3 - <<'PYEOF'
import os, time
fd = os.open("/testbed/p26vis-fsync.txt", os.O_WRONLY | os.O_TRUNC, 0o644)
os.write(fd, b"FSYNC_CONTENT_C3")
os.fsync(fd)
os.close(fd)
time.sleep(0.5)
print("P26V_W3_WRITTEN", flush=True)
PYEOF
  fi
done
GUEST
EOF
chmod +x "$SPIKE/init"
( cd "$SPIKE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs.cpio.gz"

# images: the fixture's rootfs as base + a fresh upper
cp --sparse=always "$FIX/fsdig8__pytest-5631/rootfs.ext4" "$R/base.ext4"
truncate -s 512M "$R/upper.img"
mke2fs -q -t ext4 -F "$R/upper.img"
printf 'mkdir /upper\nmkdir /work\n' > "$R/mk.cmds"
debugfs -w -f "$R/mk.cmds" "$R/upper.img" > /dev/null 2>&1

mkfifo "$R/fifo"; exec {FCFD}<>"$R/fifo"
( cd "$R" && exec "$FC" --api-sock fc.sock --id "p26v-$$" ) <&"$FCFD" > "$R/guest.log" 2> "$R/fc.log" &
PIDS+=($!)
for _ in $(seq 100); do [[ -S $R/fc.sock ]] && break; sleep 0.1; done
fcapi() { curl -sS --unix-socket "$R/fc.sock" -X "$1" -H 'Content-Type: application/json' ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2"; }
[ "$(fcapi PUT /machine-config '{"vcpu_count":1,"mem_size_mib":2048}')" = 204 ]
[ "$(fcapi PUT /boot-source "{\"kernel_image_path\": \"$FIX/vmlinuz\", \"initrd_path\": \"$OUT/irfs.cpio.gz\", \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"}")" = 204 ]
[ "$(fcapi PUT /drives/base "{\"drive_id\": \"base\", \"path_on_host\": \"$R/base.ext4\", \"is_root_device\": false, \"is_read_only\": true}")" = 204 ]
[ "$(fcapi PUT /drives/upper "{\"drive_id\": \"upper\", \"path_on_host\": \"$R/upper.img\", \"is_root_device\": false, \"is_read_only\": false}")" = 204 ]
[ "$(fcapi PUT /actions '{"action_type":"InstanceStart"}')" = 204 ]

t0=$SECONDS
until grep -q P26V_READY "$R/guest.log"; do
  (( SECONDS - t0 > 120 )) && { tail -30 "$R/guest.log"; echo "boot timeout"; exit 1; }
  sleep 1
done
grep -q P26V_FSYNC_WRITTEN "$R/guest.log" || { echo "fsync write never ran"; exit 1; }
grep -q P26V_SYNC_WRITTEN "$R/guest.log" || { echo "sync write never ran"; exit 1; }

# pause and copy the upper (the exact checkpoint-verb order)
[ "$(fcapi PATCH /vm '{"state":"Paused"}')" = 204 ]
cp --sparse=always "$R/upper.img" "$R/upper-at-pause.img"

rm -f /tmp/p26v-fsync.txt /tmp/p26v-sync.txt
debugfs -R 'dump /upper/testbed/p26vis-fsync.txt /tmp/p26v-fsync.txt' "$R/upper-at-pause.img" > /dev/null 2>&1 || true
debugfs -R 'dump /upper/testbed/p26vis-sync.txt /tmp/p26v-sync.txt' "$R/upper-at-pause.img" > /dev/null 2>&1 || true
FSYNC_GOT=$(cat /tmp/p26v-fsync.txt 2>/dev/null || echo MISSING)
SYNC_GOT=$(cat /tmp/p26v-sync.txt 2>/dev/null || echo MISSING)
echo "phase1 fsync'd file in the paused copy: $FSYNC_GOT"
echo "phase1 sync'd file in the paused copy:  $SYNC_GOT"

# phase 2: resume, overwrite the file in place (fsync'd), pause again, and
# check the copy holds the NEW content (the dig's probe.bin pattern).
[ "$(fcapi PATCH /vm '{"state":"Resumed"}')" = 204 ]
echo W > "$R/fifo"
t0=$SECONDS
until grep -q P26V_W2_WRITTEN "$R/guest.log"; do
  (( SECONDS - t0 > 30 )) && { echo "phase2 write never ran"; exit 1; }
  sleep 0.2
done
[ "$(fcapi PATCH /vm '{"state":"Paused"}')" = 204 ]
cp --sparse=always "$R/upper.img" "$R/upper-at-pause2.img"
rm -f /tmp/p26v-fsync2.txt /tmp/p26v-p2.txt /tmp/p26v-direct.txt
debugfs -R 'dump /upper/testbed/p26vis-fsync.txt /tmp/p26v-fsync2.txt' "$R/upper-at-pause2.img" > /dev/null 2>&1 || true
debugfs -R 'dump /upper/testbed/p26vis-phase2.txt /tmp/p26v-p2.txt' "$R/upper-at-pause2.img" > /dev/null 2>&1 || true
debugfs -R 'dump /upper/testbed/p26vis-direct.txt /tmp/p26v-direct.txt' "$R/upper-at-pause2.img" > /dev/null 2>&1 || true
W2_GOT=$(cat /tmp/p26v-fsync2.txt 2>/dev/null || echo MISSING)
P2_GOT=$(cat /tmp/p26v-p2.txt 2>/dev/null || echo MISSING)
DIRECT_GOT=$(cat /tmp/p26v-direct.txt 2>/dev/null || echo MISSING)
echo "phase2 overwritten file in the second paused copy: $W2_GOT (want FSYNC_CONTENT_C2)"
echo "phase2 fresh-create control: $P2_GOT (want P2_CREATED)"
echo "phase2 direct-vdb (no overlay): $DIRECT_GOT (want DIRECT_VDB_C2)"
grep P26V_GUEST_READBACK "$R/guest.log" || echo "no guest readback line"

# phase 3: overwrite with ONLY fsync (no sync, no dual mount), small settle
# before the marker — the tightest isolation of fsync-on-overlay-overwrite.
[ "$(fcapi PATCH /vm '{"state":"Resumed"}')" = 204 ]
echo V > "$R/fifo"
t0=$SECONDS
until grep -q P26V_W3_WRITTEN "$R/guest.log"; do
  (( SECONDS - t0 > 30 )) && { echo "phase3 write never ran"; exit 1; }
  sleep 0.2
done
[ "$(fcapi PATCH /vm '{"state":"Paused"}')" = 204 ]
cp --sparse=always "$R/upper.img" "$R/upper-at-pause3.img"
rm -f /tmp/p26v-fsync3.txt
debugfs -R 'dump /upper/testbed/p26vis-fsync.txt /tmp/p26v-fsync3.txt' "$R/upper-at-pause3.img" > /dev/null 2>&1 || true
W3_GOT=$(cat /tmp/p26v-fsync3.txt 2>/dev/null || echo MISSING)
echo "phase3 fsync-only overwrite: $W3_GOT (want FSYNC_CONTENT_C3)"

# the verdict semantics: phases 1-2 must land (create + overwrite-with-sync
# visible); phase 3 documents the fsync-on-overwrite lag as EXPECTED
# (present-or-absent both recorded; the gate relies on the sync contract).
echo "phase3 note: fsync-only overwrite landed? '$W3_GOT' (FSYNC_CONTENT_C2 = the lag: phase-2 content; FSYNC_CONTENT_C3 = flushed)"
if [ "$FSYNC_GOT" = "FSYNC_CONTENT_C1" ] && [ "$SYNC_GOT" = "SYNC_CONTENT_C1" ] \
  && [ "$W2_GOT" = "FSYNC_CONTENT_C2" ] && [ "$P2_GOT" = "P2_CREATED" ]; then
  echo "P26V_VERDICT: PASS (create+fsync lands; overwrite lands with sync; fsync-only overwrite recorded as '$W3_GOT')"
  exit 0
fi
echo "P26V_VERDICT: FAIL (create/overwrite+sync must land — see phases above)"
exit 1
