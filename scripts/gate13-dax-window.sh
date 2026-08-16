#!/usr/bin/env bash
# gate13: virtio-fs DAX window spike (Phase 13).
#
# Proves the DAX path end to end on the Firecracker fork + vendored nydusd:
#   B1 boot+negotiation: guest mounts -o dax=inode and reads a base file;
#      the daemon logs SHMEM_MAP lines and the content matches the host
#      oracle.
#   B2 read-bypass: with the daemon SIGSTOPped, a re-read of an already
#      DAX-mapped file completes with correct content and issues NO new
#      SHMEM_MAP (the guest dmap is reused; no FUSE round trip happens).
#   B3 lifecycle: drop_caches evicts the inode -> REMOVEMAPPING lines; a
#      20x churn keeps the content oracle intact.
#   B4 write arm (Phase 21 writable DAX): an in-place non-extending write
#      to a DAX-marked base file SUCCEEDS in the guest (copy-up materializes
#      a scratch file; the window maps it RW), no "declined" line is logged,
#      and the post-write re-read matches the written oracle.
#   B5 restore: snapshot (state blob carries dax_mappings; the dirty scratch
#      is ingested + committed at capture) -> kill -> fresh daemon + FC ->
#      snapshot/load (File backend): the daemon re-establishes the window
#      mappings before resume ("re-established N DAX mappings") and the guest
#      reads the WRITTEN content from the re-mapped scratch window.
#
# No perf budgets here (spike); the A/B record lives in baselines-config.md.
# Exit 0 iff every check passes.

set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p13-gate}
FC=${FC:-$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker}
NYDUSD=${NYDUSD:-$ROOT/target/release/nydusd}
NYDUS_IMAGE=${NYDUS_IMAGE:-$ROOT/thirdparty/nydus/target/debug/nydus-image}
# Default to the async-removemapping patched kernel (virtiofs built in, see
# benchmarks/agent-state/kernel-dax/): the stock Ubuntu kernel deadlocks when
# a DAX inode is evicted inside the virtio-fs completion worker. G13_KERNEL
# overrides; the stock vmlinuz still passes B1/B2 for bring-up purposes.
if [[ -z ${G13_KERNEL:-} ]] && [[ -f /mnt/disk/agentstate/fc-fixture/vmlinuz-dax ]]; then
  FIXKERNEL=/mnt/disk/agentstate/fc-fixture/vmlinuz-dax
else
  FIXKERNEL=${G13_KERNEL:-/mnt/disk/agentstate/fc-fixture/vmlinuz}
fi
WINDOW_MIB=${G13_WINDOW_MIB:-512}

pass=0; fail=0; seen=""
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE13_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE13_FAIL $1${2:+ $2}"; }
summary() { echo "GATE13_SUMMARY pass=$pass fail=$fail checks:${seen}"; }
log() { printf '\n=== %s\n' "$*" >&2; }

PIDS=(); FDS=()
kill_pid() { local p=$1; kill -9 "$p" 2>/dev/null || true; for _ in $(seq 50); do kill -0 "$p" 2>/dev/null || break; sleep 0.1; done; }
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill_pid "$p"; done; for fd in "${FDS[@]:-}"; do eval "exec $fd>&-" 2>/dev/null || true; done; }
trap cleanup EXIT

wait_grep() { # <file> <pattern> <timeout-s>
  local f=$1 pat=$2 t=$3
  for _ in $(seq $((t * 10))); do
    grep -q "$pat" "$f" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}

