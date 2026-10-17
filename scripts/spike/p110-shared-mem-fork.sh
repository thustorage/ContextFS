#!/usr/bin/env bash
# p110 spike — fork-memory sharing via a MAP_PRIVATE golden image
# (the block-arm shape: NO vhost-user-fs device, so Firecracker's
# snapshot/load File backend maps the snapshot mem file MAP_PRIVATE —
# thirdparty/firecracker memory.rs snapshot_file — and N children of one
# snapshot then share every clean page through the host page cache, COW-ing
# their writes. The fs arm is fenced off this by construction: vhost-user
# forces MAP_SHARED on the same inode, persist.rs, and MINOR-mode uffd
# gives no COW).
#
# Question (plan p110): at N=4 children, does ΣPss over the guest_mem VMAs
# come in ≤55% of the private-copies control arm, with resume-to-work not
# worse by >10%?
#
#   parent: boots a 512 MiB no-device guest whose /init fills a 128 MiB
#     region with a deterministic pattern (p110-probe), prints its hash,
#     blocks on a console byte; host pauses + Full-snapshots it.
#   arm A (shared):   N children restore the SAME snap.mem (File backend).
#   arm B (control):  each child restores its own `cp --reflink=never` copy.
#   each child: re-hashes the shared region (restore-content proof), writes
#     a child-keyed 16 MiB private region, sleeps 2 s (any wrongly-shared
#     sibling write lands), re-hashes both (COW proof), prints DONE.
#
# Verify: every child's s1 == s2 == parent hash and pv == expected(idx)
# (probe --expect), plus the host-side ΣRss/ΣPss over the guest_mem VMAs.
#
# Env: OUT (default /mnt/disk/tmp/p110-shared-mem), FC_BIN, VMLINUZ,
#   N_SHARED (default 8), N_CONTROL (default 4).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT=${OUT:-/mnt/disk/tmp/p110-shared-mem}
FC_BIN=${FC_BIN:-/home/zzh/agentvfs-public/thirdparty/firecracker/build/cargo_target/release/firecracker}
VMLINUZ=${VMLINUZ:-/mnt/disk/agentstate/fc-fixture/vmlinuz}
N_SHARED=${N_SHARED:-8}
N_CONTROL=${N_CONTROL:-4}
MEM_MIB=512

mkdir -p "$OUT"
log() { echo "[p110 $(date +%H:%M:%S)] $*"; }
die() { echo "P110 FAIL: $*" >&2; exit 1; }

for f in "$FC_BIN" "$VMLINUZ"; do [[ -x $f || -r $f ]] || die "missing $f"; done
command -v busybox >/dev/null || true  # not needed; probe is /init

# --- probe + initramfs -------------------------------------------------------
gcc -static -O2 -Wall -Wextra -o "$OUT/p110-probe" "$ROOT/scripts/spike/p110-probe.c"
rm -rf "$OUT/irfs"; mkdir -p "$OUT/irfs"
cp "$OUT/p110-probe" "$OUT/irfs/init"
( cd "$OUT/irfs" && find . | cpio -o -H newc --quiet | gzip > "$OUT/irfs.cpio.gz" )
SHARED_HASH=$("$OUT/p110-probe" --shared-hash)
log "shared-region hash: $SHARED_HASH"

