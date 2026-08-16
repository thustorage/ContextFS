#!/usr/bin/env bash
# gate22: exact DAX-window dirty tracking (Phase 22 — KVM dirty logging on
# the window memslot, exposed by the Firecracker fork as
# GET /vm/dax-window-dirty; consumed by the daemon's commit-time scratch
# ingestion when the mount config names "fc_api_sock").
#
# Phase 21's dirty bit is potential-based: any WRITE-mapping grant marks the
# whole scratch dirty until the next commit, and (the re-dirty gap) a window
# write through a STILL-LIVE mapping after a commit re-set nothing. With the
# bitmap wired:
#   T1 baseline commit before any fault: nothing mapped, nothing ingested.
#   T2 a window write through a live mapping is attributed page-exact:
#      ingested=1, dax_dirty_pages >= 1, the committed content hash moves.
#   T2B an idle commit after the ingest: the mapping is still live but the
#      bitmap is clean — the scratch is skipped without a read
#      (dax_tracked=true, ingested=0, skipped_clean>=1), wall stays small.
#   T3 the re-dirty gap is closed: a SECOND window write through the same
#      still-live mapping (no new FUSE op, no new grant) is ingested by the
#      next commit — Phase 21 skipped exactly this case.
#   T4 content oracle: a fresh daemon + plain-mount guest reads back the
#      exact B-over-A, C-over-original byte composition from CAS.
# gate21 (unchanged, no fc_api_sock) remains the conservative-fallback net;
# gate13's absolute bars catch any guest-visible write-throughput regression
# from KVM dirty logging's write-protect cost.
#
# Exit 0 iff every check passes. Host must be otherwise idle (FC + KVM).
OUT=${OUT:-/tmp/p22-gate}

set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
FC=${FC:-$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker}
NYDUSD=${NYDUSD:-$ROOT/target/release/nydusd}
NYDUS_IMAGE=${NYDUS_IMAGE:-$ROOT/thirdparty/nydus/target/debug/nydus-image}
STORE_DUMP=${STORE_DUMP:-$ROOT/target/release/store_dump}
if [[ -z ${G22_KERNEL:-} ]] && [[ -f /mnt/disk/agentstate/fc-fixture/vmlinuz-dax ]]; then
  FIXKERNEL=/mnt/disk/agentstate/fc-fixture/vmlinuz-dax
else
  FIXKERNEL=${G22_KERNEL:-/mnt/disk/agentstate/fc-fixture/vmlinuz}
fi
WINDOW_MIB=${G22_WINDOW_MIB:-512}

pass=0; fail=0; seen=""
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE22_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE22_FAIL $1${2:+ $2}"; }
summary() { echo "GATE22_SUMMARY pass=$pass fail=$fail checks:${seen}"; }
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

# --- fixture: big.bin (3 MiB) + a small file ---------------------------------
FIX=$OUT/fixture
if [[ ! -f $FIX/boot.rafs ]]; then
  log "gate22: building fixture"
  rm -rf "$FIX"; mkdir -p "$FIX/rootfs/etc" "$FIX/blobs"
  python3 - "$FIX/rootfs/big.bin" <<'PY'
import sys
with open(sys.argv[1], "wb") as f:
    f.write(bytes(i % 251 for i in range(3 * 1024 * 1024)))
PY
  echo "agentvfs g22 small" > "$FIX/rootfs/etc/issue"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$FIX/boot.rafs" -D "$FIX/blobs" \
    --compressor none "$FIX/rootfs" >/dev/null
fi

# --- host oracle: sha256 of original big.bin with B at [0,4K) and C at
#     [1 MiB, 1 MiB+4K) spliced in (the exact writes the probe makes) ---------
read -r SHA_BC < <(python3 - <<'PY'
import hashlib
MI = 1024 * 1024
content = bytearray(bytes(i % 251 for i in range(3 * MI)))
for i in range(4096):
    content[i] = i % 241
for i in range(4096):
    content[MI + i] = (MI + i) % 229
print(hashlib.sha256(bytes(content)).hexdigest())
PY
)

# --- initramfs A (probe-driven; mapping stays LIVE across every commit) ------
if [[ ! -f $OUT/irfsA.cpio.gz ]]; then
  rm -rf "$OUT/irfsA"; mkdir -p "$OUT/irfsA/bin"
  cp "$(command -v busybox)" "$OUT/irfsA/bin/busybox"
  cat > "$OUT/g22probe.c" <<'C'
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <unistd.h>
#define MAPLEN (2*1024*1024)
#define BLEN   4096
#define COFF   (1024*1024)
#define CLEN   4096
/* One RW MAP_SHARED mapping of big.bin, kept live for the whole run; the
   command loop on the serial console makes writes WITHOUT any further FUSE
   op — exactly the Phase 21 re-dirty-gap shape. */