RESP_CODE=""; RESP_BODY=""
fc_call() { # <sock> <METHOD> <path> [body]
  local sock=$1 m=$2 p=$3 body=${4:-}
  local out
  if [[ -n $body ]]; then
    out=$(curl -sS --unix-socket "$sock" -X "$m" -H 'Content-Type: application/json' \
      -w $'\n%{http_code}' --data-raw "$body" "http://localhost$p" 2>/dev/null)
  else
    out=$(curl -sS --unix-socket "$sock" -X "$m" \
      -w $'\n%{http_code}' "http://localhost$p" 2>/dev/null)
  fi
  RESP_CODE=${out##*$'\n'}; RESP_BODY=${out%$'\n'*}
}
fc_must() { fc_call "$@"; [[ $RESP_CODE == 2* ]] || { echo "FC API $2 $3 -> $RESP_CODE: $RESP_BODY" >&2; exit 1; }; }

mkdir -p "$OUT"; rm -rf "$OUT/run"; mkdir -p "$OUT/run"

# --- fixture: tiny rootfs + uncompressed RAFS pack ------------------------------
FIX=$OUT/fixture
if [[ ! -f $FIX/boot.rafs ]]; then
  log "gate13: building fixture"
  rm -rf "$FIX"; mkdir -p "$FIX/rootfs/etc" "$FIX/rootfs/bin" "$FIX/blobs"
  python3 - "$FIX/rootfs/big.bin" <<'PY'
import sys
with open(sys.argv[1], "wb") as f:
    f.write(bytes(i % 251 for i in range(3 * 1024 * 1024)))
PY
  echo "agentvfs g13 small" > "$FIX/rootfs/etc/issue"
  echo "never touched until the restore arm" > "$FIX/rootfs/etc/other.txt"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$FIX/boot.rafs" -D "$FIX/blobs" \
    --compressor none "$FIX/rootfs" >/dev/null
fi
HOST_BIG_SHA=$(sha256sum "$FIX/rootfs/big.bin" | awk '{print $1}')
# Phase 21 (writable DAX): the B4 write probe dd's 4 KiB of zeros over the
# first block of big.bin and it now SUCCEEDS — the expected post-write and
# post-restore oracle is the base content with its first page zeroed.
HOST_BIG_WRITTEN_SHA=$(python3 - "$FIX/rootfs/big.bin" <<'PY'
import hashlib, sys
data = bytearray(open(sys.argv[1], 'rb').read())
data[:4096] = b'\0' * 4096
print(hashlib.sha256(bytes(data)).hexdigest())
PY
)

# --- initramfs: busybox + virtiofs.ko matching the GUEST kernel -----------------
if [[ ! -f $OUT/irfs.cpio.gz ]]; then
  # Stock Ubuntu kernel (…-generic): ship virtiofs.ko in the initramfs.
  # The patched -dax kernel has virtiofs built in — nothing to ship, and
  # the kver regex intentionally fails to match it.
  GUEST_KVER=$(file "$FIXKERNEL" | grep -oE 'version [0-9][0-9.]*-[0-9]+-generic' | awk '{print $2}' || true)
  rm -rf "$OUT/irfs"; mkdir -p "$OUT/irfs/bin" "$OUT/irfs/lib/modules"
  cp "$(command -v busybox)" "$OUT/irfs/bin/busybox"
  # Static mmap/pread probe for the frozen-daemon arm, built INTO the
  # initramfs — running it from the DAX mount would make its own binary a
  # DAX-marked file and its exit teardown hits the guest-kernel reclaim
  # deadlock (see NOTE below).
  cat > "$OUT/g13probe.c" <<'C'
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>
static unsigned long long fnv(const unsigned char *p, size_t n) {
    unsigned long long h = 1469598103934665603ULL;
    for (size_t i = 0; i < n; i++) { h ^= p[i]; h *= 1099511628211ULL; }
    return h;
}
int main(int argc, char **argv) {
    int use_mmap = argc > 2 && argv[2][0] == 'm';
    int fd = open(argv[1], O_RDONLY);
    if (fd < 0) { perror("open"); return 1; }
    struct stat st; if (fstat(fd, &st)) { perror("fstat"); return 1; }
    size_t n = st.st_size;
    unsigned char *p = use_mmap ? 0 : malloc(n);
    if (use_mmap) {
        p = mmap(0, n, PROT_READ, MAP_SHARED, fd, 0);
        if (p == MAP_FAILED) { perror("mmap"); return 2; }
    }
    size_t off = 0;
    if (!use_mmap) while (off < n) {
        ssize_t r = pread(fd, p + off, n - off, off);
        if (r <= 0) { perror("pread"); return 4; }
        off += (size_t)r;
    }
    printf("G13_PROBE_SHA=%llx\n", fnv(p, n));
    printf("G13_PROBE_READY\n"); fflush(stdout);
    char buf[16]; if (!fgets(buf, sizeof buf, stdin)) return 6;
    if (!use_mmap) { off = 0; while (off < n) {
        ssize_t r = pread(fd, p + off, n - off, off);
        if (r <= 0) { perror("pread-frozen"); return 5; }
        off += (size_t)r;
    } }
    printf("G13_PROBE_FROZEN_SHA=%llx\n", fnv(p, n)); fflush(stdout);
    return 0;
}
C
  gcc -static -O2 -o "$OUT/irfs/bin/g13probe" "$OUT/g13probe.c"
  if [[ -n $GUEST_KVER ]]; then
    zstd -d -c "/lib/modules/$GUEST_KVER/kernel/fs/fuse/virtiofs.ko.zst" \
      > "$OUT/irfs/lib/modules/virtiofs.ko" 2>/dev/null \
      || cp "/lib/modules/$GUEST_KVER/kernel/fs/fuse/virtiofs.ko" "$OUT/irfs/lib/modules/"
  fi
  cat > "$OUT/irfs/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "G13_FATAL: devtmpfs"
# present only on the stock kernel (the -dax kernel has virtiofs built in)
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /newroot
mount -t virtiofs -o dax=inode agentvfs /newroot || echo "G13_FATAL: mount rc=$?"
grep " /newroot " /proc/mounts | grep -q "dax=inode" && echo G13_DAX_MOUNT_OK || echo G13_DAX_MOUNT_MISSING
echo "G13_BIG_SHA=$(sha256sum /newroot/big.bin | awk '{print $1}')"
echo "G13_SMALL=$(cat /newroot/etc/issue)"
i=0; while [ $i -lt 20 ]; do sha256sum /newroot/big.bin > /dev/null; i=$((i+1)); done
echo G13_CHURN_DONE
# The probe (initramfs binary) establishes the mapping, hashes it, then
# blocks; the frozen re-hash is pure memory reads from the DAX window.
/bin/g13probe /newroot/big.bin mmap < /dev/ttyS0
echo G13_FROZEN_DONE
read -t 120 x < /dev/ttyS0
echo "G13_GO2=$x"
# Watchdog: dump all task stacks if a reclaim/deadlock hang recurs.
( sleep 25; echo t > /proc/sysrq-trigger ) &
# Lifecycle arms: slab eviction (REMOVEMAPPING) + the write-hole probe
# (in-place write to a DAX-marked base file must fail loudly, not silently).
echo 2 > /proc/sys/vm/drop_caches
echo G13_DROPPED
dd if=/dev/zero of=/newroot/big.bin bs=4096 count=1 conv=notrunc 2>/dev/null
echo "G13_WRITEHOLE_RC=$?"
echo "G13_PRE_SNAP_SHA=$(sha256sum /newroot/big.bin | awk '{print $1}')"
echo G13_BOUNDARY
read -t 600 x < /dev/ttyS0
echo "G13_POST_SHA=$(sha256sum /newroot/big.bin | awk '{print $1}')"
echo "G13_POST_SMALL=$(cat /newroot/etc/issue)"
echo G13_DONE
poweroff -f
INIT
  chmod +x "$OUT/irfs/init"
  (cd "$OUT/irfs" && find . | cpio -o -H newc --quiet | gzip) > "$OUT/irfs.cpio.gz"
fi

write_cfg() { # <dest> <store> <cache>
  cat > "$1" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$FIX/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$3" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$2",
    "branch": "main",
    "dax": true,
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0
  }
}
JSON
}

