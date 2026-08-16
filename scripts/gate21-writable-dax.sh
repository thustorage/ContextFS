#!/usr/bin/env bash
# gate21: writable DAX (Phase 21 — spec:
# docs/superpowers/specs/2026-08-16-agentvfs-phase21-writable-dax-design.md).
#
# Proves the scratch-backed writable-DAX path end to end on the Firecracker
# fork + vendored nydusd, beyond gate13's B4/B5 arms (which cover write(2)
# through the window and snapshot persistence):
#   W2 mmap write: MAP_SHARED|PROT_WRITE stores + msync to a DAX-marked base
#      file land and read back through the window.
#   W3 checkpoint persistence: the checkpoint verb ingests dirty scratches
#      into CAS — the committed tree entry's content hash changes, and a
#      FRESH daemon on the same store later serves the written bytes through
#      the plain (non-DAX) path. Commit wall recorded (loose 2 s bar).
#   W4 rollback coherence under LIVE mappings: further window writes +
#      a truncate-grow, then rollback to the pre-write root — the guest's
#      still-mapped window reads the rolled-back bytes (in-place scratch
#      re-materialization), and the grown file reads pristine|zero-tail with
#      size reverted (deferred truncate while mapped).
#   W5 snapshot -> kill -> restore: writable mappings re-established
#      ("(M writable)", M >= 1), written content intact, a POST-RESTORE
#      window write lands and persists to the next checkpoint, proven by a
#      fresh-daemon boot reading the CAS-committed content. Mount-time
#      scratch wipe asserted on the fresh daemon.
#
# Exit 0 iff every check passes. Host must be otherwise idle (FC + KVM).
OUT=${OUT:-/tmp/p21-gate}

set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
FC=${FC:-$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker}
NYDUSD=${NYDUSD:-$ROOT/target/release/nydusd}
NYDUS_IMAGE=${NYDUS_IMAGE:-$ROOT/thirdparty/nydus/target/debug/nydus-image}
STORE_DUMP=${STORE_DUMP:-$ROOT/target/release/store_dump}
if [[ -z ${G21_KERNEL:-} ]] && [[ -f /mnt/disk/agentstate/fc-fixture/vmlinuz-dax ]]; then
  FIXKERNEL=/mnt/disk/agentstate/fc-fixture/vmlinuz-dax
else
  FIXKERNEL=${G21_KERNEL:-/mnt/disk/agentstate/fc-fixture/vmlinuz}
fi
WINDOW_MIB=${G21_WINDOW_MIB:-512}