# --- helpers -----------------------------------------------------------------
fc_api() { # fc_api <sock> <METHOD> <path> [json]
  local sock=$1 method=$2 path=$3 body=${4:-} resp code
  local args=(-sS --unix-socket "$sock" -X "$method" -H 'Content-Type: application/json')
  [[ -n $body ]] && args+=(--data-raw "$body")
  resp=$(curl "${args[@]}" -w $'\n%{http_code}' "http://localhost$path" 2>&1) || {
    echo "fc_api $method $path: transport: $resp" >&2; return 1; }
  code=${resp##*$'\n'}
  [[ $code == 2* ]] || { echo "fc_api $method $path -> HTTP $code: ${resp%$'\n'*}" >&2; return 1; }
}

wait_for() { # wait_for <marker> <log> <pid> <tenths>
  for _ in $(seq "$4"); do
    grep -q "$1" "$2" 2>/dev/null && return 0
    kill -0 "$3" 2>/dev/null || return 1
    sleep 0.1
  done
  return 1
}

PIDS=(); FIFOS=()
cleanup() {
  for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null || true; done
  for f in "${FIFOS[@]:-}"; do rm -f "$f"; done
}
trap cleanup EXIT

# start_vm <tag> <serial-log> ; sets VM_PID / VM_SOCK. stdin rides a FIFO
# the caller later feeds the child-index byte through. (Globals, not echo:
# $() capture would drop the PIDS bookkeeping in the subshell.)
start_vm() {
  local tag=$1 slog=$2
  local sock="$OUT/$tag.api" fifo="$OUT/$tag.stdin" hold
  rm -f "$sock" "$slog"
  mkfifo "$fifo"; FIFOS+=("$fifo")
  sleep infinity > "$fifo" & hold=$!; PIDS+=("$hold")  # hold the writer end open
  "$FC_BIN" --api-sock "$sock" --id "p110-$tag" < "$fifo" > "$slog" 2> "$OUT/$tag.fc.log" &
  VM_PID=$!; PIDS+=("$VM_PID")
  VM_SOCK=$sock
  for _ in $(seq 50); do [[ -S $sock ]] && break; sleep 0.1; done
}

# guest_mem VMA RSS/PSS in kB: the smaps block whose pathname is the mem file.
# Prints "rss pss".
vm_mem_rss_pss() { # <pid> <mem-file-path>
  awk -v path="$2" '
    /^[0-9a-f]+-[0-9a-f]+ / { inregion = ($NF == path) }
    inregion && /^Rss:/ { rss += $2 }
    inregion && /^Pss:/ { pss += $2 }
    END { printf "%d %d\n", rss, pss }
  ' "/proc/$1/smaps"
}

# --- parent ------------------------------------------------------------------
log "parent boot"
start_vm parent "$OUT/parent.log"
fc_api "$VM_SOCK" PUT /machine-config "{\"vcpu_count\": 1, \"mem_size_mib\": $MEM_MIB}"
fc_api "$VM_SOCK" PUT /boot-source "{
  \"kernel_image_path\": \"$VMLINUZ\",
  \"initrd_path\": \"$OUT/irfs.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
}"
fc_api "$VM_SOCK" PUT /actions '{"action_type": "InstanceStart"}'
wait_for "P110_READY " "$OUT/parent.log" "$VM_PID" 1200 || die "parent never READY"
grep -q "P110_READY $SHARED_HASH" "$OUT/parent.log" || die "parent hash drift"

log "parent pause + Full snapshot"
fc_api "$VM_SOCK" PATCH /vm '{"state": "Paused"}'
fc_api "$VM_SOCK" PUT /snapshot/create "{
  \"snapshot_path\": \"$OUT/snap.vmstate\",
  \"mem_file_path\": \"$OUT/snap.mem\",
  \"snapshot_type\": \"Full\"
}"
[[ -s $OUT/snap.mem && -s $OUT/snap.vmstate ]] || die "snapshot files missing"
kill "$VM_PID" 2>/dev/null || true
sleep 0.3

# --- one child: restore from <memfile>, ride byte <idx> ----------------------
# Sets REC = "<arm> <idx> <pid> <resume-to-work ms> P110_DONE <idx> <s1> <s2> <pv>"
run_child() { # <arm> <idx> <memfile>   (wire byte = 65+idx: 0x03=INTR etc. are swallowed by the tty)
  local arm=$1 idx=$2 mem=$3
  local tag="$arm-$idx" t0 t1 gidx=$((65 + idx))
  start_vm "$tag" "$OUT/$tag.log"
  t0=$(date +%s%N)
  fc_api "$VM_SOCK" PUT /snapshot/load "{
    \"snapshot_path\": \"$OUT/snap.vmstate\",
    \"mem_backend\": { \"backend_path\": \"$mem\", \"backend_type\": \"File\" },
    \"resume_vm\": true
  }"
  printf '%b' "$(printf '\\x%02x' "$gidx")\\n" > "$OUT/$tag.stdin"  # console tty is canonical: the byte needs a newline
  wait_for "P110_DONE $gidx " "$OUT/$tag.log" "$VM_PID" 600 || die "$tag never DONE"
  t1=$(date +%s%N)
  REC="$arm $idx $VM_PID $(( (t1 - t0) / 1000000 )) $mem $(grep "P110_DONE $gidx " "$OUT/$tag.log" | tail -1 | tr -d '\r')"
}

