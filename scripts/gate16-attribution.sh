#!/usr/bin/env bash
# gate16: Phase 16 attribution census (draft).
#
# Spec: docs/superpowers/specs/2026-08-14-agentvfs-phase16-residual-attribution-design.md
#
# Cells:
#   C1 census correctness: FC + nydusd armed via AGENTVFS_CENSUS_DIR run a
#      deterministic in-guest dig (create/read/rename/stat of a fixed
#      20-file set) with a static probe emitting begin/end step markers
#      around each exec phase (the replay_driver's payload shape). Host
#      asserts: census-fs-*.jsonl exists with a hello line and >=1 snap
#      line, marker begin/end pairs balanced for every exec step, and
#      per-op counts >= the workload's known minimums (assert >=, never
#      == — kernel caching varies).
#   C2 marker isolation (content oracle, same cell): the marker xattr
#      never enters the tree — in-guest listxattr/getxattr on the mount
#      root see nothing after the marker writes, and the SIGUSR1-committed
#      store contains no trace of the marker xattr name's bytes (a leaked
#      marker would live in the root's attrs blob).
#   C3 overhead A/B: the same dig census ON vs OFF, AB_REPS+AB_REPS
#      interleaved, fresh store per cell. RECORD-ONLY — gate13's
#      no-perf-budget convention; the numbers are printed, never asserted
#      (the real-workload record lives in baselines-config.md §4i via
#      benchmarks/agent-state/census-ab.sh).
#
# Exit 0 iff every check passes.

set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p16-gate}
FC=${FC:-$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker}
NYDUSD=${NYDUSD:-$ROOT/target/debug/nydusd}
NYDUS_IMAGE=${NYDUS_IMAGE:-$ROOT/thirdparty/nydus/target/debug/nydus-image}
STORE_DUMP_BIN=$ROOT/target/debug/store_dump
if [[ -z ${G16_KERNEL:-} ]] && [[ -f /mnt/disk/agentstate/fc-fixture/vmlinuz-dax ]]; then
  FIXKERNEL=/mnt/disk/agentstate/fc-fixture/vmlinuz-dax
else
  FIXKERNEL=${G16_KERNEL:-/mnt/disk/agentstate/fc-fixture/vmlinuz}
fi
AB_REPS=3      # interleaved cells per arm (the §4f rule)

pass=0; fail=0; seen=""
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE16_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE16_FAIL $1${2:+ $2}"; }
summary() { echo "GATE16_SUMMARY pass=$pass fail=$fail checks:${seen}"; }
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

# --- binaries (gate10/12 convention: build what's missing) ---------------------
if [[ ! -x $NYDUSD ]]; then
  log "gate16: building vendored nydusd (debug)"
  cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml" >&2
fi
if [[ ! -x $STORE_DUMP_BIN ]]; then
  log "gate16: building store_dump"
  cargo build -p agentvfs --bin store_dump --manifest-path "$ROOT/Cargo.toml" >&2
fi

# --- fixture: tiny rootfs + uncompressed RAFS pack ----------------------------
FIX=$OUT/fixture
if [[ ! -f $FIX/boot.rafs ]]; then
  log "gate16: building fixture"
  rm -rf "$FIX"; mkdir -p "$FIX/rootfs/etc" "$FIX/blobs"
  echo "agentvfs g16 base" > "$FIX/rootfs/etc/issue"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$FIX/boot.rafs" -D "$FIX/blobs" \
    --compressor none "$FIX/rootfs" >/dev/null
fi