pass=0; fail=0; seen=""
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE21_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE21_FAIL $1${2:+ $2}"; }
summary() { echo "GATE21_SUMMARY pass=$pass fail=$fail checks:${seen}"; }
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
call_sock() { # <sock> <METHOD> <path> [body]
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
fc_must() { call_sock "$@"; [[ $RESP_CODE == 2* ]] || { echo "FC API $2 $3 -> $RESP_CODE: $RESP_BODY" >&2; exit 1; }; }
jget() { python3 -c 'import sys, json
try:
    d = json.loads(sys.argv[1])
except Exception:
    print(""); sys.exit()
v = d.get(sys.argv[2])
print("" if v is None else v)' "$1" "$2" 2>/dev/null || true; }

mkdir -p "$OUT"; rm -rf "$OUT/run"; mkdir -p "$OUT/run"

# --- fixture: big.bin (3 MiB) + mid.bin (4 KiB) + a small file --------------
FIX=$OUT/fixture
if [[ ! -f $FIX/boot.rafs ]]; then
  log "gate21: building fixture"
  rm -rf "$FIX"; mkdir -p "$FIX/rootfs/etc" "$FIX/blobs"
  python3 - "$FIX/rootfs/big.bin" "$FIX/rootfs/mid.bin" <<'PY'
import sys
with open(sys.argv[1], "wb") as f:
    f.write(bytes(i % 251 for i in range(3 * 1024 * 1024)))
with open(sys.argv[2], "wb") as f:
    f.write(bytes(i % 239 for i in range(4096)))
PY
  echo "agentvfs g21 small" > "$FIX/rootfs/etc/issue"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$FIX/boot.rafs" -D "$FIX/blobs" \
    --compressor none "$FIX/rootfs" >/dev/null
fi

# --- host oracles (FNV-1a 64 + sha256), replicating the probe's patterns ----
read -r FNV_A FNV_MID_PRISTINE FNV_ZERO4K SHA_AC SHA_MID < <(python3 - <<'PY'
import hashlib
FNV_OFF = 1469598103934665603
FNV_MUL = 1099511628211
MASK = (1 << 64) - 1
def fnv(data):
    h = FNV_OFF
    for b in data:
        h ^= b; h = (h * FNV_MUL) & MASK
    return h
MI = 1024 * 1024
a = bytes(i % 253 for i in range(MI))
mid = bytes(i % 239 for i in range(4096))
zero = bytes(4096)
content = bytearray(bytes(i % 251 for i in range(3 * MI)))
content[0:MI] = a
content[MI:MI+4096] = bytes(i % 229 for i in range(MI, MI + 4096))
print(format(fnv(a), 'x'), format(fnv(mid), 'x'), format(fnv(zero), 'x'),
      hashlib.sha256(bytes(content)).hexdigest(),
      hashlib.sha256(mid).hexdigest())
PY
)

# --- initramfs A (probe-driven) + initramfs B (plain read) -------------------
if [[ ! -f $OUT/irfsA.cpio.gz ]]; then
  rm -rf "$OUT/irfsA"; mkdir -p "$OUT/irfsA/bin"
  cp "$(command -v busybox)" "$OUT/irfsA/bin/busybox"
  cat > "$OUT/g21probe.c" <<'C'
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
#define MAPLEN (2*1024*1024)
#define ALEN   (1024*1024)
#define BLEN   4096
#define COFF   (1024*1024)
#define CLEN   4096
#define MIDLEN 8192
/* Command loop on stdin (the serial console): single-letter commands keep
   both mappings LIVE for the whole run so rollback/restore coherence is
   exercised through mappings that never go away. */
int main(int argc, char **argv) {
    int bfd = open(argv[1], O_RDWR);
    if (bfd < 0) { perror("open big"); return 1; }
    unsigned char *bm = mmap(0, MAPLEN, PROT_READ|PROT_WRITE, MAP_SHARED, bfd, 0);
    if (bm == MAP_FAILED) { perror("mmap big"); return 2; }
    int mfd = -1; unsigned char *mm = 0;
    char line[16];
    printf("G21_READY\n"); fflush(stdout);
    while (fgets(line, sizeof line, stdin)) {
        char c = line[0];
        if (c == 'A') {
            for (size_t i = 0; i < ALEN; i++) bm[i] = (unsigned char)(i % 253);
            msync(bm, ALEN, MS_SYNC);
            printf("G21_WROTE_A\nG21_A_READBACK=%llx\n", fnv(bm, ALEN)); fflush(stdout);
        } else if (c == 'B') {
            for (size_t i = 0; i < BLEN; i++) bm[i] = (unsigned char)(i % 241);
            msync(bm, BLEN, MS_SYNC);
            printf("G21_WROTE_B\n"); fflush(stdout);
        } else if (c == 'R') {
            printf("G21_MAP_SHA=%llx\n", fnv(bm, ALEN)); fflush(stdout);
        } else if (c == 'G') {
            mfd = open(argv[2], O_RDWR);
            if (mfd < 0) { perror("open mid"); return 3; }
            if (ftruncate(mfd, MIDLEN)) { perror("ftruncate"); return 4; }
            mm = mmap(0, MIDLEN, PROT_READ|PROT_WRITE, MAP_SHARED, mfd, 0);
            if (mm == MAP_FAILED) { perror("mmap mid"); return 5; }
            for (size_t i = 0; i < MIDLEN; i++) mm[i] = (unsigned char)(i % 247);
            msync(mm, MIDLEN, MS_SYNC);
            struct stat st; fstat(mfd, &st);
            printf("G21_GREW size=%ld\n", (long)st.st_size); fflush(stdout);
        } else if (c == 'S') {
            struct stat st; fstat(mfd, &st);
            printf("G21_MID_LO=%llx\n", fnv(mm, 4096));
            printf("G21_MID_HI=%llx\n", fnv(mm + 4096, 4096));
            printf("G21_MID_SIZE=%ld\n", (long)st.st_size); fflush(stdout);
        } else if (c == 's') {
            // Fresh-open stat: full LOOKUP revalidation, no open-fd attr
            // cache — the post-rollback size truth oracle.
            int f2 = open(argv[2], O_RDONLY);
            struct stat st; if (f2 >= 0) { fstat(f2, &st); close(f2); }
            printf("G21_MID_FRESH_SIZE=%ld\n", f2 >= 0 ? (long)st.st_size : -1L); fflush(stdout);
        } else if (c == 'C') {
            for (size_t i = 0; i < CLEN; i++) bm[COFF + i] = (unsigned char)((COFF + i) % 229);
            msync(bm + COFF, CLEN, MS_SYNC);
            printf("G21_WROTE_C\n"); fflush(stdout);
        } else if (c == 'q') {
            return 0;
        }
    }
    return 6;
}
C
  gcc -static -O2 -o "$OUT/irfsA/bin/g21probe" "$OUT/g21probe.c"
  cat > "$OUT/irfsA/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc; mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "G21_FATAL: devtmpfs"
mkdir -p /newroot
mount -t virtiofs -o dax=inode agentvfs /newroot || echo "G21_FATAL: mount rc=$?"
grep " /newroot " /proc/mounts | grep -q "dax=inode" && echo G21_MOUNT_OK || echo G21_MOUNT_MISSING
/bin/g21probe /newroot/big.bin /newroot/mid.bin < /dev/ttyS0
echo G21_PROBE_EXITED
poweroff -f
INIT
  chmod +x "$OUT/irfsA/init"
  (cd "$OUT/irfsA" && find . | cpio -o -H newc --quiet | gzip) > "$OUT/irfsA.cpio.gz"
fi

if [[ ! -f $OUT/irfsB.cpio.gz ]]; then
  rm -rf "$OUT/irfsB"; mkdir -p "$OUT/irfsB/bin"
  cp "$(command -v busybox)" "$OUT/irfsB/bin/busybox"
  cat > "$OUT/irfsB/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc; mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "G21_FATAL: devtmpfs"
mkdir -p /newroot
# Plain mount: the fresh daemon serves the committed overlay files through
# the ordinary FUSE read path (committed content is CAS-backed).
mount -t virtiofs agentvfs /newroot || echo "G21_FATAL: mount rc=$?"
echo "G21B_BIG_SHA=$(sha256sum /newroot/big.bin | awk '{print $1}')"
echo "G21B_MID_SHA=$(sha256sum /newroot/mid.bin | awk '{print $1}')"
echo "G21B_SMALL=$(cat /newroot/etc/issue)"
echo G21B_DONE
poweroff -f
INIT
  chmod +x "$OUT/irfsB/init"
  (cd "$OUT/irfsB" && find . | cpio -o -H newc --quiet | gzip) > "$OUT/irfsB.cpio.gz"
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
  ( cd "$OUT/run" && exec "$FC" --api-sock "$1" --id "gate21-$$" ) \
    <&"$LAST_FC_FD" > "$2" 2> "$3" &
  LAST_FC_PID=$!; PIDS+=("$LAST_FC_PID")
  for _ in $(seq 100); do [[ -S $1 ]] && break; sleep 0.1; done
  [[ -S $1 ]] || { tail -20 "$3" >&2 || true; echo "FC never created $1" >&2; exit 1; }
}

boot_guest() { # <fc-sock> <initrd> — machine-config + boot-source + fs + start
  fc_must "$1" PUT /machine-config '{"vcpu_count": 1, "mem_size_mib": 512}'
  fc_must "$1" PUT /boot-source "{
    \"kernel_image_path\": \"$FIXKERNEL\",
    \"initrd_path\": \"$2\",
    \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
  }"
  fc_must "$1" PUT /fs/agentvfs "{
    \"fs_id\": \"agentvfs\",
    \"socket\": \"$R/vhost.sock\",
    \"tag\": \"agentvfs\",
    \"dax_window_size_mib\": $WINDOW_MIB
  }"
  fc_must "$1" PUT /actions '{"action_type": "InstanceStart"}'
}