start_nydusd() { # <cfg> <vhost-sock> <api-sock> <log> <errlog>
  rm -f "$2" "$3"; : > "$4"
  "$NYDUSD" virtiofs --sock "$2" --rlimit-nofile 0 \
    --apisock "$3" --log-file "$4" \
    --config "$1" --bootstrap "$FIX/boot.rafs" < /dev/null > /dev/null 2> "$5" &
  LAST_PID=$!; PIDS+=("$LAST_PID")
  for _ in $(seq 100); do [[ -S $2 && -S $3 ]] && break; sleep 0.1; done
  if [[ ! -S $2 || ! -S $3 ]]; then
    tail -20 "$4" "$5" >&2 || true
    echo "nydusd never created its sockets" >&2; exit 1
  fi
}

LAST_FC_PID=""; LAST_FC_FD=""
start_fc() { # <api-sock> <serial-log> <fc-log> <stdin-fifo>
  rm -f "$1"; : > "$2" "$3"
  rm -f "$4"; mkfifo "$4"
  exec {LAST_FC_FD}<>"$4"
  FDS+=("$LAST_FC_FD")
  ( cd "$OUT/run" && exec "$FC" --api-sock "$1" --id "gate13-$$" ) \
    <&"$LAST_FC_FD" > "$2" 2> "$3" &
  LAST_FC_PID=$!; PIDS+=("$LAST_FC_PID")
  for _ in $(seq 100); do [[ -S $1 ]] && break; sleep 0.1; done
  [[ -S $1 ]] || { tail -20 "$3" >&2 || true; echo "FC never created $1" >&2; exit 1; }
}

