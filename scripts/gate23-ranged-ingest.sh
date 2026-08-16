#!/usr/bin/env bash
# gate23: ranged CAS ingestion on the v4 chunk-list identity (Phase 23 —
# spec docs/superpowers/specs/2026-08-16-agentvfs-phase23-ranged-ingest-design.md).
#
# Phase 22 made the skip decision exact via the KVM window dirty bitmap but
# left ingestion whole-file: every dirty scratch paid one read+hash pass over
# the full file to derive the legacy stream-hash identity. Phase 23 names
# chunked content by the manifest-body hash (v4 stores), so a tracked commit
# re-hashes only the chunks intersecting the bitmap-dirty spans and reuses
# the predecessor manifest's clean chunk hashes.
#
# Two interleaved arms share one fixture (256 MiB marked big.bin + a
# guest-created plain.bin): arm v3 (store version "2\n", fc_api_sock set —
# tracked but identity-bound to the whole-file pass) and arm v4
# (AGENTVFS_STORE_V4=1 at creation, version "4\n").
#   t1  baseline commit before any touch: ingested=0 on both arms.
#   t2  guest-created 256 MiB plain.bin (FUSE write path) + heavy commit.
#   t2b staged-commit walls, RECORDED ONLY (no bar): v4 skips the Phase 8.5
#       pass-2 re-read of pack-resident chunks; v3 pays it.
#   t3  warmup W(0)+commit: v4 splices from the FIRST commit — copy_up's
#       chunked manifest (minted at the W0 fault) is the predecessor;
#       v3 stays whole-file (0/0) — the decline is version-driven.
#   t4  cycle 1 (W at 4 MiB): v4 splices — dax_ranged_reused=255,
#       dax_ranged_rehashed=1, ingested=1, tracked.
#   t4b cycles 2-3 (8/12 MiB): the splice is steady-state.
#   t5  v3 arm cycles: tracked=true but reused/rehashed stay 0 — the decline
#       is version-driven, not tracking-driven.
#   t6  idle commit: v4 skipped_clean>=1; idle walls feed the A/B fixed cost.
#   ab  pre-registered decision cell (3 measured commit walls per arm,
#       order-alternated AB/BA/AB): floor — the v3 whole-file pass must cost
#       >= 20 ms over idle or the run is inconclusive; ship — v4's
#       over-idle wall <= 5% of v3's over-idle wall + 5 ms (the arithmetic
#       is 1 rehashed chunk of 256 = 0.4%; 5% is 12x headroom and still
#       proves O(dirty) vs O(file)).
#   t7  rollback to the cycle-3 root under the SAME live mapping (gate21-W4
#       shape): the mapping serves rolled-back bytes (page 16 MiB reverted).
#   t8  snapshot -> kill -> fresh daemon + FC -> writable re-maps ->
#       post-restore W(20)+commit still splices (255/1).
#   t9  fresh daemon: dax-scratch wiped; plain-mount oracle guest reads back
#       the exact {0,4,8,12,20}-spliced big.bin and {0,1}-spliced plain.bin
#       from CAS; store version files pinned (v3="2\n", v4="4\n").
#
# Exit 0 iff every check passes. Host must be otherwise idle (FC + KVM).
# OUT defaults to /mnt/disk: two 256 MiB arm stores exceed this host's /tmp.
OUT=${OUT:-/mnt/disk/agentstate/p23-gate}

set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
FC=${FC:-$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker}
NYDUSD=${NYDUSD:-$ROOT/target/release/nydusd}
NYDUS_IMAGE=${NYDUS_IMAGE:-$ROOT/thirdparty/nydus/target/debug/nydus-image}
STORE_DUMP=${STORE_DUMP:-$ROOT/target/release/store_dump}
if [[ -z ${G23_KERNEL:-} ]] && [[ -f /mnt/disk/agentstate/fc-fixture/vmlinuz-dax ]]; then
  FIXKERNEL=/mnt/disk/agentstate/fc-fixture/vmlinuz-dax
else
  FIXKERNEL=${G23_KERNEL:-/mnt/disk/agentstate/fc-fixture/vmlinuz}
fi
WINDOW_MIB=${G23_WINDOW_MIB:-512}

pass=0; fail=0; seen=""
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE23_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE23_FAIL $1${2:+ $2}"; }
summary() { echo "GATE23_SUMMARY pass=$pass fail=$fail checks:${seen}"; }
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
med3() { printf '%s\n' "$1" "$2" "$3" | sort -n | sed -n '2p'; }

mkdir -p "$OUT"; rm -rf "$OUT/run"; mkdir -p "$OUT/run"