# --- initramfs: busybox + virtiofs.ko + the marker/isolation probe ------------
if [[ ! -f $OUT/irfs.cpio.gz ]]; then
  # Stock Ubuntu kernel (…-generic): ship virtiofs.ko in the initramfs.
  # The patched -dax kernel has virtiofs built in — nothing to ship, and
  # the kver regex intentionally fails to match it.
  GUEST_KVER=$(file "$FIXKERNEL" | grep -oE 'version [0-9][0-9.]*-[0-9]+-generic' | awk '{print $2}' || true)
  rm -rf "$OUT/irfs"; mkdir -p "$OUT/irfs/bin" "$OUT/irfs/lib/modules"
  cp "$(command -v busybox)" "$OUT/irfs/bin/busybox"
  # The marker channel is a setxattr syscall — busybox has no applet for
  # it, so a static probe (the gate13 g13probe precedent): "marker" pokes
  # one step marker on the mount root; "oracle" reports whether the marker
  # xattr is tree-visible (it must not be).
  cat > "$OUT/g16probe.c" <<'C'
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/xattr.h>

#define MARKER "user.agentvfs.census"

int main(int argc, char **argv) {
    if (argc < 3) return 2;
    if (strcmp(argv[1], "marker") == 0) {
        /* armed daemon: intercepted + logged in-band, reply success.
           disarmed: plain xattr set (harmless, tree-visible). */
        int rc = setxattr(argv[2], MARKER, argv[3], strlen(argv[3]), 0);
        printf("G16_MARKER_RC=%d errno=%d\n", rc, rc ? errno : 0);
        return 0;
    }
    if (strcmp(argv[1], "oracle") == 0) {
        char list[4096];
        ssize_t n = listxattr(argv[2], list, sizeof list);
        int listed = 0;
        ssize_t o = 0;
        while (o < n) {
            if (strcmp(list + o, MARKER) == 0) listed = 1;
            o += strlen(list + o) + 1;
        }
        printf("G16_XATTR_LISTED=%s\n", listed ? "yes" : "no");
        char val[512];
        ssize_t v = getxattr(argv[2], MARKER, val, sizeof val);
        if (v >= 0) printf("G16_XATTR_READ=ok\n");
        else printf("G16_XATTR_READ=%s\n", errno == ENODATA ? "nodata" : "err");
        return 0;
    }
    return 2;
}
C
  gcc -static -O2 -o "$OUT/irfs/bin/g16probe" "$OUT/g16probe.c"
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
mount -t devtmpfs devtmpfs /dev || echo "G16_FATAL: devtmpfs"
# present only on the stock kernel (the -dax kernel has virtiofs built in)
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /newroot
mount -t virtiofs agentvfs /newroot || echo "G16_FATAL: mount rc=$?"
echo G16_MOUNT_OK
FAIL=0
read up _ < /proc/uptime
# --- exec step 0:create — fixed 20-file set under /w ------------------------
/bin/g16probe marker /newroot "begin 0:create"
mkdir -p /newroot/w || FAIL=1
i=0
while [ $i -lt 20 ]; do echo "g16-f$i" > /newroot/w/f$i; i=$((i+1)); done
[ -f /newroot/w/f19 ] || FAIL=1
/bin/g16probe marker /newroot "end 0:create"
# --- exec step 1:read — base file first (guaranteed READ op) + content ------
/bin/g16probe marker /newroot "begin 1:read"
i=0
while [ $i -lt 20 ]; do
  [ "$(cat /newroot/etc/issue)" = "agentvfs g16 base" ] || FAIL=1
  [ "$(cat /newroot/w/f$i)" = "g16-f$i" ] || FAIL=1
  i=$((i+1))