R=$OUT/run
write_cfg "$R/nydusd.json" "$R/store" "$R/cache"

log "B1: parent nydusd + FC (DAX window ${WINDOW_MIB} MiB), boot to first reads"
start_nydusd "$R/nydusd.json" "$R/vhost.sock" "$R/api.sock" "$R/nydusd.log" "$R/nydusd.err"
P_NY=$LAST_PID
start_fc "$R/fc.sock" "$R/guest.log" "$R/fc.log" "$R/fifo"
P_FC=$LAST_FC_PID
fc_must "$R/fc.sock" PUT /machine-config '{"vcpu_count": 1, "mem_size_mib": 512}'
fc_must "$R/fc.sock" PUT /boot-source "{
  \"kernel_image_path\": \"$FIXKERNEL\",
  \"initrd_path\": \"$OUT/irfs.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
}"
fc_must "$R/fc.sock" PUT /fs/agentvfs "{
  \"fs_id\": \"agentvfs\",
  \"socket\": \"$R/vhost.sock\",
  \"tag\": \"agentvfs\",
  \"dax_window_size_mib\": $WINDOW_MIB
}"
fc_must "$R/fc.sock" PUT /actions '{"action_type": "InstanceStart"}'

wait_grep "$R/guest.log" G13_DAX_MOUNT_ 60 || { tail -40 "$R/guest.log" >&2; echo "no mount marker" >&2; exit 1; }
grep -q G13_DAX_MOUNT_OK "$R/guest.log" \
  && ok b1_mount "(guest mounted -o dax=inode)" \
  || { bad b1_mount "(dax=inode missing from /proc/mounts)"; tail -20 "$R/guest.log" >&2; }

wait_grep "$R/guest.log" G13_BIG_SHA 120 || { tail -40 "$R/guest.log" >&2; echo "no BIG_SHA" >&2; exit 1; }
G_BIG=$(grep -o 'G13_BIG_SHA=[0-9a-f]*' "$R/guest.log" | head -1 | cut -d= -f2)
[[ $G_BIG == "$HOST_BIG_SHA" ]] \
  && ok b1_content "(sha256 == host oracle)" \
  || bad b1_content "(guest $G_BIG != host $HOST_BIG_SHA)"