R=$OUT/run
write_cfg "$R/nydusd.json" "$R/store" "$R/cache"

log "W2: boot guest A; MAP_SHARED|PROT_WRITE writes through the window"
start_nydusd "$R/nydusd.json" "$R/vhost.sock" "$R/api.sock" "$R/nydusd.log" "$R/nydusd.err"
P_NY=$LAST_PID
start_fc "$R/fc.sock" "$R/guest.log" "$R/fc.log" "$R/fifo"
P_FC=$LAST_FC_PID
boot_guest "$R/fc.sock" "$OUT/irfsA.cpio.gz"

wait_grep "$R/guest.log" G21_MOUNT_ 60 || { tail -40 "$R/guest.log" >&2; exit 1; }
grep -q G21_MOUNT_OK "$R/guest.log" && ok w2_mount "(guest mounted -o dax=inode)" \
  || bad w2_mount "(dax=inode missing)"
wait_grep "$R/guest.log" G21_READY 60 || { tail -40 "$R/guest.log" >&2; echo "probe never ready" >&2; exit 1; }

# Baseline committed root + big.bin content hash (pristine).
call_sock "$R/api.sock" POST /api/v2/agentvfs/checkpoint
[[ $RESP_CODE == 2* ]] || { echo "baseline checkpoint -> $RESP_CODE: $RESP_BODY" >&2; exit 1; }
R0=$(jget "$RESP_BODY" root)
H0=$("$STORE_DUMP" "$R/store" --stat /big.bin | grep -o 'hash=[0-9a-f]*' | cut -d= -f2)
[[ -n $R0 && -n $H0 ]] || { echo "baseline root/hash missing" >&2; exit 1; }