done
/bin/g16probe marker /newroot "end 1:read"
# --- exec step 2:rename ------------------------------------------------------
/bin/g16probe marker /newroot "begin 2:rename"
i=0
while [ $i -lt 20 ]; do mv /newroot/w/f$i /newroot/w/r$i; i=$((i+1)); done
[ -f /newroot/w/r19 ] || FAIL=1
/bin/g16probe marker /newroot "end 2:rename"
# --- exec step 3:stat ---------------------------------------------------------
/bin/g16probe marker /newroot "begin 3:stat"
i=0
while [ $i -lt 20 ]; do stat -c %s /newroot/w/r$i > /dev/null || FAIL=1; i=$((i+1)); done
got=$(ls /newroot/w | wc -l)
[ "$got" = 20 ] || FAIL=1
/bin/g16probe marker /newroot "end 3:stat"
read up_end _ < /proc/uptime
# awk does the arithmetic: busybox sh misparses leading-zero uptime
# fractions ("095") as octal (the gate15 lesson).
echo $up $up_end | awk '{ printf "G16_DIG_CS=%d\n", ($2 - $1) * 100 }'
[ $FAIL = 0 ] && echo G16_DIG_OK || echo G16_DIG_FAIL
# --- C2 oracle: the marker xattrs must not be tree-visible -------------------
/bin/g16probe oracle /newroot
echo G16_DONE
sync
poweroff -f
INIT
  chmod +x "$OUT/irfs/init"
  (cd "$OUT/irfs" && find . | cpio -o -H newc --quiet | gzip) > "$OUT/irfs.cpio.gz"
fi

# --- daemon / FC helpers ------------------------------------------------------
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
    "entry_timeout_secs": 0.0,
    "attr_timeout_secs": 0.0
  }
}
JSON
}
# entry/attr timeouts 0: every LOOKUP/GETATTR is a real daemon round trip,
# so C1's per-op minimums are structural, not cache-dependent.

LAST_PID=""
start_nydusd() { # <cfg> <vhost-sock> <api-sock> <log> <errlog> <census-dir|empty>
  rm -f "$2" "$3"; : > "$4"
  # presence of AGENTVFS_CENSUS_DIR arms the census (census.rs ENV_DIR);
  # empty $6 expands to nothing and the daemon runs disarmed
  # shellcheck disable=SC2086
  env ${6:+AGENTVFS_CENSUS_DIR="$6"} "$NYDUSD" virtiofs --sock "$2" --rlimit-nofile 0 \
    --apisock "$3" --log-file "$4" \
    --config "$1" --bootstrap "$FIX/boot.rafs" < /dev/null > /dev/null 2> "$5" &
  LAST_PID=$!; PIDS+=("$LAST_PID")
  for _ in $(seq 100); do [[ -S $2 && -S $3 ]] && break; sleep 0.1; done
  if [[ ! -S $2 || ! -S $3 ]]; then
    tail -n 20 "$4" "$5" >&2 || true
    echo "nydusd never created its sockets" >&2; exit 1
  fi
}

LAST_FC_PID=""; LAST_FC_FD=""
start_fc() { # <api-sock> <serial-log> <fc-log> <stdin-fifo>
  rm -f "$1"; : > "$2" "$3"
  rm -f "$4"; mkfifo "$4"
  exec {LAST_FC_FD}<>"$4"
  FDS+=("$LAST_FC_FD")
  ( cd "$OUT/run" && exec "$FC" --api-sock "$1" --id "gate16-$$" ) \
    <&"$LAST_FC_FD" > "$2" 2> "$3" &
  LAST_FC_PID=$!; PIDS+=("$LAST_FC_PID")
  for _ in $(seq 100); do [[ -S $1 ]] && break; sleep 0.1; done
  [[ -S $1 ]] || { tail -n 20 "$3" >&2 || true; echo "FC never created $1" >&2; exit 1; }
}

boot_fc_cell() { # <rundir> <census-dir|empty>
  local R=$1 cen=${2:-}
  rm -rf "$R"; mkdir -p "$R"
  [[ -n $cen ]] && mkdir -p "$cen"
  write_cfg "$R/nydusd.json" "$R/store" "$R/cache"
  start_nydusd "$R/nydusd.json" "$R/vhost.sock" "$R/api.sock" "$R/nydusd.log" "$R/nydusd.err" "$cen"
  CELL_NYPID=$LAST_PID
  start_fc "$R/fc.sock" "$R/guest.log" "$R/fc.log" "$R/fifo"
  CELL_FCPID=$LAST_FC_PID
  fc_must "$R/fc.sock" PUT /machine-config '{"vcpu_count": 1, "mem_size_mib": 512}'
  fc_must "$R/fc.sock" PUT /boot-source "{
    \"kernel_image_path\": \"$FIXKERNEL\",
    \"initrd_path\": \"$OUT/irfs.cpio.gz\",
    \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
  }"
  fc_must "$R/fc.sock" PUT /fs/agentvfs "{
    \"fs_id\": \"agentvfs\",
    \"socket\": \"$R/vhost.sock\",
    \"tag\": \"agentvfs\"
  }"
  fc_must "$R/fc.sock" PUT /actions '{"action_type": "InstanceStart"}'
  wait_grep "$R/guest.log" G16_MOUNT_OK 60 || { tail -n 40 "$R/guest.log" >&2; echo "no mount marker" >&2; exit 1; }
}

