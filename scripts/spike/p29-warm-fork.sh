#!/usr/bin/env bash
# p29 — CROSS-HOST WARM FORK spike (Phase 29): a "child" host holding only
# fetched artifacts restores a parent VM's checkpoint — RAM + filesystem —
# and the resumed guest proves BOTH continuities. Single-host proxy: the
# fetch is a byte copy (transport is not under test), but the child's
# daemon/serve/FC are fully independent processes on the copied state.
#
# The state triple per checkpoint (Phase 25/26): CAS root R + the daemon's
# per-checkpoint upper copy uppers/upper-<R>.img + the memsnap manifest
# (whose page chunks and vmstate tail live IN the store's mem.pack — the
# whole claim is that the CAS-chunked memory crosses hosts). The fetch
# carries:
#   1. the parent store copy        (fs commits + mem chunks + manifest)
#   2. the birth image base-<root0>.img  — THE PHYSICAL-STABILITY RULE
#      (the Phase 26 record): the restored guest's page cache holds ext4
#      blocks of the base image IT WAS BORN WITH; vda must bind the
#      parent's ACTUAL birth image file, never a child rebuild.
#   3. the checkpoint's upper copy  uppers/upper-<R1>.img (vdb content
#      as-of-checkpoint, bound on the child through a fresh sparse copy).
#   4. the FC vmstate — NOT fetched as a file: its bytes ride the store's
#      mtail record (item 1), and the child regenerates snap.vmstate from
#      its own store via `memsnap extract-tail` (Phase 29 rider). The
#      checkpoint state is now pure-CAS end to end.
#
# PARENT arm (standalone, probe-initrd, no harness): mini block-prepare
# (p28 shape) → boot on base.ext4/upper.img with the block-overlay probe
# initrd → guest writes an fs marker into the overlay + arms a python RAM
# marker (64 MiB buffer, runtime-generated 4 MiB payload, token+sha256
# derived FROM the buffer at query time) → P29_PARENT_READY → pause →
# checkpoint verb (R1) → FC snapshot/create Full → memsnap split
# --firecracker --fs-root R1 → manifest hex. Parent FC + daemon killed.
#
# CHILD arm (the thing under test): fetch (timed, du'd) → offline
# store_dump head assert == R1 → child binds base.ext4 -> the FETCHED
# birth image and upper.img -> a fresh sparse copy of the fetched
# upper-<R1>.img → memsnap serve --firecracker on the copied store →
# child nydusd (AGENTVFS_MEMSERVE_SOCK registration, the rollback shape)
# → fresh FC whose FIRST config call is snapshot/load (uffd backend,
# resume_vm false) → PATCH Resumed → host writes Q to the serial fifo →
# the resumed guest's pre-checkpoint read loop answers: RAM token+sha
# from the restored process memory, the fs marker through the fetched
# upper (post drop_caches), and the same marker through the reconnected
# virtiofs control plane on the copied store at R1.
#
# Cross-host path mechanics (verified in the vendored FC fork sources):
# the vmstate records the drive path strings and the fs socket path
# VERBATIM (VirtioBlockState.disk_path = config's path_on_host), and a
# relative path is opened against the restoring process's cwd
# (DiskProperties::new -> PathBuf::from). So the parent boots with
# RELATIVE drive paths (images/base.ext4, images/upper.img) and a relative
# fs socket (vhost.sock), cwd=$OUT/parent; the child FC runs cwd=$OUT/child
# and the same strings re-resolve to the child's fetched artifacts. This is
# the in-run fork's symlink-repoint idiom (adapters_fc.py::_fork) lifted to
# per-host directories.
#
# PASS bar: child's RAM token + sha256 match the parent's arm-time prints,
# and the fs marker matches through both the overlay (fetched upper) and
# the control plane (copied store at R1).
#
# Usage: OUT=<dir> bash scripts/spike/p29-warm-fork.sh
# Host must be otherwise idle; no leftover firecracker/nydusd/memsnap.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p29-warm-fork}"
FIX=/mnt/disk/agentstate/fc-fixture
IID=fsdig8__pytest-5631
NYDUSD=$ROOT/target/release/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
MEMSNAP=$ROOT/target/debug/memsnap
STORE_DUMP=$ROOT/target/debug/store_dump

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null || pgrep -x memsnap >/dev/null; then
  echo "leftover firecracker/nydusd/memsnap processes — kill them first" >&2; exit 1