echo A > "$R/fifo"
wait_grep "$R/guest.log" G21_WROTE_A 60 || { tail -40 "$R/guest.log" >&2; echo "A never landed" >&2; exit 1; }
RB=$(grep -o 'G21_A_READBACK=[0-9a-f]*' "$R/guest.log" | head -1 | cut -d= -f2)
[[ $RB == "$FNV_A" ]] \
  && ok w2_mmap_write "(1 MiB of MAP_SHARED|PROT_WRITE stores + msync; readback == pattern-A oracle)" \
  || bad w2_mmap_write "(readback $RB != $FNV_A)"

log "W3: checkpoint ingests the dirty scratch into CAS"
t0=$(date +%s%N)
call_sock "$R/api.sock" POST /api/v2/agentvfs/checkpoint
t1=$(date +%s%N)
CW=$(( (t1 - t0) / 1000000 ))
R1=$(jget "$RESP_BODY" root)
[[ $RESP_CODE == 2* && -n $R1 && $R1 != "$R0" ]] \
  && ok w3_checkpoint_verb "(root $R0 -> $R1; commit wall ${CW} ms)" \
  || bad w3_checkpoint_verb "(code=$RESP_CODE root=$R1 wall=${CW}ms body=$RESP_BODY)"
[[ $CW -lt 2000 ]] \
  && ok w3_commit_wall "(${CW} ms < 2000 ms — 1 MiB dirty ingest is not pathological)" \
  || bad w3_commit_wall "(${CW} ms >= 2000 ms)"
H1=$("$STORE_DUMP" "$R/store" --stat /big.bin | grep -o 'hash=[0-9a-f]*' | cut -d= -f2)
[[ -n $H1 && $H1 != "$H0" ]] \
  && ok w3_store_stat "(committed /big.bin content hash $H0 -> $H1 — scratch ingested into CAS)" \
  || bad w3_store_stat "(hash unchanged: $H1)"