# --- fixture: big.bin (256 MiB, bytes(i%251)) + a small file ------------------
FIX=$OUT/fixture
if [[ ! -f $FIX/boot.rafs ]]; then
  log "gate23: building fixture (256 MiB big.bin)"
  rm -rf "$FIX"; mkdir -p "$FIX/rootfs/etc" "$FIX/blobs"
  python3 - "$FIX/rootfs/big.bin" <<'PY'
import sys
MI = 1024 * 1024
SIZE = 256 * MI
pat = bytes(i % 251 for i in range(251))
with open(sys.argv[1], "wb") as f:
    f.write((pat * (SIZE // 251 + 1))[:SIZE])
PY
  echo "agentvfs g23 small" > "$FIX/rootfs/etc/issue"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$FIX/boot.rafs" -D "$FIX/blobs" \
    --compressor none "$FIX/rootfs" >/dev/null
fi

# --- host oracle: fnv window samples / whole-file sha256 of the base pattern
#     with 4 KiB splice pages (bytes (off+i)%249) at the given MiB offsets -----
cat > "$OUT/oracle.py" <<'PY'
import hashlib, sys
MI = 1024 * 1024
mode = sys.argv[1]
written = [int(x) for x in sys.argv[2:]]
pat = bytes(i % 251 for i in range(251))
if mode == "fnv":  # first 64 B of every 64 KiB of the 32 MiB mapping window
    WIN = 32 * MI
    buf = bytearray((pat * (WIN // 251 + 1))[:WIN])
    for mib in written:
        off = mib * MI
        for i in range(4096):
            buf[off + i] = (off + i) % 249
    h = 1469598103934665603
    for k in range(0, WIN, 65536):
        for b in buf[k:k + 64]:
            h ^= b
            h = (h * 1099511628211) & 0xFFFFFFFFFFFFFFFF
    print(f"{h:016x}")
else:  # sha256 of the whole 256 MiB file
    SIZE = 256 * MI
    buf = bytearray((pat * (SIZE // 251 + 1))[:SIZE])
    for mib in written:
        off = mib * MI
        for i in range(4096):
            buf[off + i] = (off + i) % 249
    print(hashlib.sha256(bytes(buf)).hexdigest())
PY

# --- initramfs A (probe; the RW mapping stays live across every commit) -------
if [[ ! -f $OUT/irfsA.cpio.gz ]]; then
  rm -rf "$OUT/irfsA"; mkdir -p "$OUT/irfsA/bin"
  cp "$(command -v busybox)" "$OUT/irfsA/bin/busybox"
  cat > "$OUT/g23probe.c" <<'C'
#include <fcntl.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <unistd.h>
#define MAPLEN (32*1024*1024)
#define PLEN   4096
#define CHUNK  (1024*1024)
#define FILEMIB 256
static unsigned char *bm;
static int pfd = -1;
static const char *ppath;
/* fnv1a-64 over the first 64 B of every 64 KiB of the mapping — cheap in
   guest, trivial to mirror host-side (oracle.py fnv). */
static uint64_t sample_fnv(void) {
    uint64_t h = 1469598103934665603ULL;
    for (size_t k = 0; k < MAPLEN; k += 65536)
        for (size_t i = 0; i < 64; i++) { h ^= bm[k + i]; h *= 1099511628211ULL; }
    return h;
}
int main(int argc, char **argv) {
    int bfd = open(argv[1], O_RDWR);
    if (bfd < 0) { perror("open big"); return 1; }
    ppath = argv[2];
    bm = mmap(0, MAPLEN, PROT_READ|PROT_WRITE, MAP_SHARED, bfd, 0);
    if (bm == MAP_FAILED) { perror("mmap big"); return 2; }
    char line[32];
    printf("G23_READY\n"); fflush(stdout);
    while (fgets(line, sizeof line, stdin)) {
        char c = line[0];
        if (c == 'W') {                 /* W<mib>: 4 KiB window write at mib */
            size_t mib = (size_t)atoi(line + 1);
            size_t off = mib * CHUNK;
            for (size_t i = 0; i < PLEN; i++) bm[off + i] = (unsigned char)((off + i) % 249);
            msync(bm + off, PLEN, MS_SYNC);
            printf("G23_WROTE_%zu\n", mib); fflush(stdout);
        } else if (c == 'R') {          /* readback through the live mapping */
            printf("G23_MAP_FNV=%016" PRIx64 "\n", sample_fnv()); fflush(stdout);
        } else if (c == 'D') {          /* create plain.bin 256 MiB via FUSE writes */
            pfd = open(ppath, O_CREAT | O_TRUNC | O_RDWR, 0644);
            if (pfd < 0) { perror("open plain"); return 3; }
            unsigned char *buf = malloc(CHUNK);
            for (size_t off = 0; off < (size_t)FILEMIB * CHUNK; off += CHUNK) {
                for (size_t i = 0; i < CHUNK; i++) buf[i] = (unsigned char)((off + i) % 251);
                if (write(pfd, buf, CHUNK) != CHUNK) { perror("write plain"); return 4; }
            }
            free(buf);
            fsync(pfd);
            printf("G23_PLAIN_WRITTEN\n"); fflush(stdout);
        } else if (c == 'P') {          /* P<mib>: 4 KiB FUSE pwrite + fdatasync */
            size_t mib = (size_t)atoi(line + 1);
            size_t off = mib * CHUNK;
            unsigned char pg[PLEN];
            for (size_t i = 0; i < PLEN; i++) pg[i] = (unsigned char)((off + i) % 249);
            if (pwrite(pfd, pg, PLEN, off) != PLEN) { perror("pwrite plain"); return 5; }
            fdatasync(pfd);
            printf("G23_PLAIN_PWROTE_%zu\n", mib); fflush(stdout);
        } else if (c == 'q') {
            return 0;
        }
    }
    return 6;
}
C
  gcc -static -O2 -o "$OUT/irfsA/bin/g23probe" "$OUT/g23probe.c"
  cat > "$OUT/irfsA/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc; mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "G23_FATAL: devtmpfs"
mkdir -p /newroot
mount -t virtiofs -o dax=inode agentvfs /newroot || echo "G23_FATAL: mount rc=$?"
grep " /newroot " /proc/mounts | grep -q "dax=inode" && echo G23_MOUNT_OK || echo G23_MOUNT_MISSING
/bin/g23probe /newroot/big.bin /newroot/plain.bin < /dev/ttyS0
echo G23_PROBE_EXITED
poweroff -f
INIT
  chmod +x "$OUT/irfsA/init"
  (cd "$OUT/irfsA" && find . | cpio -o -H newc --quiet | gzip) > "$OUT/irfsA.cpio.gz"
fi

# --- initramfs B (plain mount, CAS content oracle) ----------------------------
if [[ ! -f $OUT/irfsB.cpio.gz ]]; then
  rm -rf "$OUT/irfsB"; mkdir -p "$OUT/irfsB/bin"
  cp "$(command -v busybox)" "$OUT/irfsB/bin/busybox"
  cat > "$OUT/irfsB/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc; mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "G23_FATAL: devtmpfs"
mkdir -p /newroot
# Plain mount: the fresh daemon serves the committed overlay files through
# the ordinary FUSE read path (committed content is CAS-backed).
mount -t virtiofs agentvfs /newroot || echo "G23_FATAL: mount rc=$?"
echo "G23B_BIG_SHA=$(sha256sum /newroot/big.bin | awk '{print $1}')"
echo "G23B_PLAIN_SHA=$(sha256sum /newroot/plain.bin | awk '{print $1}')"
echo "G23B_SMALL=$(cat /newroot/etc/issue)"
echo G23B_DONE
poweroff -f
INIT
  chmod +x "$OUT/irfsB/init"
  (cd "$OUT/irfsB" && find . | cpio -o -H newc --quiet | gzip) > "$OUT/irfsB.cpio.gz"
fi

write_cfg() { # <dest> <store> <cache> <fc-api-sock>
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
    "attr_timeout_secs": 1.0,
    "fc_api_sock": "$4"
  }
}
JSON
}

start_nydusd() { # <cfg> <vhost-sock> <api-sock> <log> <errlog> <v4:0|1>
  rm -f "$2" "$3"; : > "$4"
  if [[ $6 = 1 ]]; then
    env AGENTVFS_STORE_V4=1 "$NYDUSD" virtiofs --sock "$2" --rlimit-nofile 0 \
      --apisock "$3" --log-file "$4" \
      --config "$1" --bootstrap "$FIX/boot.rafs" < /dev/null > /dev/null 2> "$5" &
  else
    env -u AGENTVFS_STORE_V4 "$NYDUSD" virtiofs --sock "$2" --rlimit-nofile 0 \
      --apisock "$3" --log-file "$4" \
      --config "$1" --bootstrap "$FIX/boot.rafs" < /dev/null > /dev/null 2> "$5" &
  fi
  LAST_PID=$!; PIDS+=("$LAST_PID")
  for _ in $(seq 100); do [[ -S $2 && -S $3 ]] && break; sleep 0.1; done
  if [[ ! -S $2 || ! -S $3 ]]; then
    tail -20 "$4" "$5" >&2 || true
    echo "nydusd never created its sockets" >&2; exit 1
  fi
}

LAST_FC_PID=""; LAST_FC_FD=""
start_fc() { # <api-sock> <serial-log> <fc-log> <stdin-fifo> <id-tag>
  rm -f "$1"; : > "$2" "$3"
  rm -f "$4"; mkfifo "$4"
  exec {LAST_FC_FD}<>"$4"
  FDS+=("$LAST_FC_FD")
  ( cd "$OUT/run" && exec "$FC" --api-sock "$1" --id "gate23-$5-$$" ) \
    <&"$LAST_FC_FD" > "$2" 2> "$3" &
  LAST_FC_PID=$!; PIDS+=("$LAST_FC_PID")
  for _ in $(seq 100); do [[ -S $1 ]] && break; sleep 0.1; done
  [[ -S $1 ]] || { tail -20 "$3" >&2 || true; echo "FC never created $1" >&2; exit 1; }
}

boot_guest() { # <fc-sock> <initrd> <vhost-sock>
  fc_must "$1" PUT /machine-config '{"vcpu_count": 1, "mem_size_mib": 512}'
  fc_must "$1" PUT /boot-source "{
    \"kernel_image_path\": \"$FIXKERNEL\",
    \"initrd_path\": \"$2\",
    \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
  }"
  fc_must "$1" PUT /fs/agentvfs "{
    \"fs_id\": \"agentvfs\",
    \"socket\": \"$3\",
    \"tag\": \"agentvfs\",
    \"dax_window_size_mib\": $WINDOW_MIB
  }"
  fc_must "$1" PUT /actions '{"action_type": "InstanceStart"}'
}

CW=0
checkpoint() { # <api-sock> — POST a checkpoint, set CW (wall ms)
  local t0 t1
  t0=$(date +%s%N)
  call_sock "$1" POST /api/v2/agentvfs/checkpoint
  t1=$(date +%s%N)
  CW=$(( (t1 - t0) / 1000000 ))
}

R=$OUT/run
write_cfg "$R/nydusd-v3.json" "$R/store-v3" "$R/cache-v3" "$R/fc-v3.sock"
write_cfg "$R/nydusd-v4.json" "$R/store-v4" "$R/cache-v4" "$R/fc-v4.sock"
# Restored / oracle daemons re-open the same v4 store but their FC peers are
# the post-restore sockets — fc_api_sock must name the LIVE FC API socket or
# the tracked fetch dies at connect (the first run's t8c failure).
write_cfg "$R/nydusd-v4r.json" "$R/store-v4" "$R/cache-v4" "$R/fc-v4r.sock"
write_cfg "$R/nydusd-v4c.json" "$R/store-v4" "$R/cache-v4" "$R/fc-v4o.sock"

log "boot both probe guests (v3 + v4 arms share the fixture, stores separate)"
start_nydusd "$R/nydusd-v3.json" "$R/vhost-v3.sock" "$R/api-v3.sock" "$R/nydusd-v3.log" "$R/nydusd-v3.err" 0
P_NY3=$LAST_PID
start_fc "$R/fc-v3.sock" "$R/guest-v3.log" "$R/fc-v3.log" "$R/fifo-v3" v3
P_FC3=$LAST_FC_PID
boot_guest "$R/fc-v3.sock" "$OUT/irfsA.cpio.gz" "$R/vhost-v3.sock"
start_nydusd "$R/nydusd-v4.json" "$R/vhost-v4.sock" "$R/api-v4.sock" "$R/nydusd-v4.log" "$R/nydusd-v4.err" 1
P_NY4=$LAST_PID
start_fc "$R/fc-v4.sock" "$R/guest-v4.log" "$R/fc-v4.log" "$R/fifo-v4" v4
P_FC4=$LAST_FC_PID
boot_guest "$R/fc-v4.sock" "$OUT/irfsA.cpio.gz" "$R/vhost-v4.sock"

for arm in v3 v4; do
  wait_grep "$R/guest-$arm.log" G23_MOUNT_ 60 || { tail -40 "$R/guest-$arm.log" >&2; exit 1; }
done
M3=$(grep -c G23_MOUNT_OK "$R/guest-v3.log" || true); M4=$(grep -c G23_MOUNT_OK "$R/guest-v4.log" || true)
[[ $M3 = 1 && $M4 = 1 ]] && ok t0_mount "(both arms mounted -o dax=inode)" \
  || bad t0_mount "(v3=$M3 v4=$M4)"
for arm in v3 v4; do
  wait_grep "$R/guest-$arm.log" G23_READY 60 || { tail -40 "$R/guest-$arm.log" >&2; echo "probe $arm never ready" >&2; exit 1; }
done

log "t1: baseline commit on both arms — nothing mapped-dirty yet"
checkpoint "$R/api-v3.sock"; I0_3=$CW; ING3=$(jget "$RESP_BODY" ingested)
checkpoint "$R/api-v4.sock"; I0_4=$CW; ING4=$(jget "$RESP_BODY" ingested)
[[ $ING3 == 0 && $ING4 == 0 ]] \
  && ok t1_baseline_commit "(ingested=0 both arms; walls ${I0_3}/${I0_4} ms)" \
  || bad t1_baseline_commit "(v3 ingested=$ING3 v4 ingested=$ING4)"

log "t2: guest creates plain.bin (256 MiB through the FUSE write path) + commit"
for arm in v3 v4; do
  echo D > "$R/fifo-$arm"
  wait_grep "$R/guest-$arm.log" G23_PLAIN_WRITTEN 300 || { tail -20 "$R/guest-$arm.log" >&2; echo "plain write on $arm never landed" >&2; exit 1; }
done
checkpoint "$R/api-v3.sock"
[[ $RESP_CODE == 2* ]] || { echo "t2 v3 checkpoint -> $RESP_CODE: $RESP_BODY" >&2; exit 1; }
checkpoint "$R/api-v4.sock"
[[ $RESP_CODE == 2* ]] || { echo "t2 v4 checkpoint -> $RESP_CODE: $RESP_BODY" >&2; exit 1; }
ok t2_plain_create_commit "(256 MiB FUSE-written file committed on both arms)"

log "t2b: staged-commit walls (RECORDED — v4 skips the pass-2 pack re-read)"
PW3=(); PW4=()
for n in 0 1; do
  echo "P$n" > "$R/fifo-v3"; wait_grep "$R/guest-v3.log" "G23_PLAIN_PWROTE_$n" 60 || exit 1
  checkpoint "$R/api-v3.sock"; PW3+=("$CW")
  echo "P$n" > "$R/fifo-v4"; wait_grep "$R/guest-v4.log" "G23_PLAIN_PWROTE_$n" 60 || exit 1
  checkpoint "$R/api-v4.sock"; PW4+=("$CW")
done
ok t2b_staged_commit_walls "(recorded: v3 ${PW3[0]}/${PW3[1]} ms vs v4 ${PW4[0]}/${PW4[1]} ms — pass-2 removal rides the §4f band, no bar)"

log "t3: warmup W(0) — the FIRST commit already splices on v4: copy_up minted the chunked manifest (the predecessor) at the W0 fault"
echo W0 > "$R/fifo-v3"; wait_grep "$R/guest-v3.log" G23_WROTE_0 300 || { echo "v3 W0 never landed (copy-up?)" >&2; exit 1; }
checkpoint "$R/api-v3.sock"
TRACKED3=$(jget "$RESP_BODY" dax_tracked); ING3=$(jget "$RESP_BODY" ingested)
echo W0 > "$R/fifo-v4"; wait_grep "$R/guest-v4.log" G23_WROTE_0 300 || { echo "v4 W0 never landed (copy-up?)" >&2; exit 1; }
checkpoint "$R/api-v4.sock"
TRACKED4=$(jget "$RESP_BODY" dax_tracked); ING4=$(jget "$RESP_BODY" ingested)
RU4=$(jget "$RESP_BODY" dax_ranged_reused); RH4=$(jget "$RESP_BODY" dax_ranged_rehashed)
H3_0=$("$STORE_DUMP" "$R/store-v3" --stat /big.bin | grep -o 'hash=[0-9a-f]*' | cut -d= -f2)
H4_0=$("$STORE_DUMP" "$R/store-v4" --stat /big.bin | grep -o 'hash=[0-9a-f]*' | cut -d= -f2)
# v3 keeps the whole-file pass (identity v3 declines the splice); v4 splices
# against the manifest copy_up wrote at the fault — one 4 KiB page in one
# 1 MiB chunk of 256.
[[ ( $TRACKED3 == "True" || $TRACKED3 == "true" ) && $ING3 == 1 && -n $H3_0 ]] \
  && [[ ( $TRACKED4 == "True" || $TRACKED4 == "true" ) && $ING4 == 1 && ${RU4:-x} == 255 && ${RH4:-x} == 1 && -n $H4_0 ]] \
  && ok t3_warmup_splice_on_copyup_manifest "(v3 whole-file (0/0); v4 reused=255 rehashed=1 at the FIRST commit — copy_up's chunked manifest is the predecessor; tracked both)" \
  || bad t3_warmup_splice_on_copyup_manifest "(v3 tracked=$TRACKED3 ing=$ING3; v4 tracked=$TRACKED4 ing=$ING4 reused=$RU4 rehashed=$RH4 — want v3 0/0, v4 255/1)"

log "t4/t5: measured cycles at 4/8/12 MiB, order-alternated (v3v4, v4v3, v3v4)"
CV3=(); CV4=()
for i in 1 2 3; do
  mib=$((i * 4))
  if (( i % 2 == 1 )); then ORDER="v3 v4"; else ORDER="v4 v3"; fi
  for arm in $ORDER; do
    echo "W$mib" > "$R/fifo-$arm"
    wait_grep "$R/guest-$arm.log" "G23_WROTE_$mib" 60 || { echo "$arm W$mib never landed" >&2; exit 1; }
    checkpoint "$R/api-$arm.sock"
    [[ $RESP_CODE == 2* ]] || { echo "cycle $i $arm checkpoint -> $RESP_CODE" >&2; exit 1; }
    if [[ $arm = v3 ]]; then
      CV3+=("$CW")
      RU=$(jget "$RESP_BODY" dax_ranged_reused); RH=$(jget "$RESP_BODY" dax_ranged_rehashed)
      TR=$(jget "$RESP_BODY" dax_tracked); IG=$(jget "$RESP_BODY" ingested)
      [[ ${RU:-x} == 0 && ${RH:-x} == 0 && ( $TR == "True" || $TR == "true" ) && $IG == 1 ]] || {
        bad t5_v3_whole_file_fallback "(cycle $i: v3 reused=$RU rehashed=$RH tracked=$TR ingested=$IG — the decline must be version-driven)"; }
    else
      CV4+=("$CW")
      RU=$(jget "$RESP_BODY" dax_ranged_reused); RH=$(jget "$RESP_BODY" dax_ranged_rehashed)
      IG=$(jget "$RESP_BODY" ingested)
      if [[ $i = 1 ]]; then
        [[ ${RU:-x} == 255 && ${RH:-x} == 1 && $IG == 1 ]] \
          && ok t4_ranged_splice_oracle "(v4 cycle 1: reused=255 rehashed=1 ingested=1 — 4 KiB dirty in one 1 MiB chunk of 256; wall ${CW} ms)" \
          || bad t4_ranged_splice_oracle "(v4 cycle 1: reused=$RU rehashed=$RH ingested=$IG body=$RESP_BODY)"
      else
        [[ ${RU:-x} == 255 && ${RH:-x} == 1 && $IG == 1 ]] || {
          bad t4b_splice_steady "(v4 cycle $i: reused=$RU rehashed=$RH ingested=$IG)"; }
      fi
      if [[ $i = 3 ]]; then RC4=$(jget "$RESP_BODY" root); fi
    fi
  done
done
# t5 passes iff no cycle flagged it above (the bad() inside the loop is the only failure path)
if [[ " $seen " != *" t5_v3_whole_file_fallback "* ]]; then
  ok t5_v3_whole_file_fallback "(v3 cycles: tracked=true ingested=1 reused=0 rehashed=0 ×3 — whole-file pass kept by the version, not the tracking)"
fi
if [[ " $seen " != *" t4b_splice_steady "* ]]; then
  ok t4b_splice_steady "(v4 cycles 2-3: reused=255 rehashed=1 — the splice is steady-state)"
fi
[[ -n ${RC4:-} ]] || { echo "no cycle-3 root captured" >&2; exit 1; }

log "t6: idle commits — bitmap-clean skip + the A/B fixed-cost measure"
checkpoint "$R/api-v3.sock"; IV3=$CW
checkpoint "$R/api-v4.sock"; IV4=$CW
SKIP=$(jget "$RESP_BODY" dax_skipped_clean); ING=$(jget "$RESP_BODY" ingested)
[[ $ING == 0 && ${SKIP:-0} -ge 1 ]] \
  && ok t6_idle_skip "(v4 idle: ingested=0 skipped_clean=$SKIP; idle walls v3=${IV3} ms v4=${IV4} ms)" \
  || bad t6_idle_skip "(v4 idle: ingested=$ING skipped=$SKIP)"

log "ab: the pre-registered decision cell"
CV3M=$(med3 "${CV3[@]}"); CV4M=$(med3 "${CV4[@]}")
V3E=$((CV3M - IV3)); V4E=$((CV4M - IV4))
echo "G23_AB v3_cycles=${CV3[*]} idle=$IV3 v4_cycles=${CV4[*]} idle=$IV4 -> over-idle v3=${V3E} ms v4=${V4E} ms"
if [[ $V3E -ge 20 ]]; then
  ok ab_hash_pass_floor "(v3 whole-file pass costs ${V3E} ms over idle (>= 20 ms floor — the comparison is not noise-bound))"
else
  bad ab_hash_pass_floor "(v3 over-idle ${V3E} ms < 20 ms — the hash pass is not hot at this size; INCONCLUSIVE, not a ship)"
fi
# ship bar: V4E <= 5% of V3E + 5 ms (integer: V4E*100 <= 5*V3E + 500)
if [[ $((V4E * 100)) -le $((5 * V3E + 500)) ]]; then
  ok ab_ranged_ship_bar "(v4 over-idle ${V4E} ms <= 5% x ${V3E} ms + 5 ms — commit wall scales with dirty bytes, not file size)"
else
  bad ab_ranged_ship_bar "(v4 over-idle ${V4E} ms > 5% x ${V3E} ms + 5 ms — the v3 whole-file arm wins; land gated-off per the spec kill bar)"
fi

log "v3 arm done — killing its guest and daemon"
kill_pid "$P_FC3"; PIDS=("${PIDS[@]/$P_FC3}")
kill_pid "$P_NY3"; PIDS=("${PIDS[@]/$P_NY3}")

log "t7: W(16) uncommitted, rollback to the cycle-3 root under the SAME live mapping"
echo W16 > "$R/fifo-v4"; wait_grep "$R/guest-v4.log" G23_WROTE_16 60 || { echo "W16 never landed" >&2; exit 1; }
call_sock "$R/api-v4.sock" POST /api/v2/agentvfs/rollback "{\"root\": \"$RC4\"}"
[[ $RESP_CODE == 2* ]] || { echo "rollback -> $RESP_CODE: $RESP_BODY" >&2; exit 1; }
sleep 1.5   # attr_timeout is 1.0 s — let the post-rollback fstat revalidate
echo R > "$R/fifo-v4"
wait_grep "$R/guest-v4.log" G23_MAP_FNV 60 || { echo "no post-rollback read" >&2; exit 1; }
FNV=$(grep -o 'G23_MAP_FNV=[0-9a-f]*' "$R/guest-v4.log" | tail -1 | cut -d= -f2)
WANT=$(python3 "$OUT/oracle.py" fnv 0 4 8 12)
[[ $FNV == "$WANT" ]] \
  && ok t7_rollback_live_mapping "(the live window mapping serves rolled-back bytes — 16 MiB page reverted, {0,4,8,12} intact)" \
  || bad t7_rollback_live_mapping "($FNV != $WANT)"

log "t8: snapshot -> kill -> fresh daemon + FC -> writable re-map -> post-restore splice"
fc_must "$R/fc-v4.sock" PATCH /vm '{"state": "Paused"}'
fc_must "$R/fc-v4.sock" PUT /snapshot/create "{
  \"snapshot_path\": \"$R/snap.vmstate\",
  \"mem_file_path\": \"$R/snap.mem\",
  \"snapshot_type\": \"Full\"
}"
[[ -s $R/snap.vmstate && -s $R/snap.mem ]] || { echo "snapshot files missing" >&2; exit 1; }
kill_pid "$P_FC4"; PIDS=("${PIDS[@]/$P_FC4}")
kill_pid "$P_NY4"; PIDS=("${PIDS[@]/$P_NY4}")

start_nydusd "$R/nydusd-v4r.json" "$R/vhost-v4.sock" "$R/api-v4b.sock" "$R/nydusd-v4b.log" "$R/nydusd-v4b.err" 1
P_NY4=$LAST_PID
start_fc "$R/fc-v4r.sock" "$R/guest-v4r.log" "$R/fc-v4r.log" "$R/fifo-v4r" v4r
P_FC4=$LAST_FC_PID
call_sock "$R/fc-v4r.sock" PUT /snapshot/load "{
  \"snapshot_path\": \"$R/snap.vmstate\",
  \"mem_backend\": { \"backend_path\": \"$R/snap.mem\", \"backend_type\": \"File\" },
  \"resume_vm\": true
}"
[[ $RESP_CODE == 2* ]] || { echo "snapshot/load -> $RESP_CODE: $RESP_BODY" >&2; tail -20 "$R/fc-v4r.log" >&2; exit 1; }
REMAP=$(grep -o 're-established [0-9]* DAX mappings ([0-9]* writable)' "$R/nydusd-v4b.log" | head -1) || REMAP=""
WNUM=$(grep -o '([0-9]* writable)' "$R/nydusd-v4b.log" | head -1 | tr -dc 0-9) || WNUM=""
[[ -n $REMAP && ${WNUM:-0} -ge 1 ]] \
  && ok t8_restore_writable "($REMAP)" \
  || bad t8_restore_writable "(no writable re-map in the restored daemon log)"
echo R > "$R/fifo-v4r"
wait_grep "$R/guest-v4r.log" G23_MAP_FNV 60 || { echo "no post-restore read" >&2; exit 1; }
FNV=$(grep -o 'G23_MAP_FNV=[0-9a-f]*' "$R/guest-v4r.log" | tail -1 | cut -d= -f2)
[[ $FNV == "$WANT" ]] \
  && ok t8b_restore_content "(post-restore window read == rolled-back composition — scratch re-materialized from CAS, re-mapped RW)" \
  || bad t8b_restore_content "($FNV != $WANT)"
echo W20 > "$R/fifo-v4r"; wait_grep "$R/guest-v4r.log" G23_WROTE_20 60 || { echo "W20 never landed" >&2; exit 1; }
checkpoint "$R/api-v4b.sock"
RU=$(jget "$RESP_BODY" dax_ranged_reused); RH=$(jget "$RESP_BODY" dax_ranged_rehashed)
[[ ${RU:-x} == 255 && ${RH:-x} == 1 ]] \
  && ok t8c_post_restore_splice "(post-restore W(20)+commit splices: reused=255 rehashed=1 — ranged path survives restore)" \
  || bad t8c_post_restore_splice "(reused=$RU rehashed=$RH body=$RESP_BODY)"

log "t9: fresh daemon — scratch wiped; plain-mount oracle guest"
kill_pid "$P_FC4"; PIDS=("${PIDS[@]/$P_FC4}")
kill_pid "$P_NY4"; PIDS=("${PIDS[@]/$P_NY4}")
start_nydusd "$R/nydusd-v4c.json" "$R/vhost-v4.sock" "$R/api-v4c.sock" "$R/nydusd-v4c.log" "$R/nydusd-v4c.err" 1
P_NY4=$LAST_PID
SC_LEFT=$(ls -A "$R/store-v4/dax-scratch" 2>/dev/null | wc -l) || SC_LEFT=0
[[ $SC_LEFT = 0 ]] \
  && ok t9_scratch_wiped "(mount wiped dax-scratch/ — orphan scratches never re-adopted)" \
  || bad t9_scratch_wiped "($SC_LEFT scratch files left after fresh mount)"
start_fc "$R/fc-v4o.sock" "$R/guest-v4o.log" "$R/fc-v4o.log" "$R/fifo-v4o" v4o
P_FC4=$LAST_FC_PID
boot_guest "$R/fc-v4o.sock" "$OUT/irfsB.cpio.gz" "$R/vhost-v4.sock"
wait_grep "$R/guest-v4o.log" G23B_DONE 300 || { tail -40 "$R/guest-v4o.log" >&2; echo "oracle guest never finished" >&2; exit 1; }
GB=$(grep -o 'G23B_BIG_SHA=[0-9a-f]*' "$R/guest-v4o.log" | head -1 | cut -d= -f2)
WANT_BIG=$(python3 "$OUT/oracle.py" sha 0 4 8 12 20)
[[ $GB == "$WANT_BIG" ]] \
  && ok t9b_content_oracle_big "(fresh daemon serves the exact {0,4,8,12,20}-spliced big.bin from CAS)" \
  || bad t9b_content_oracle_big "($GB != $WANT_BIG)"
GP=$(grep -o 'G23B_PLAIN_SHA=[0-9a-f]*' "$R/guest-v4o.log" | head -1 | cut -d= -f2)
WANT_PLAIN=$(python3 "$OUT/oracle.py" sha 0 1)
[[ $GP == "$WANT_PLAIN" ]] \
  && ok t9c_content_oracle_plain "(plain.bin == {0,1}-spliced FUSE-written content — the staged path agrees)" \
  || bad t9c_content_oracle_plain "($GP != $WANT_PLAIN)"
grep -q 'G23B_SMALL=agentvfs g23 small' "$R/guest-v4o.log" \
  && ok t9d_small_file "(etc/issue intact)" \
  || bad t9d_small_file "($(grep -o 'G23B_SMALL=.*' "$R/guest-v4o.log" | head -1))"
V3F=$(cat "$R/store-v3/version"); V4F=$(cat "$R/store-v4/version")
[[ $V3F == 2 && $V4F == 4 ]] \
  && ok t9e_store_versions "(store-v3 version=\"2\\n\", store-v4 version=\"4\\n\" — identity mode is the version-file property)" \
  || bad t9e_store_versions "(v3='$V3F' v4='$V4F')"

log "cross-cut: no v1 decline lines, no leftovers"
if grep -qE 'DAX (write mapping|base-file mutation) declined' "$R"/nydusd-*.log; then
  bad no_decline_log "(a v1-style decline fired — see $R/nydusd-*.log)"
else
  ok no_decline_log "(no DAX decline logged anywhere in the run)"
fi
kill_pid "$P_FC4"; PIDS=("${PIDS[@]/$P_FC4}")
kill_pid "$P_NY4"; PIDS=("${PIDS[@]/$P_NY4}")
sleep 1
if pgrep -f "gate23-.*-$$" >/dev/null; then
  bad leftover_processes "(gate23 processes remain)"; pgrep -af "gate23-.*-$$" >&2
else
  ok leftover_processes "(none)"
fi

summary
[[ $fail = 0 ]]