# =============================================================================
log "C1/C2: armed cell — census correctness + marker isolation"
R=$OUT/c1
boot_fc_cell "$R" "$R/census"

wait_grep "$R/guest.log" G16_DONE 120 || { tail -n 40 "$R/guest.log" >&2; echo "dig never finished" >&2; exit 1; }
grep -q G16_DIG_OK "$R/guest.log" \
  && ok c1_dig "(fixed-sequence content/count oracles held)" \
  || { bad c1_dig; tail -n 20 "$R/guest.log" >&2; }
mrc=$(grep -c 'G16_MARKER_RC=0 errno=0' "$R/guest.log" || true)
[[ $mrc -eq 8 ]] \
  && ok c1_marker_rc "(8/8 marker setxattrs acked)" \
  || bad c1_marker_rc "($mrc/8 acked)"

CEN=$(ls "$R/census"/census-fs-*.jsonl 2>/dev/null | head -1 || true)
if [[ -z $CEN || ! -s $CEN ]]; then
  bad c1_census_file "(no census-fs-*.jsonl in $R/census)"
else
  ok c1_census_file "($CEN)"
  grep -q '"type":"hello","role":"fs"' "$CEN" \
    && ok c1_hello || bad c1_hello "(no hello line)"
  snaps=$(grep -c '"type":"snap"' "$CEN" || true)
  [[ $snaps -ge 1 ]] \
    && ok c1_snaps "($snaps snap lines)" \
    || bad c1_snaps "(no snap lines — sampler never ran)"
  # marker pairing: exactly one begin/end pair per exec step, balanced
  mfail=0
  for s in "0:create" "1:read" "2:rename" "3:stat"; do
    b=$(grep -c "\"payload\":\"begin $s\"" "$CEN" || true)
    e=$(grep -c "\"payload\":\"end $s\"" "$CEN" || true)
    [[ $b -eq 1 && $e -eq 1 ]] || mfail=1
  done
  bt=$(grep -c '"payload":"begin ' "$CEN" || true)
  et=$(grep -c '"payload":"end ' "$CEN" || true)
  [[ $mfail = 0 && $bt -eq 4 && $et -eq 4 ]] \
    && ok c1_markers "(4 balanced begin/end pairs)" \
    || bad c1_markers "($bt begin / $et end, per-step-fail=$mfail)"
  # per-op counts >= the workload's known minimums — assert >=, never ==
  # (kernel caching varies); the last snap line carries cumulative totals
  last_snap=$(grep '"type":"snap"' "$CEN" | tail -1)
  op_count() { echo "$last_snap" | grep -o "\"$1\":\[[0-9]*" | cut -d'[' -f2; }
  check_op() {
    local n; n=$(op_count "$1"); n=${n:-0}
    if [[ $n -ge $2 ]]; then ok "c1_op_$1" "(count $n >= $2)"
    else bad "c1_op_$1" "(count $n < $2)"; fi
  }
  check_op create 20
  check_op rename 20
  check_op getattr 20
  check_op lookup 1
  check_op mkdir 1
  check_op read 1
  check_op write 1
fi