wait_grep "$R/guest.log" G13_CHURN_DONE 120 || { tail -20 "$R/guest.log" >&2; echo "no churn" >&2; exit 1; }
grep -q 'G13_SMALL=agentvfs g13 small' "$R/guest.log" \
  && ok b1_small "(small base file correct)" || bad b1_small

MAPS_T0=$(grep -c 'DAX SHMEM_MAP' "$R/nydusd.log" 2>/dev/null) || MAPS_T0=0
[[ $MAPS_T0 -ge 1 ]] \
  && ok b1_engaged "($MAPS_T0 SHMEM_MAP lines)" \
  || bad b1_engaged "(no SHMEM_MAP in the daemon log — DAX never engaged)"

log "B2: frozen-daemon read (SIGSTOP; mmap reuse — zero FUSE round trips)"
HOST_FNV=$(python3 - "$FIX/rootfs/big.bin" <<'PY'
import sys
h = 1469598103934665603
for b in open(sys.argv[1], "rb").read():
    h = ((h ^ b) * 1099511628211) & 0xFFFFFFFFFFFFFFFF
print(format(h, "x"))
PY
)
wait_grep "$R/guest.log" G13_PROBE_READY 60 || { tail -20 "$R/guest.log" >&2; echo "probe never ready" >&2; exit 1; }
PROBE_SHA=$(grep -o 'G13_PROBE_SHA=[0-9a-f]*' "$R/guest.log" | head -1 | cut -d= -f2)
[[ $PROBE_SHA == "$HOST_FNV" ]] \
  && ok b1_mmap_probe "(mmap hash == host oracle)" \
  || bad b1_mmap_probe "(guest $PROBE_SHA != host $HOST_FNV)"
kill -STOP "$P_NY"
MAPS_PRE=$(grep -c 'DAX SHMEM_MAP' "$R/nydusd.log" 2>/dev/null) || MAPS_PRE=0
echo GO > "$R/fifo"
FROZEN_OK=1
if ! wait_grep "$R/guest.log" G13_PROBE_FROZEN_SHA 60; then FROZEN_OK=0; fi
kill -CONT "$P_NY"
G_FROZEN=$(grep -o 'G13_PROBE_FROZEN_SHA=[0-9a-f]*' "$R/guest.log" | head -1 | cut -d= -f2)
MAPS_T1=$(grep -c 'DAX SHMEM_MAP' "$R/nydusd.log" 2>/dev/null) || MAPS_T1=0
[[ $FROZEN_OK = 1 && $G_FROZEN == "$HOST_FNV" ]] \
  && ok b2_frozen_content "(correct window reads with a stopped daemon)" \
  || bad b2_frozen_content "(ok=$FROZEN_OK guest $G_FROZEN want $HOST_FNV)"
[[ $MAPS_T1 = "$MAPS_PRE" ]] \
  && ok b2_no_new_maps "($MAPS_T1 == $MAPS_PRE — dmap reused, daemon untouched)" \
  || bad b2_no_new_maps "($MAPS_PRE -> $MAPS_T1)"
echo GO > "$R/fifo"   # release the guest's second read

log "B3: REMOVEMAPPING lifecycle (process-teardown unmaps)"
wait_grep "$R/guest.log" G13_DROPPED 60
wait_grep "$R/guest.log" G13_BOUNDARY 120 || { tail -30 "$R/guest.log" >&2; echo "no boundary" >&2; exit 1; }
UNMAPS=$(grep -c 'DAX SHMEM_UNMAP' "$R/nydusd.log" 2>/dev/null) || UNMAPS=0
[[ $UNMAPS -ge 1 ]] \
  && ok b3_removemapping "($UNMAPS SHMEM_UNMAP lines from teardown/eviction)" \
  || bad b3_removemapping "(no SHMEM_UNMAP observed)"