fi
for b in "$NYDUSD" "$FC" "$MEMSNAP" "$STORE_DUMP"; do [ -x "$b" ] || { echo "missing $b" >&2; exit 1; }; done
[ -r /dev/userfaultfd ] && [ -w /dev/userfaultfd ] || { echo "/dev/userfaultfd not accessible" >&2; exit 1; }

rm -rf "$OUT"; mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
SUM="$OUT/summary.txt"; : > "$SUM"
P=$OUT/parent; CH=$OUT/child
mkdir -p "$P/images/uppers" "$CH/images/uppers"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*" | tee -a "$SUM"; }
now_ns() { date +%s%N; }
kill_pop() { # kill the newest tracked pid, wait for it (SIGKILL fallback), pop
  local pid=${PIDS[-1]} i
  kill "$pid" 2>/dev/null || true
  for i in $(seq 50); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
  kill -9 "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  PIDS=("${PIDS[@]:0:$((${#PIDS[@]}-1))}")
}

FS_TOKEN="p29-fs-marker-4f8c1e9d"   # fixed; injected into the probe init

# ---------------------------------------------------------------- helpers
api() { # <sock> <method> <path> [json] — prints the response body
  curl -sS --unix-socket "$1" -X "$2" \
    ${4:+-H 'Content-Type: application/json' -d "$4"} "http://localhost$3"
}
fcapi() { # <sock> <method> <path> [json]
  local code
  code=$(curl -sS --unix-socket "$1" -X "$2" -H 'Content-Type: application/json' \
           ${4:+--data-raw "$4"} -o /dev/null -w '%{http_code}' "http://localhost$3")
  [[ $code == 2* ]] || { echo "fc $2 $3 -> $code" >&2; exit 1; }
}
start_fc() { # <dir> <idtag> — cwd=<dir> (the vmstate's relative paths resolve there)
  local d=$1 tag=$2
  rm -f "$d/fc.sock" "$d/fifo"; : > "$d/guest.log"; : > "$d/fc.log"
  mkfifo "$d/fifo"; exec {FCFD}<>"$d/fifo"
  ( cd "$d" && exec "$FC" --api-sock fc.sock --id "$tag-$$" ) <&"$FCFD" > "$d/guest.log" 2> "$d/fc.log" &
  PIDS+=($!)
  for _ in $(seq 100); do [[ -S $d/fc.sock ]] && break; sleep 0.1; done
  [[ -S $d/fc.sock ]] || { tail -n 20 "$d/fc.log" >&2; echo "FC socket never appeared ($tag)" >&2; exit 1; }
}
wait_grep() { # <log> <pattern> <timeout-s>
  local t0=$SECONDS
  until grep -q "$2" "$1" 2>/dev/null; do
    (( SECONDS - t0 > $3 )) && { tail -n 40 "$1" >&2; echo "timeout waiting for $2" >&2; exit 1; }
    grep -q 'ASRUN_FATAL' "$1" && { tail -n 40 "$1" >&2; echo "fatal in guest" >&2; exit 1; }
    sleep 1
  done
}
jget() { python3 -c "import json,sys; print(json.load(sys.stdin).get('$1',''))"; }

# ===========================================================================
# PARENT arm
# ===========================================================================
log "== parent: mini block-prepare (cfg, daemon, upper, root0, birth image)"
python3 - "$P" "$FIX/$IID" <<'PYEOF'
import json, sys
out, fix = sys.argv[1], sys.argv[2]
cfg = {
    "version": 2,
    "backend": {"type": "localfs", "localfs": {"dir": fix + "/blobs"}},
    "cache": {"type": "blobcache", "compressed": False, "validate": False,
              "filecache": {"work_dir": out + "/cache"}},
    "rafs": {"mode": "direct", "validate": False, "enable_xattr": True},
    "agentvfs": {"store": out + "/store", "branch": "main", "dax": False,
                 "dax_prefixes": ["/opt/miniconda3", "/usr"],
                 "dax_exclude_prefixes": ["/opt/miniconda3/conda-meta"],
                 "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0,
                 "block": {"images_dir": out + "/images", "upper_mb": 512}},
}
open(out + "/cfg.json", "w").write(json.dumps(cfg))
PYEOF
"$NYDUSD" virtiofs --sock "$P/vhost.sock" --rlimit-nofile 0 \
  --apisock "$P/api.sock" --log-file "$P/nydusd.log" \
  --config "$P/cfg.json" --bootstrap "$FIX/$IID/boot.rafs" &
PIDS+=($!)
for _ in $(seq 150); do [ -S "$P/api.sock" ] && break; sleep 0.2; done
[ -S "$P/api.sock" ] || { tail -n 30 "$P/nydusd.log" >&2; echo "parent nydusd never came up" >&2; exit 1; }

truncate -s 512M "$P/images/uppers/upper-fresh-0.img"
mke2fs -q -t ext4 -F "$P/images/uppers/upper-fresh-0.img" > /dev/null
printf 'mkdir /upper\nmkdir /work\n' > "$P/mk.cmds"
debugfs -w -f "$P/mk.cmds" "$P/images/uppers/upper-fresh-0.img" > /dev/null 2>&1
rm -f "$P/mk.cmds"
ln -sfn "uppers/upper-fresh-0.img" "$P/images/upper.img"
ROOT0=$(api "$P/api.sock" POST /api/v2/agentvfs/checkpoint | jget root)
[ -n "$ROOT0" ] || { echo "root0 checkpoint failed" >&2; exit 1; }
rep=$(api "$P/api.sock" POST /api/v2/agentvfs/block/ensure_image "{\"root\": \"$ROOT0\", \"fresh_upper\": false}")
IMG=$(echo "$rep" | jget image)
[ -f "$IMG" ] || { echo "ensure_image failed: $rep" >&2; exit 1; }
BIRTH=$(basename "$IMG")   # base-<root0>.img — the lineage's birth image
ln -sfn "$BIRTH" "$P/images/base.ext4"
log "parent: root0=$ROOT0 birth=$BIRTH ensure_wall_ms=$(echo "$rep" | jget wall_ms)"

# --- probe initrd: stock block-overlay mount block verbatim + p29 guest ---
PROBE=$OUT/irfs-p29
rm -rf "$PROBE"; cp -a "$FIX/irfs-block-overlay" "$PROBE"
cat > "$PROBE/init" <<'EOF'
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
# side mount: the virtio-fs control plane, READ-ONLY.
mkdir -p /newroot/mnt/agentvfs
mount -t virtiofs -o ro agentvfs /newroot/mnt/agentvfs || echo "ASRUN_FATAL: side virtiofs mount failed"
# /dev rides into the guest as real devtmpfs.
mkdir -p /newroot/dev
mount -o move /dev /newroot/dev || echo "ASRUN_FATAL: mount -o move /dev failed"
[ -c /newroot/dev/null ] || echo "ASRUN_FATAL: /newroot/dev/null not a char device post-move"

# --- p29 probe: fs marker + RAM marker, then a console read loop ---------
# The RAM marker is a python3 process (the fsdig8 rootfs's miniconda) holding
# a 64 MiB buffer with a runtime-generated 4 MiB random payload. The token
# and sha256 are derived FROM the buffer bytes at print time — never written
# to any file — so the child-side proof can only come from restored RAM.
mkdir -p /newroot/tmp
cat > /newroot/tmp/p29mark.py <<'PYEOF'
import os, signal, hashlib
W = 64 * 1024 * 1024
OFF = 32 * 1024 * 1024
PLEN = 4 * 1024 * 1024
buf = bytearray(W)
buf[OFF:OFF + PLEN] = os.urandom(PLEN)
def proof():
    p = bytes(buf[OFF:OFF + PLEN])
    return "p29ram-" + p[:8].hex(), hashlib.sha256(p).hexdigest()
tok, sha = proof()
def on_usr1(sig, frm):
    t2, s2 = proof()
    with open("/dev/console", "w") as c:
        c.write("P29_RAM_PROOF token=%s sha=%s buflen=%d\n" % (t2, s2, len(buf)))
        c.flush()
signal.signal(signal.SIGUSR1, on_usr1)
print("P29_RAM_TOKEN %s" % tok, flush=True)
print("P29_RAM_SHA %s" % sha, flush=True)
with open("/tmp/p29-rammarker.pid", "w") as f:
    f.write(str(os.getpid()))
print("P29_RAM_MARKER_ARMED", flush=True)
signal.pause()
PYEOF
chroot /newroot /bin/bash -s <<'GUEST'
mount -t proc proc /proc 2>/dev/null || true
echo "__FS_TOKEN__" > /testbed/p29-marker
sync
echo "P29_FS_WRITTEN $(cat /testbed/p29-marker)"
/opt/miniconda3/bin/python3 /tmp/p29mark.py &
i=0; while [ ! -s /tmp/p29-rammarker.pid ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done
[ -s /tmp/p29-rammarker.pid ] || echo "ASRUN_FATAL: ram marker never armed"
echo P29_PARENT_READY
# post-restore check channel: the host writes single letters to the serial fifo
while true; do
  read -r cmd < /dev/console || continue
  case "$cmd" in
    Q)
      kill -USR1 "$(cat /tmp/p29-rammarker.pid)" 2>/dev/null || echo "ASRUN_FATAL: ram marker process dead"
      sleep 2
      sync
      echo 3 > /proc/sys/vm/drop_caches   # force re-reads through the fetched artifacts
      echo "P29_CHILD_FS $(cat /testbed/p29-marker)"
      cas=$(timeout 20 cat /mnt/agentvfs/testbed/p29-marker 2>/dev/null || echo CAS_READ_FAILED)
      echo "P29_CHILD_CAS $cas"
      echo "p29 post-restore write" > /testbed/p29-m2
      sync
      echo "P29_CHILD_M2 $(cat /testbed/p29-m2)"
      echo P29_CHILD_CHECK_DONE
      ;;
  esac
done
GUEST
EOF
sed -i "s/__FS_TOKEN__/$FS_TOKEN/" "$PROBE/init"
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p29.cpio.gz"

# --- parent boot -----------------------------------------------------------
# RELATIVE drive/socket paths: recorded verbatim in the vmstate, re-resolved
# against the restoring FC's cwd — that is the cross-host rebinding hook.
log "== parent: booting the probe guest"
start_fc "$P" "p29-parent"
fcapi "$P/fc.sock" PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
fcapi "$P/fc.sock" PUT /boot-source "{
  \"kernel_image_path\": \"$FIX/vmlinuz-dax\",
  \"initrd_path\": \"$OUT/irfs-p29.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
}"
fcapi "$P/fc.sock" PUT /fs/agentvfs '{"fs_id": "agentvfs", "socket": "vhost.sock", "tag": "agentvfs"}'
fcapi "$P/fc.sock" PUT /drives/vda '{"drive_id": "vda", "path_on_host": "images/base.ext4", "is_root_device": false, "is_read_only": true}'
fcapi "$P/fc.sock" PUT /drives/vdb '{"drive_id": "vdb", "path_on_host": "images/upper.img", "is_root_device": false, "is_read_only": false}'
tb=$(now_ns)
fcapi "$P/fc.sock" PUT /actions '{"action_type": "InstanceStart"}'
wait_grep "$P/guest.log" P29_PARENT_READY 300
wait_grep "$P/guest.log" P29_RAM_MARKER_ARMED 30
log "parent: boot-to-ready wall_s=$(( ( $(now_ns) - tb ) / 1000000000 ))"
RAMTOK=$(tr -d '\r' < "$P/guest.log" | sed -n 's/^P29_RAM_TOKEN //p' | tail -1)
RAMSHA=$(tr -d '\r' < "$P/guest.log" | sed -n 's/^P29_RAM_SHA //p' | tail -1)
[ -n "$RAMTOK" ] && [ -n "$RAMSHA" ] || { echo "ram token/sha missing from parent console" >&2; exit 1; }
grep -q "P29_FS_WRITTEN $FS_TOKEN" "$P/guest.log" || { echo "fs marker write missing" >&2; exit 1; }
log "parent: RAMTOK=$RAMTOK RAMSHA=${RAMSHA:0:16}… FS=$FS_TOKEN"

# sync check: the marker is in the live upper (the harvest's source)
grep -q "$FS_TOKEN" <<<"$(debugfs -R 'cat /upper/testbed/p29-marker' "$P/images/upper.img" 2>/dev/null)" \
  && log "parent: sync check ok (marker in the upper image)" || { echo "marker NOT in the upper image" >&2; exit 1; }

# --- the checkpoint: pause, harvest+commit (R1), Full snapshot, split -----
log "== parent: pause -> checkpoint verb -> snapshot/create Full -> memsnap split"
fcapi "$P/fc.sock" PATCH /vm '{"state": "Paused"}'
t0=$(now_ns)
rep=$(api "$P/api.sock" POST /api/v2/agentvfs/checkpoint)
t1=$(now_ns)
R1=$(echo "$rep" | jget root)
[ -n "$R1" ] || { echo "checkpoint verb failed: $rep" >&2; exit 1; }
echo "$rep" | python3 -c "
import json, sys
h = json.load(sys.stdin).get('harvest') or {}
print(f'parent: R1 harvest dirs={h.get(\"dirs\")} files={h.get(\"files\")} whiteouts={h.get(\"whiteouts\")} verb_wall_ms={h.get(\"wall_ms\")}')" | tee -a "$SUM"
[ -f "$P/images/uppers/upper-$R1.img" ] || { echo "triple upper leg missing: upper-$R1.img" >&2; exit 1; }
log "parent: R1=$R1 verb_wall_ms=$(( (t1 - t0) / 1000000 )) (client) upper=uppers/upper-$R1.img"

t0=$(now_ns)
fcapi "$P/fc.sock" PUT /snapshot/create "{
  \"snapshot_path\": \"$P/snap.vmstate\",
  \"mem_file_path\": \"$P/snap.mem\",
  \"snapshot_type\": \"Full\"
}"
t1=$(now_ns)
CREATE_MS=$(( (t1 - t0) / 1000000 ))
[[ -s $P/snap.vmstate && -s $P/snap.mem ]] || { echo "snapshot files missing" >&2; exit 1; }
HEAD=$("$STORE_DUMP" "$P/store" --list | sed -n '1s/^branch=main root=//p')
[ "$HEAD" = "$R1" ] || { echo "store head $HEAD != verb root $R1" >&2; exit 1; }
MEM_BYTES=$(stat -c %s "$P/snap.mem")

t0=$(now_ns)
MANIFEST=$("$MEMSNAP" split --firecracker \
  --mem-file "$P/snap.mem" --vmstate "$P/snap.vmstate" \
  --store "$P/store" --fs-root "$R1")
t1=$(now_ns)
SPLIT_MS=$(( (t1 - t0) / 1000000 ))
[ -n "$MANIFEST" ] || { echo "split produced no manifest" >&2; exit 1; }
log "parent: create ${CREATE_MS} ms, split ${SPLIT_MS} ms, mem_file $MEM_BYTES B, manifest=$MANIFEST"
du -sb "$P/store" | sed 's/^/parent store post-split: /' | tee -a "$SUM"
du -sb "$P/images/$BIRTH" "$P/images/uppers/upper-$R1.img" | sed 's/^/parent artifact: /' | tee -a "$SUM"
rm -f "$P/snap.mem"   # opt 3: the raw RAM is redundant once chunked into CAS

# the child must be fully independent: both parent processes die here (the
# store on disk is quiescent — the verb's commit and the split's commit both
# fsynced)
kill_pop   # parent FC
kill_pop   # parent nydusd
log "== parent down; the state triple: R1=$R1 upper-$R1.img manifest=$MANIFEST"

# ===========================================================================
# CHILD arm (the thing under test)
# ===========================================================================
log "== child: fetch (store + birth image + checkpoint upper); vmstate extracted from the store"
t0=$(now_ns)
mkdir -p "$CH/store"
cp -a --reflink=auto "$P/store/." "$CH/store/"
t1=$(now_ns)
FETCH_STORE_MS=$(( (t1 - t0) / 1000000 ))
t0=$(now_ns)
cp --sparse=always "$P/images/$BIRTH" "$CH/images/$BIRTH"
t1=$(now_ns)
FETCH_BIRTH_MS=$(( (t1 - t0) / 1000000 ))
t0=$(now_ns)
cp --sparse=always "$P/images/uppers/upper-$R1.img" "$CH/images/uppers/upper-$R1.img"
# pure-CAS vmstate: regenerate from the CHILD's fetched store (the split's
# mtail record), never copied as a file; cmp against the parent's original
# (still present — the blackout lands below) proves the extraction.
"$MEMSNAP" extract-tail "$MANIFEST" "$CH/store" "$CH/snap.vmstate" >"$CH/extract.log" 2>&1 \
  || { cat "$CH/extract.log" >&2; echo "extract-tail failed" >&2; exit 1; }
cmp "$P/snap.vmstate" "$CH/snap.vmstate" || { echo "extracted vmstate differs from the parent's" >&2; exit 1; }
t1=$(now_ns)
FETCH_UPPER_MS=$(( (t1 - t0) / 1000000 ))
{
  echo "child fetch store:     wall_ms=$FETCH_STORE_MS bytes=$(du -sb "$CH/store" | cut -f1)"
  du -sb "$CH/store"/* 2>/dev/null | sed 's/^/child fetch   /'
  echo "child fetch birth:     wall_ms=$FETCH_BIRTH_MS bytes=$(du -sb "$CH/images/$BIRTH" | cut -f1) apparent=$(du -sb --apparent-size "$CH/images/$BIRTH" | cut -f1) ($BIRTH)"
  echo "child fetch upper+vms: wall_ms=$FETCH_UPPER_MS upper_bytes=$(du -sb "$CH/images/uppers/upper-$R1.img" | cut -f1) upper_apparent=$(du -sb --apparent-size "$CH/images/uppers/upper-$R1.img" | cut -f1) vmstate_bytes=$(stat -c %s "$CH/snap.vmstate")"
} | tee -a "$SUM"

# blackout (the single-host proxy's honesty guard): with the fetch complete,
# the parent's store and images are renamed away — any residual absolute-path
# dependency of the restore stack on the PARENT's files would now fail loudly
# instead of silently reading across. The child must be self-sufficient.
mv "$P/store" "$P/store.dead"
mv "$P/images" "$P/images.dead"
log "child: parent artifacts blacked out (store.dead, images.dead)"

# offline oracle: the copied store heads at R1
CHEAD=$("$STORE_DUMP" "$CH/store" --list | sed -n '1s/^branch=main root=//p')
[ "$CHEAD" = "$R1" ] && log "child: copied store head == R1" || { echo "child store head $CHEAD != R1 $R1" >&2; exit 1; }

# child daemon config on the copied store
python3 - "$CH" "$FIX/$IID" <<'PYEOF'
import json, sys
out, fix = sys.argv[1], sys.argv[2]
cfg = {
    "version": 2,
    "backend": {"type": "localfs", "localfs": {"dir": fix + "/blobs"}},
    "cache": {"type": "blobcache", "compressed": False, "validate": False,
              "filecache": {"work_dir": out + "/cache"}},
    "rafs": {"mode": "direct", "validate": False, "enable_xattr": True},
    "agentvfs": {"store": out + "/store", "branch": "main", "dax": False,
                 "dax_prefixes": ["/opt/miniconda3", "/usr"],
                 "dax_exclude_prefixes": ["/opt/miniconda3/conda-meta"],
                 "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0,
                 "block": {"images_dir": out + "/images", "upper_mb": 512}},
}
open(out + "/cfg.json", "w").write(json.dumps(cfg))
PYEOF

# bind the fetched artifacts: vda = the FETCHED birth image (the physical-
# stability rule — never a rebuild); vdb = a fresh sparse copy of the fetched
# checkpoint upper (the triple's artifact stays immutable)
ln -sfn "$BIRTH" "$CH/images/base.ext4"
cp --sparse=always "$CH/images/uppers/upper-$R1.img" "$CH/images/uppers/upper-live-1.img"
ln -sfn "uppers/upper-live-1.img" "$CH/images/upper.img"

# the restore stack, in the adapter's rollback order: serve -> daemon -> FC
t0=$(now_ns)
"$MEMSNAP" serve --firecracker --manifest "$MANIFEST" --store "$CH/store" \
  --sock "$CH/serve.sock" --backend-sock "$CH/serve-backend.sock" \
  > "$CH/serve.log" 2>&1 &
PIDS+=($!)
for _ in $(seq 300); do [ -S "$CH/serve.sock" ] && [ -S "$CH/serve-backend.sock" ] && break; sleep 0.1; done
[ -S "$CH/serve.sock" ] || { tail -n 30 "$CH/serve.log" >&2; echo "memsnap serve never came up" >&2; exit 1; }
t1=$(now_ns)
SERVE_MS=$(( (t1 - t0) / 1000000 ))

AGENTVFS_MEMSERVE_SOCK="$CH/serve-backend.sock" \
  "$NYDUSD" virtiofs --sock "$CH/vhost.sock" --rlimit-nofile 0 \
  --apisock "$CH/api.sock" --log-file "$CH/nydusd.log" \
  --config "$CH/cfg.json" --bootstrap "$FIX/$IID/boot.rafs" &
PIDS+=($!)
for _ in $(seq 150); do [ -S "$CH/api.sock" ] && [ -S "$CH/vhost.sock" ] && break; sleep 0.2; done
[ -S "$CH/vhost.sock" ] || { tail -n 30 "$CH/nydusd.log" >&2; echo "child nydusd never came up" >&2; exit 1; }
log "child: serve up in ${SERVE_MS} ms, daemon up (store head R1, memserve-registered)"

log "== child: fresh FC, snapshot/load (uffd) as the FIRST config call"
start_fc "$CH" "p29-child"
t0=$(now_ns)
code=$(curl -sS --unix-socket "$CH/fc.sock" -X PUT -H 'Content-Type: application/json' \
  --data-raw "{
    \"snapshot_path\": \"$CH/snap.vmstate\",
    \"mem_backend\": {\"backend_path\": \"$CH/serve.sock\", \"backend_type\": \"Uffd\"},
    \"resume_vm\": false
  }" -o "$CH/load.resp" -w '%{http_code}' "http://localhost/snapshot/load")
t1=$(now_ns)
LOAD_MS=$(( (t1 - t0) / 1000000 ))
[[ $code == 2* ]] || { echo "snapshot/load -> $code: $(cat "$CH/load.resp")" >&2; exit 1; }
log "child: snapshot/load ${LOAD_MS} ms"

t0=$(now_ns)
fcapi "$CH/fc.sock" PATCH /vm '{"state": "Resumed"}'
echo Q > "$CH/fifo"
wait_grep "$CH/guest.log" P29_CHILD_CHECK_DONE 120
t1=$(now_ns)
RESUME_CHECK_MS=$(( (t1 - t0) / 1000000 ))
log "child: resume+check ${RESUME_CHECK_MS} ms"

# --- the oracle -------------------------------------------------------------
CTOK=$(tr -d '\r' < "$CH/guest.log" | sed -n 's/^P29_RAM_PROOF .*token=\([^ ]*\).*/\1/p' | tail -1)
CSHA=$(tr -d '\r' < "$CH/guest.log" | sed -n 's/^P29_RAM_PROOF .*sha=\([^ ]*\).*/\1/p' | tail -1)
CFS=$(tr -d '\r' < "$CH/guest.log" | sed -n 's/^P29_CHILD_FS //p' | tail -1)
CCAS=$(tr -d '\r' < "$CH/guest.log" | sed -n 's/^P29_CHILD_CAS //p' | tail -1)
CM2=$(tr -d '\r' < "$CH/guest.log" | sed -n 's/^P29_CHILD_M2 //p' | tail -1)
{
  echo "oracle: parent RAMTOK=$RAMTOK"
  echo "oracle: child  CTOK=$CTOK"
  echo "oracle: parent RAMSHA=$RAMSHA"
  echo "oracle: child  CSHA=$CSHA"
  echo "oracle: fs  child='$CFS' want='$FS_TOKEN'"
  echo "oracle: cas child='$CCAS' want='$FS_TOKEN'"
  echo "oracle: m2  child='$CM2'"
} | tee -a "$SUM"
ok=1
[ "$CTOK" = "$RAMTOK" ] || { echo "RAM TOKEN MISMATCH" | tee -a "$SUM"; ok=0; }
[ "$CSHA" = "$RAMSHA" ] || { echo "RAM SHA MISMATCH" | tee -a "$SUM"; ok=0; }
[ "$CFS" = "$FS_TOKEN" ] || { echo "FS MARKER MISMATCH" | tee -a "$SUM"; ok=0; }
[ "$CCAS" = "$FS_TOKEN" ] || { echo "CAS CONTROL-PLANE MISMATCH" | tee -a "$SUM"; ok=0; }
[ "$CM2" = "p29 post-restore write" ] || { echo "POST-RESTORE WRITE FAILED" | tee -a "$SUM"; ok=0; }

# the serve's fill stats (RAM that actually crossed from the copied store):
# kill the VMM + daemon, then let the serve print SERVED and exit
kill_pop   # child FC
kill_pop   # child nydusd
for _ in $(seq 100); do grep -q '^SERVED' "$CH/serve.log" 2>/dev/null && break; sleep 0.1; done
grep -E '^(SERVED|memsnap serve)' "$CH/serve.log" | tail -5 | tee -a "$SUM" || true

echo | tee -a "$SUM"
if [ "$ok" = 1 ]; then
  echo "P29_VERDICT: PASS (warm fork crossed hosts: RAM token+sha and fs marker continuous on the child)" | tee -a "$SUM"
  {
    echo "p29 walls: fetch_store=${FETCH_STORE_MS}ms fetch_birth=${FETCH_BIRTH_MS}ms fetch_upper+vms=${FETCH_UPPER_MS}ms serve_up=${SERVE_MS}ms load=${LOAD_MS}ms resume+check=${RESUME_CHECK_MS}ms"
    echo "p29 parent: create=${CREATE_MS}ms split=${SPLIT_MS}ms mem_file=${MEM_BYTES}B"
    echo "p29 note: the fs-only cold alternative (fresh mint image@R + fresh boot) is gate25's 6.7 s mint; this warm fork skips the mint AND the boot"
  } | tee -a "$SUM"
else
  echo "P29_VERDICT: FAIL" | tee -a "$SUM"
  exit 1
fi