log "C2: marker isolation — in-guest oracle + committed-store inspection"
grep -q G16_XATTR_LISTED=no "$R/guest.log" \
  && grep -q G16_XATTR_READ=nodata "$R/guest.log" \
  && ok c2_guest_oracle "(marker xattr invisible on the mount root)" \
  || { bad c2_guest_oracle; grep G16_XATTR_ "$R/guest.log" >&2 || true; }
# commit the tree host-side: SIGUSR1 = Tier 3 checkpoint (the gate4
# mechanism; the log line is the grep contract), then inspect the store
# with the daemon dead — the marker must have left no trace
kill -USR1 "$CELL_NYPID"
wait_grep "$R/nydusd.log" "agentvfs checkpoint branch=main" 30 \
  || { tail -n 20 "$R/nydusd.log" >&2; echo "no checkpoint line" >&2; exit 1; }
kill_pid "$CELL_FCPID"; kill_pid "$CELL_NYPID"
LIST=$("$STORE_DUMP_BIN" "$R/store" --list)
echo "$LIST" | grep -q '^path=/w/r0 ' \
  && echo "$LIST" | grep -q '^path=/w/r19 ' \
  && ok c2_store_intact "(workload committed: /w/r0../w/r19 present)" \
  || bad c2_store_intact "(renamed files missing from the committed tree)"
# Leak oracle: the marker xattr name's bytes must appear NOWHERE in the
# store — a leaked marker would live in the root's attrs blob, and no
# workload content contains the string. Content-based, not presence-based:
# an attrs blob per created entry is legitimate post-Phase-14 (the minted
# inode id lives there), so attrs-presence asserts nothing about a leak.
if grep -rqs 'user\.agentvfs\.census' "$R/store"; then
  bad c2_store_clean "(marker xattr name found in the store — leaked into the tree)"
else
  ok c2_store_clean "(marker xattr name absent from the store)"
fi

# =============================================================================
log "C3: census overhead A/B — ${AB_REPS}+${AB_REPS} interleaved (record-only)"
declare -a ONCS OFFCS
for rep in $(seq 1 $AB_REPS); do
  for arm in on off; do
    R=$OUT/ab-r$rep-$arm
    cen=""
    [[ $arm = on ]] && cen="$R/census"
    boot_fc_cell "$R" "$cen"
    wait_grep "$R/guest.log" G16_DONE 180 || { tail -n 30 "$R/guest.log" >&2; echo "dig never finished (rep=$rep arm=$arm)" >&2; exit 1; }
    grep -q G16_DIG_OK "$R/guest.log" || { bad c3_oracle "(rep=$rep arm=$arm)"; tail -n 10 "$R/guest.log" >&2; exit 1; }
    cs=$(grep -o 'G16_DIG_CS=[0-9]*' "$R/guest.log" | head -1 | cut -d= -f2)
    echo "GATE16_AB_SAMPLE rep=$rep arm=$arm dig_cs=$cs"
    if [[ $arm = on ]]; then
      ls "$R/census"/census-fs-*.jsonl >/dev/null 2>&1 \
        || bad c3_on_census "(no census stream, rep=$rep)"
      ONCS+=("$cs")
    else
      OFFCS+=("$cs")
    fi
    kill_pid "$CELL_FCPID" 2>/dev/null || true
    kill_pid "$CELL_NYPID" 2>/dev/null || true
  done
done
median() { printf '%s\n' "$@" | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
MON=$(median "${ONCS[@]}"); MOFF=$(median "${OFFCS[@]}")
echo "GATE16_AB on_median_cs=$MON off_median_cs=$MOFF samples_on=${ONCS[*]} samples_off=${OFFCS[*]}"
awk -v a="$MON" -v b="$MOFF" 'BEGIN{printf "GATE16_AB_RATIO=%.3f\n", (b > 0) ? a/b : 0}'
# Record-only (see the header): no perf budget — the census is record-only
# until census-ab.sh lands the real-workload numbers in baselines-config §4i.
ok c3_ab_recorded "(on ${MON}cs vs off ${MOFF}cs medians; record-only, no budget)"

summary
[[ $fail = 0 ]]