WRC=$(grep -o 'G13_WRITEHOLE_RC=[0-9]*' "$R/guest.log" | head -1 | cut -d= -f2)
[[ $WRC = 0 ]] \
  && ok b3_writehole_guest "(in-place write to a marked base file SUCCEEDED rc=0 — Phase 21 writable DAX; scratch-backed)" \
  || bad b3_writehole_guest "(rc=$WRC — the write FAILED, the v1 write hole is back or the scratch path is broken)"
if grep -qE 'DAX (write mapping|base-file mutation) declined' "$R/nydusd.log"; then
  bad b3_writehole_loud "(daemon logged a v1-style decline — the write hole is back)"
else
  ok b3_writehole_loud "(no decline logged — the write rode the scratch window)"
fi
PRE_SHA=$(grep -o 'G13_PRE_SNAP_SHA=[0-9a-f]*' "$R/guest.log" | head -1 | cut -d= -f2)
[[ $PRE_SHA == "$HOST_BIG_WRITTEN_SHA" ]] \
  && ok b3_content_intact "(post-write re-read through the window == written oracle)" \
  || bad b3_content_intact "($PRE_SHA != $HOST_BIG_WRITTEN_SHA)"

log "B5: snapshot -> kill -> fresh daemon + FC -> File-backend load"
fc_must "$R/fc.sock" PATCH /vm '{"state": "Paused"}'
fc_must "$R/fc.sock" PUT /snapshot/create "{
  \"snapshot_path\": \"$R/snap.vmstate\",
  \"mem_file_path\": \"$R/snap.mem\",
  \"snapshot_type\": \"Full\"
}"
[[ -s $R/snap.vmstate && -s $R/snap.mem ]] || { echo "snapshot files missing" >&2; exit 1; }
kill_pid "$P_FC"; PIDS=("${PIDS[@]/$P_FC}")
kill_pid "$P_NY"; PIDS=("${PIDS[@]/$P_NY}")

start_nydusd "$R/nydusd.json" "$R/vhost.sock" "$R/api2.sock" "$R/nydusd2.log" "$R/nydusd2.err"
C_NY=$LAST_PID
start_fc "$R/fc2.sock" "$R/guest2.log" "$R/fc2.log" "$R/fifo2"
C_FC=$LAST_FC_PID
fc_call "$R/fc2.sock" PUT /snapshot/load "{
  \"snapshot_path\": \"$R/snap.vmstate\",
  \"mem_backend\": { \"backend_path\": \"$R/snap.mem\", \"backend_type\": \"File\" },
  \"resume_vm\": true
}"
[[ $RESP_CODE == 2* ]] || { echo "snapshot/load -> $RESP_CODE: $RESP_BODY" >&2; tail -20 "$R/fc2.log" >&2; exit 1; }
echo GO > "$R/fifo2"
wait_grep "$R/guest2.log" G13_DONE 120 || { tail -40 "$R/guest2.log" >&2; echo "restored guest never finished" >&2; exit 1; }

G_POST=$(grep -o 'G13_POST_SHA=[0-9a-f]*' "$R/guest2.log" | head -1 | cut -d= -f2)
[[ $G_POST == "$HOST_BIG_WRITTEN_SHA" ]] \
  && ok b5_restore_content "(post-restore read == WRITTEN oracle — window writes ingested at capture, scratch re-mapped)" \
  || bad b5_restore_content "(guest $G_POST != $HOST_BIG_WRITTEN_SHA — the re-map did not happen, served wrong bytes, or the write was lost at capture)"
grep -q 'G13_POST_SMALL=agentvfs g13 small' "$R/guest2.log" \
  && ok b5_restore_small || bad b5_restore_small
REMAP=$(grep -o 're-established [0-9]* DAX mappings' "$R/nydusd2.log" | head -1)
[[ -n $REMAP ]] \
  && ok b5_remap_logged "($REMAP)" \
  || bad b5_remap_logged "(no re-established line in the restored daemon log)"

summary
[[ $fail = 0 ]]