int main(int argc, char **argv) {
    int bfd = open(argv[1], O_RDWR);
    if (bfd < 0) { perror("open big"); return 1; }
    unsigned char *bm = mmap(0, MAPLEN, PROT_READ|PROT_WRITE, MAP_SHARED, bfd, 0);
    if (bm == MAP_FAILED) { perror("mmap big"); return 2; }
    char line[16];
    printf("G22_READY\n"); fflush(stdout);
    while (fgets(line, sizeof line, stdin)) {
        char c = line[0];
        if (c == 'B') {
            for (size_t i = 0; i < BLEN; i++) bm[i] = (unsigned char)(i % 241);
            msync(bm, BLEN, MS_SYNC);
            printf("G22_WROTE_B\n"); fflush(stdout);
        } else if (c == 'C') {
            for (size_t i = 0; i < CLEN; i++) bm[COFF + i] = (unsigned char)((COFF + i) % 229);
            msync(bm + COFF, CLEN, MS_SYNC);
            printf("G22_WROTE_C\n"); fflush(stdout);
        } else if (c == 'q') {
            return 0;
        }
    }
    return 6;
}
C
  gcc -static -O2 -o "$OUT/irfsA/bin/g22probe" "$OUT/g22probe.c"
  cat > "$OUT/irfsA/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc; mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "G22_FATAL: devtmpfs"
mkdir -p /newroot
mount -t virtiofs -o dax=inode agentvfs /newroot || echo "G22_FATAL: mount rc=$?"
grep " /newroot " /proc/mounts | grep -q "dax=inode" && echo G22_MOUNT_OK || echo G22_MOUNT_MISSING
/bin/g22probe /newroot/big.bin < /dev/ttyS0
echo G22_PROBE_EXITED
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
mount -t devtmpfs devtmpfs /dev || echo "G22_FATAL: devtmpfs"
mkdir -p /newroot
# Plain mount: the fresh daemon serves the committed overlay files through
# the ordinary FUSE read path (committed content is CAS-backed).
mount -t virtiofs agentvfs /newroot || echo "G22_FATAL: mount rc=$?"
echo "G22B_BIG_SHA=$(sha256sum /newroot/big.bin | awk '{print $1}')"
echo "G22B_SMALL=$(cat /newroot/etc/issue)"
echo G22B_DONE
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
  ( cd "$OUT/run" && exec "$FC" --api-sock "$1" --id "gate22-$$" ) \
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

checkpoint() { # <api-sock> — POST a checkpoint, set CW (wall ms)
  local t0 t1
  t0=$(date +%s%N)
  call_sock "$1" POST /api/v2/agentvfs/checkpoint
  t1=$(date +%s%N)
  CW=$(( (t1 - t0) / 1000000 ))
}

R=$OUT/run
write_cfg "$R/nydusd.json" "$R/store" "$R/cache" "$R/fc.sock"

log "boot guest A; the probe's RW mapping stays live across all commits"
start_nydusd "$R/nydusd.json" "$R/vhost.sock" "$R/api.sock" "$R/nydusd.log" "$R/nydusd.err"
P_NY=$LAST_PID
start_fc "$R/fc.sock" "$R/guest.log" "$R/fc.log" "$R/fifo"
P_FC=$LAST_FC_PID
boot_guest "$R/fc.sock" "$OUT/irfsA.cpio.gz"

wait_grep "$R/guest.log" G22_MOUNT_ 60 || { tail -40 "$R/guest.log" >&2; exit 1; }
grep -q G22_MOUNT_OK "$R/guest.log" && ok t0_mount "(guest mounted -o dax=inode)" \
  || bad t0_mount "(dax=inode missing)"
wait_grep "$R/guest.log" G22_READY 60 || { tail -40 "$R/guest.log" >&2; echo "probe never ready" >&2; exit 1; }

log "T1: baseline commit — no fault yet, nothing to ingest"
checkpoint "$R/api.sock"
[[ $RESP_CODE == 2* ]] || { echo "T1 checkpoint -> $RESP_CODE: $RESP_BODY" >&2; exit 1; }
ING=$(jget "$RESP_BODY" ingested)
[[ $ING == 0 ]] \
  && ok t1_baseline_commit "(ingested=0 — no fault before the first touch; wall ${CW} ms)" \
  || bad t1_baseline_commit "(ingested=$ING body=$RESP_BODY)"
# The baseline commit also mints the ref; the pristine big.bin hash is read
# from it (nothing was ingested, so this is the base entry's content).
H0=$("$STORE_DUMP" "$R/store" --stat /big.bin | grep -o 'hash=[0-9a-f]*' | cut -d= -f2)
[[ -n $H0 ]] || { echo "baseline hash missing" >&2; exit 1; }

log "T2: 4 KiB window write through the live mapping — attributed ingest"
echo B > "$R/fifo"
wait_grep "$R/guest.log" G22_WROTE_B 60 || { tail -30 "$R/guest.log" >&2; echo "B never landed" >&2; exit 1; }
checkpoint "$R/api.sock"
[[ $RESP_CODE == 2* ]] || { echo "T2 checkpoint -> $RESP_CODE: $RESP_BODY" >&2; exit 1; }
TRACKED=$(jget "$RESP_BODY" dax_tracked)
ING=$(jget "$RESP_BODY" ingested)
PAGES=$(jget "$RESP_BODY" dax_dirty_pages)
H1=$("$STORE_DUMP" "$R/store" --stat /big.bin | grep -o 'hash=[0-9a-f]*' | cut -d= -f2)
[[ $TRACKED == "True" || $TRACKED == "true" ]] && [[ $ING == 1 && ${PAGES:-0} -ge 1 && -n $H1 && $H1 != "$H0" ]] \
  && ok t2_attributed_ingest "(tracked ingested=1 dirty_pages=$PAGES hash $H0 -> $H1; wall ${CW} ms)" \
  || bad t2_attributed_ingest "(tracked=$TRACKED ingested=$ING pages=$PAGES hash=$H1 body=$RESP_BODY)"