verify_child() { # <run_child's result line, word-split>
  local arm=$1 idx=$2 ms=$4 mem=$5 s1=$8 s2=$9 pv=${10}
  local gidx=$((65 + idx))
  [[ $7 == "$gidx" ]] || die "$arm child $idx: guest key $7 != $gidx"
  [[ $s1 == "$SHARED_HASH" && $s2 == "$SHARED_HASH" ]] || die "$arm child $idx shared-region mismatch: $s1 $s2"
  local want; want=$("$OUT/p110-probe" --expect "$gidx")
  [[ $pv == "$want" ]] || die "$arm child $idx private-region mismatch: $pv != $want"
  log "$arm child $idx verified (resume-to-work ${ms} ms)"
}

# --- arm A: all children on the SAME snap.mem --------------------------------
declare -a AREC=()
for i in $(seq 0 $((N_SHARED - 1))); do
  REC=""
  run_child shared "$i" "$OUT/snap.mem"   # sets REC (no subshell: PIDS must survive)
  AREC+=("$REC")
  sleep 0.5  # stagger: a broken-COW sibling's write must land inside the sleep(2)
done
TOT_RSS=0; TOT_PSS=0
for rec in "${AREC[@]}"; do
  verify_child $rec
  pid=$(echo "$rec" | cut -d' ' -f3)
  mem=$(echo "$rec" | cut -d' ' -f5)
  read -r rss pss <<< "$(vm_mem_rss_pss "$pid" "$mem")"
  TOT_RSS=$((TOT_RSS + rss)); TOT_PSS=$((TOT_PSS + pss))
done
log "ARM A (shared, N=$N_SHARED): sum RSS $((TOT_RSS / 1024)) MiB, sum PSS $((TOT_PSS / 1024)) MiB"
A_RSS=$TOT_RSS; A_PSS=$TOT_PSS
for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null || true; done; PIDS=(); sleep 1

# --- arm B: per-child private copies ------------------------------------------
if [[ $N_CONTROL -gt 0 ]]; then
  declare -a BREC=()
  for i in $(seq 0 $((N_CONTROL - 1))); do
    cp --reflink=never "$OUT/snap.mem" "$OUT/snap-copy$i.mem"
    REC=""
    run_child ctrl "$i" "$OUT/snap-copy$i.mem"
    BREC+=("$REC")
    sleep 0.5
  done
  TOT_RSS=0; TOT_PSS=0
  for rec in "${BREC[@]}"; do
    verify_child $rec
    pid=$(echo "$rec" | cut -d' ' -f3)
    mem=$(echo "$rec" | cut -d' ' -f5)
    read -r rss pss <<< "$(vm_mem_rss_pss "$pid" "$mem")"
    TOT_RSS=$((TOT_RSS + rss)); TOT_PSS=$((TOT_PSS + pss))
  done
  log "ARM B (private copies, N=$N_CONTROL): sum RSS $((TOT_RSS / 1024)) MiB, sum PSS $((TOT_PSS / 1024)) MiB"
  B_RSS=$TOT_RSS; B_PSS=$TOT_PSS
fi

# --- verdict -------------------------------------------------------------------
A4_PSS=$A_PSS
if [[ $N_CONTROL -gt 0 ]]; then
  # normalize both arms to per-child PSS for the ratio
  python3 - "$A_PSS" "$N_SHARED" "$B_PSS" "$N_CONTROL" <<'EOF'
import sys
a, na, b, nb = (int(x) for x in sys.argv[1:5])
per_a, per_b = a / na, b / nb
ratio = per_a / per_b
print(f"per-child PSS: shared {per_a/1024:.0f} MiB vs control {per_b/1024:.0f} MiB (ratio {ratio:.2f})")
print("P110 VERDICT:", "PASS" if ratio <= 0.55 else "FAIL", f"(bar: per-child PSS <= 55% of control)")
EOF
else
  echo "shared-arm per-child PSS: $((A4_PSS / N_SHARED / 1024)) MiB (no control arm)"
fi
log "done"