log "W4: grow+write mid.bin, overwrite B, then rollback to R1 under LIVE mappings"
echo G > "$R/fifo"
wait_grep "$R/guest.log" G21_GREW 60 || { tail -30 "$R/guest.log" >&2; echo "grow never landed" >&2; exit 1; }
grep -q 'G21_GREW size=8192' "$R/guest.log" \
  && ok w4_truncate_grow "(ftruncate 4096 -> 8192 through the marked setattr path)" \
  || bad w4_truncate_grow "($(grep -o 'G21_GREW.*' "$R/guest.log" | head -1))"
echo B > "$R/fifo"
wait_grep "$R/guest.log" G21_WROTE_B 60 || { echo "B never landed" >&2; exit 1; }
call_sock "$R/api.sock" POST /api/v2/agentvfs/rollback "{\"root\": \"$R1\"}"
[[ $RESP_CODE == 2* ]] || { echo "rollback -> $RESP_CODE: $RESP_BODY" >&2; exit 1; }
sleep 1.5   # attr_timeout is 1.0 s — let the post-rollback fstat revalidate
echo R > "$R/fifo"
wait_grep "$R/guest.log" G21_MAP_SHA 60 || { echo "no post-rollback read" >&2; exit 1; }
MSHA=$(grep -o 'G21_MAP_SHA=[0-9a-f]*' "$R/guest.log" | tail -1 | cut -d= -f2)
[[ $MSHA == "$FNV_A" ]] \
  && ok w4_rollback_live_mapping "(B reverted; the SAME live window mapping serves rolled-back bytes — scratch re-materialized in place)" \
  || bad w4_rollback_live_mapping "($MSHA != $FNV_A — rollback content wrong under a live mapping)"
echo S > "$R/fifo"
wait_grep "$R/guest.log" G21_MID_SIZE 60 || { echo "no mid report" >&2; exit 1; }
echo s > "$R/fifo"
wait_grep "$R/guest.log" G21_MID_FRESH_SIZE 60 || { echo "no fresh-stat report" >&2; exit 1; }
MLO=$(grep -o 'G21_MID_LO=[0-9a-f]*' "$R/guest.log" | tail -1 | cut -d= -f2)
MHI=$(grep -o 'G21_MID_HI=[0-9a-f]*' "$R/guest.log" | tail -1 | cut -d= -f2)
MSZ=$(grep -o 'G21_MID_SIZE=[0-9]*' "$R/guest.log" | tail -1 | cut -d= -f2)
MFSZ=$(grep -o 'G21_MID_FRESH_SIZE=[0-9-]*' "$R/guest.log" | tail -1 | cut -d= -f2)
[[ $MLO == "$FNV_MID_PRISTINE" && $MHI == "$FNV_ZERO4K" && $MFSZ = 4096 ]] \
  && ok w4_rollback_shrink "(mid.bin: pristine first page, zeroed tail, fresh-open size 4096 — deferred truncate while mapped (live-fd fstat may lag: $MSZ))" \
  || bad w4_rollback_shrink "(lo=$MLO hi=$MHI size=$MSZ fresh=$MFSZ)"

log "W5: snapshot -> kill -> fresh daemon + FC -> writable re-map -> post-restore write"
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
P_NY=$LAST_PID
start_fc "$R/fc2.sock" "$R/guest2.log" "$R/fc2.log" "$R/fifo2"
P_FC=$LAST_FC_PID
call_sock "$R/fc2.sock" PUT /snapshot/load "{
  \"snapshot_path\": \"$R/snap.vmstate\",
  \"mem_backend\": { \"backend_path\": \"$R/snap.mem\", \"backend_type\": \"File\" },
  \"resume_vm\": true
}"
[[ $RESP_CODE == 2* ]] || { echo "snapshot/load -> $RESP_CODE: $RESP_BODY" >&2; tail -20 "$R/fc2.log" >&2; exit 1; }
REMAP=$(grep -o 're-established [0-9]* DAX mappings ([0-9]* writable)' "$R/nydusd2.log" | head -1) || REMAP=""
WNUM=$(grep -o '([0-9]* writable)' "$R/nydusd2.log" | head -1 | tr -dc 0-9) || WNUM=""
[[ -n $REMAP && ${WNUM:-0} -ge 1 ]] \
  && ok w5_restore_writable "($REMAP)" \
  || bad w5_restore_writable "(no writable re-map in the restored daemon log: $(grep -o 're-established.*' "$R/nydusd2.log" | head -1))"