log "T2B: idle commit on the still-live mapping — bitmap-clean skip"
checkpoint "$R/api.sock"
[[ $RESP_CODE == 2* ]] || { echo "T2B checkpoint -> $RESP_CODE: $RESP_BODY" >&2; exit 1; }
TRACKED=$(jget "$RESP_BODY" dax_tracked)
ING=$(jget "$RESP_BODY" ingested)
SKIP=$(jget "$RESP_BODY" dax_skipped_clean)
[[ $TRACKED == "True" || $TRACKED == "true" ]] && [[ $ING == 0 ]] && [[ ${SKIP:-0} -ge 1 ]] \
  && ok t2b_idle_skip "(tracked ingested=0 skipped_clean=$SKIP — live mapping, clean bitmap)" \
  || bad t2b_idle_skip "(tracked=$TRACKED ingested=$ING skipped=$SKIP body=$RESP_BODY)"
[[ $CW -lt 500 ]] \
  && ok t2b_idle_wall "(${CW} ms < 500 ms — idle commit is a tree serialization only)" \
  || bad t2b_idle_wall "(${CW} ms >= 500 ms)"

log "T3: second window write through the SAME still-live mapping — the Phase 21 gap"
echo C > "$R/fifo"
wait_grep "$R/guest.log" G22_WROTE_C 60 || { echo "C never landed" >&2; exit 1; }
checkpoint "$R/api.sock"
[[ $RESP_CODE == 2* ]] || { echo "T3 checkpoint -> $RESP_CODE: $RESP_BODY" >&2; exit 1; }
ING=$(jget "$RESP_BODY" ingested)
PAGES=$(jget "$RESP_BODY" dax_dirty_pages)
H2=$("$STORE_DUMP" "$R/store" --stat /big.bin | grep -o 'hash=[0-9a-f]*' | cut -d= -f2)
[[ $ING == 1 && ${PAGES:-0} -ge 1 && -n $H2 && $H2 != "$H1" ]] \
  && ok t3_redirty_gap_closed "(no new grant, still ingested=1 pages=$PAGES — Phase 21 skipped this)" \
  || bad t3_redirty_gap_closed "(ingested=$ING pages=$PAGES hash=$H2 body=$RESP_BODY)"

log "T4: fresh daemon + plain-mount guest — CAS serves the exact B|C composition"
kill_pid "$P_FC"; PIDS=("${PIDS[@]/$P_FC}")
kill_pid "$P_NY"; PIDS=("${PIDS[@]/$P_NY}")
start_nydusd "$R/nydusd.json" "$R/vhost.sock" "$R/api2.sock" "$R/nydusd2.log" "$R/nydusd2.err"
P_NY=$LAST_PID
start_fc "$R/fc2.sock" "$R/guest2.log" "$R/fc2.log" "$R/fifo2"
P_FC=$LAST_FC_PID
boot_guest "$R/fc2.sock" "$OUT/irfsB.cpio.gz"
wait_grep "$R/guest2.log" G22B_DONE 120 || { tail -40 "$R/guest2.log" >&2; echo "guest B never finished" >&2; exit 1; }
GB=$(grep -o 'G22B_BIG_SHA=[0-9a-f]*' "$R/guest2.log" | head -1 | cut -d= -f2)
[[ $GB == "$SHA_BC" ]] \
  && ok t4_content_oracle "(fresh daemon serves B-at-0|C-at-1MiB over pristine from CAS)" \
  || bad t4_content_oracle "($GB != $SHA_BC)"
grep -q 'G22B_SMALL=agentvfs g22 small' "$R/guest2.log" \
  && ok t4_small_file "(etc/issue intact)" \
  || bad t4_small_file "($(grep -o 'G22B_SMALL=.*' "$R/guest2.log" | head -1))"

log "cross-cut: no v1 decline lines, no leftovers"
if grep -qE 'DAX (write mapping|base-file mutation) declined' "$R"/nydusd*.log; then
  bad no_decline_log "(a v1-style decline fired — see $R/nydusd*.log)"
else
  ok no_decline_log "(no DAX decline logged anywhere in the run)"
fi
kill_pid "$P_FC"; PIDS=("${PIDS[@]/$P_FC}")
kill_pid "$P_NY"; PIDS=("${PIDS[@]/$P_NY}")
sleep 1
if pgrep -f "gate22-$$" >/dev/null; then
  bad leftover_processes "(gate22 processes remain)"; pgrep -af "gate22-$$" >&2
else
  ok leftover_processes "(none)"
fi

summary
[[ $fail = 0 ]]