echo R > "$R/fifo2"
wait_grep "$R/guest2.log" G21_MAP_SHA 60 || { tail -30 "$R/guest2.log" >&2; echo "no post-restore read" >&2; exit 1; }
MSHA2=$(grep -o 'G21_MAP_SHA=[0-9a-f]*' "$R/guest2.log" | tail -1 | cut -d= -f2)
[[ $MSHA2 == "$FNV_A" ]] \
  && ok w5_restore_content "(post-restore window read == pattern A — scratch re-materialized from CAS, re-mapped RW)" \
  || bad w5_restore_content "($MSHA2 != $FNV_A)"
echo C > "$R/fifo2"
wait_grep "$R/guest2.log" G21_WROTE_C 60 || { echo "C never landed" >&2; exit 1; }
call_sock "$R/api2.sock" POST /api/v2/agentvfs/checkpoint
[[ $RESP_CODE == 2* ]] \
  && ok w5_post_restore_write "(post-restore window write C checkpointed)" \
  || bad w5_post_restore_write "(checkpoint -> $RESP_CODE: $RESP_BODY)"

log "W5b: fresh daemon on the same store — CAS serves the written content (plain path)"
kill_pid "$P_FC"; PIDS=("${PIDS[@]/$P_FC}")
kill_pid "$P_NY"; PIDS=("${PIDS[@]/$P_NY}")
start_nydusd "$R/nydusd.json" "$R/vhost.sock" "$R/api3.sock" "$R/nydusd3.log" "$R/nydusd3.err"
P_NY=$LAST_PID
SC_LEFT=$(ls -A "$R/store/dax-scratch" 2>/dev/null | wc -l) || SC_LEFT=0
[[ $SC_LEFT = 0 ]] \
  && ok w5_scratch_wiped "(mount wiped dax-scratch/ — orphan scratches never re-adopted)" \
  || bad w5_scratch_wiped "($SC_LEFT scratch files left after fresh mount)"
start_fc "$R/fc3.sock" "$R/guest3.log" "$R/fc3.log" "$R/fifo3"
P_FC=$LAST_FC_PID
boot_guest "$R/fc3.sock" "$OUT/irfsB.cpio.gz"
wait_grep "$R/guest3.log" G21B_DONE 120 || { tail -40 "$R/guest3.log" >&2; echo "guest B never finished" >&2; exit 1; }
GB=$(grep -o 'G21B_BIG_SHA=[0-9a-f]*' "$R/guest3.log" | head -1 | cut -d= -f2)
[[ $GB == "$SHA_AC" ]] \
  && ok w5_fresh_big "(fresh daemon serves A+C content from CAS via the plain path)" \
  || bad w5_fresh_big "($GB != $SHA_AC)"
GM=$(grep -o 'G21B_MID_SHA=[0-9a-f]*' "$R/guest3.log" | head -1 | cut -d= -f2)
[[ $GM == "$SHA_MID" ]] \
  && ok w5_fresh_mid "(mid.bin pristine at the committed root)" \
  || bad w5_fresh_mid "($GM != $SHA_MID)"

log "cross-cut: no v1 decline lines, no leftovers"
if grep -qE 'DAX (write mapping|base-file mutation) declined' "$R"/nydusd*.log; then
  bad no_decline_log "(a v1-style decline fired — see $R/nydusd*.log)"
else
  ok no_decline_log "(no DAX decline logged anywhere in the run)"
fi
kill_pid "$P_FC"; PIDS=("${PIDS[@]/$P_FC}")
kill_pid "$P_NY"; PIDS=("${PIDS[@]/$P_NY}")
sleep 1
if pgrep -f "gate21-$$" >/dev/null; then
  bad leftover_processes "(gate21 processes remain)"; pgrep -af "gate21-$$" >&2
else
  ok leftover_processes "(none)"
fi

summary
[[ $fail = 0 ]]
