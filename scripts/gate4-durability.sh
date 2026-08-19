#!/usr/bin/env bash
# Gate 4 crash / restart matrix (spec: docs/superpowers/specs/2026-07-29-agentvfs-phase4-durability-design.md,
# section "Crash / restart matrix") at system scale, asserting the durability
# contract tier by tier. Killing the daemon kills the guest mount, so rows
# assert host-side: store_dump on the pack store + checkpoint log greps; a
# FRESH guest is booted only where the contract speaks of restart state the
# guest must observe (row 6, sqlite integrity).
#
#   row 1  kill -9 during write load        -> tree == last checkpoint (root
#                                             hash equality), store opens, no
#                                             partial/load files in the tree
#   row 2  kill -9 right after an acked guest fsync -> file ABSENT from the
#                                             tree (Tier 2 != Tier 3); orphan
#                                             count grows (durable blob)
#   row 3  SIGTERM during write load        -> checkpoint line in log; every
#                                             pre-signal acked write present
#   row 4  SIGUSR1 mid-load, more writes, kill -9 -> tree == SIGUSR1 boundary
#   row 5  kill -9 during a checkpoint loop -> store opens; ref at a
#                                             consistent completed checkpoint
#                                             (2026-08-19: membership in the
#                                             logged set is only a proxy — a
#                                             kill in the ref->log window
#                                             leaves a completed checkpoint
#                                             unlogged; consistency is then
#                                             proven by forward tree extension)
#   row 6  fresh guest on the same store    -> sqlite integrity_check ok at
#                                             the checkpoint state
#
# All rows share one store ($OUT/store4, branch main) so row 6 sees the rows
# 1-4 lineage. Idempotent: the store is recreated on each run; /tmp/p0
# artifacts and the workbench fixture are reused. Prints
# GATE4_DURABILITY_PASS <row> per row and one summary line; exit 0 only when
# every row passes. Logs: $OUT/gate4-dur-guest-<row>.log,
# $OUT/gate4-dur-nydusd-<row>.log.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
WORK=$OUT/workbench
KVER=$(uname -r)
STORE=$OUT/store4

log() { printf '\n=== %s\n' "$*" >&2; }

# kill_pid <pid>: SIGTERM, wait up to 3 s, escalate to SIGKILL. Plain
# kill+wait can hang forever: a nydusd SIGTERMed before any vhost-user
# frontend attached does not fully exit (observed 2026-07-29: state machine
# reaches Die, process stays alive), and an unbounded `wait` then deadlocks
# the script's own EXIT trap.
kill_pid() {
  local p=$1
  [[ -n $p ]] || return 0
  kill "$p" 2>/dev/null || true
  for _ in $(seq 30); do
    kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; return 0; }
    sleep 0.1
  done
  kill -9 "$p" 2>/dev/null || true
  wait "$p" 2>/dev/null || true
}

NYDUS_PID=""; QPID=""
cleanup() {
  kill_pid "$QPID"
  kill_pid "$NYDUS_PID"
  QPID=""; NYDUS_PID=""
}
trap cleanup EXIT

# --- 1. builds + fixture + kernel ----------------------------------------------
log "building vendored nydusd + store_dump"
cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml"
cargo build --bin store_dump --manifest-path "$ROOT/Cargo.toml"
nydusd=$ROOT/target/debug/nydusd
store_dump=$ROOT/target/debug/store_dump
"$ROOT/scripts/build-workbench-fixture.sh"

if [[ ! -f $OUT/vmlinuz ]]; then
  log "fetching linux-image-$KVER"
  mkdir -p "$OUT/deb/x"
  ( cd "$OUT/deb" && apt-get download "linux-image-$KVER" )
  dpkg-deb -x "$OUT"/deb/linux-image-"$KVER"_*.deb "$OUT/deb/x"
  cp "$OUT/deb/x/boot/vmlinuz-$KVER" "$OUT/vmlinuz"
fi

# --- 2. helpers --------------------------------------------------------------------
GLOG=""; NLOG=""

# pack_initramfs <tag>: dir $OUT/irfs4-<tag> must already contain init.
pack_initramfs() {
  local tag=$1
  local d=$OUT/irfs4-$tag
  mkdir -p "$d"/{bin,proc,sys,dev,mnt,bench,lib/modules}
  cp "$(command -v busybox)" "$d/bin/busybox"
  ( cd "$d/bin" && for f in $(./busybox --list); do
      [[ $f = busybox ]] && continue
      ln -sf busybox "$f"
    done )
  local ko
  ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
  case "$ko" in
    *.zst) zstd -dq -c "$ko" > "$d/lib/modules/virtiofs.ko" ;;
    *.xz)  xz -dc "$ko" > "$d/lib/modules/virtiofs.ko" ;;
    *.gz)  gzip -dc "$ko" > "$d/lib/modules/virtiofs.ko" ;;
    *)     cp "$ko" "$d/lib/modules/virtiofs.ko" ;;
  esac
  cp "$WORK/bin/wfile" "$WORK/rung5.sql" "$WORK/integrity.sql" "$d/bench/"
  chmod +x "$d/init"
  ( cd "$d" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs4-$tag.cpio.gz" )
}

start_daemon() { # <tag>
  local tag=$1
  NLOG=$OUT/gate4-dur-nydusd-$tag.log
  cat > "$OUT/nydusd-gate4-$tag.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache4-$tag" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$STORE",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0
  }
}
JSON
  rm -f "$OUT/vhost4-$tag.sock" "$OUT/api4-$tag.sock"
  : > "$NLOG"
  "$nydusd" virtiofs --sock "$OUT/vhost4-$tag.sock" --rlimit-nofile 0 \
    --apisock "$OUT/api4-$tag.sock" --log-file "$NLOG" \
    --config "$OUT/nydusd-gate4-$tag.json" --bootstrap "$OUT/boot-workbench.rafs" &
  NYDUS_PID=$!
  for _ in $(seq 100); do [[ -S $OUT/vhost4-$tag.sock ]] && break; sleep 0.1; done
  if [[ ! -S $OUT/vhost4-$tag.sock ]]; then
    echo "nydusd ($tag) never created its socket; see $NLOG" >&2
    tail -20 "$NLOG" >&2 || true
    exit 1
  fi
}

stop_daemon() { # graceful where possible; no-op if already dead
  kill_pid "$NYDUS_PID"
  NYDUS_PID=""
}

boot_guest() { # <tag> <ready-marker> <timeout-s> -> rc 0 when marker seen
  local tag=$1 marker=$2 timeout=$3
  GLOG=$OUT/gate4-dur-guest-$tag.log
  qemu-system-x86_64 -m 1024 -smp 2 -nographic -no-reboot \
    -enable-kvm -cpu host \
    -object memory-backend-memfd,id=mem,size=1024M,share=on \
    -numa node,memdev=mem \
    -chardev socket,id=vfs,path="$OUT/vhost4-$tag.sock" \
    -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs \
    -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs4-$tag.cpio.gz" \
    -append "console=ttyS0 rdinit=/init" > "$GLOG" 2>&1 &
  QPID=$!
  for _ in $(seq $((timeout * 10))); do
    grep -q "$marker" "$GLOG" 2>/dev/null && return 0
    kill -0 "$QPID" 2>/dev/null || return 1
    sleep 0.1
  done
  return 1
}

kill_guest() {
  kill_pid "$QPID"
  QPID=""
}

ckpt_count() { grep -c 'agentvfs checkpoint branch=' "$1" 2>/dev/null || true; }
last_root() { grep 'agentvfs checkpoint branch=' "$1" | tail -1 | sed -E 's/.*root=([0-9a-f]+).*/\1/'; }
store_root() { "$store_dump" "$STORE" --list 2>/dev/null | sed -n '1s/^branch=main root=//p'; }
orphan_count() { "$store_dump" "$STORE" --orphans 2>/dev/null | sed -n 's/^orphans=//p'; }

# tree_extends <base-root> <new-root>: every path in base's tree is present
# in new's. Sound for this row's append-only workload: a LATER checkpoint
# is a path superset, a backwards/corrupt ref is not. Content hashes are
# NOT compared: a checkpoint can legitimately capture a file mid-creation
# (the shell's `>` create lands before echo's write — observed 2026-08-19:
# /r5-load-2989 size=0 in one checkpoint, size=8 in the next), so a hash
# change is compatible with forward motion.
tree_extends() {
  local base=$1 new=$2 bl nl
  bl=$("$store_dump" "$STORE" --root "$base" --list 2>/dev/null | awk '/^path=/ {print $1}' | sort) || return 1
  nl=$("$store_dump" "$STORE" --root "$new"  --list 2>/dev/null | awk '/^path=/ {print $1}' | sort) || return 1
  [[ -n $bl && -n $nl ]] || return 1
  # paths in base but not in new -> not an extension. Capture, don't pipe
  # into grep -q: under pipefail the reader's early exit SIGPIPEs comm and
  # the pipeline reports 141, inverting the verdict (observed 2026-08-19).
  local missing
  missing=$(comm -23 <(printf '%s\n' "$bl") <(printf '%s\n' "$nl"))
  [[ -z $missing ]]
}

wait_ckpt() { # <nlog> <prev-count> <timeout-s>: wait for one more checkpoint line
  local n=$2
  for _ in $(seq $((${3:-10} * 10))); do
    [[ $(ckpt_count "$1") -gt $n ]] && return 0
    sleep 0.1
  done
  return 1
}

pass=0; fail=0
ok()  { pass=$((pass+1)); echo "GATE4_DURABILITY_PASS $1"; }
bad() { fail=$((fail+1)); echo "GATE4_DURABILITY_FAIL $1"; }

INIT_PRE='#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo MOUNT_FAILED; exec /bin/sh; }
echo MOUNT_OK'

rm -rf "$STORE"
R0=""; O1=0   # row 1 exports for row 2's cross-row assertions

# --- row 1: kill -9 during write load -> tree == last checkpoint ------------------
log "row 1: kill -9 during write load"
start_daemon r1
mkdir -p "$OUT/irfs4-r1"
cat > "$OUT/irfs4-r1/init" <<INIT
$INIT_PRE
echo SETUP_PAYLOAD_A > /mnt/vfs/ckptA
sync
echo ROW1_A_DONE
sleep 3
i=0
while :; do
  i=\$((i+1))
  echo "load-\$i" > /mnt/vfs/load-f\$i
done
INIT
pack_initramfs r1
if ! boot_guest r1 ROW1_A_DONE 60; then
  bad "row1 (guest never reached ROW1_A_DONE; $GLOG)"
else
  n0=$(ckpt_count "$NLOG")
  kill -USR1 "$NYDUS_PID"
  wait_ckpt "$NLOG" "$n0" 10 || true
  R0=$(last_root "$NLOG")
  sleep 3   # write load runs
  kill -9 "$NYDUS_PID" 2>/dev/null || true; wait "$NYDUS_PID" 2>/dev/null || true; NYDUS_PID=""
  kill_guest
  sr=$(store_root)
  nload=$("$store_dump" "$STORE" --list 2>/dev/null | grep -c '^path=/load-f' || true)
  O1=$(orphan_count)
  if [[ -n $R0 && $sr = "$R0" ]] \
     && "$store_dump" "$STORE" --stat /ckptA >/dev/null 2>&1 \
     && [[ $nload = 0 ]]; then
    ok "row1 kill9_during_load (tree == checkpoint root ${R0:0:12}…, ckptA present, 0 load files, store opens)"
  else
    bad "row1 (R0=$R0 store_root=$sr load_files=$nload)"
  fi
fi
stop_daemon

# --- row 2: kill -9 after acked guest fsync -> Tier 2 != Tier 3 --------------------
log "row 2: kill -9 after acknowledged guest fsync"
start_daemon r2
mkdir -p "$OUT/irfs4-r2"
cat > "$OUT/irfs4-r2/init" <<INIT
$INIT_PRE
/bench/wfile /mnt/vfs/tier2file TIER2_PAYLOAD_v1
i=0
while :; do
  i=\$((i+1))
  echo "r2-\$i" > /mnt/vfs/row2-load-\$i
done
INIT
pack_initramfs r2
if ! boot_guest r2 'FSYNC_ACK /mnt/vfs/tier2file' 60; then
  bad "row2 (no FSYNC_ACK; $GLOG)"
else
  sleep 0.3   # let the ack settle; still no checkpoint anywhere
  kill -9 "$NYDUS_PID" 2>/dev/null || true; wait "$NYDUS_PID" 2>/dev/null || true; NYDUS_PID=""
  kill_guest
  O2=$(orphan_count)
  absent=1
  "$store_dump" "$STORE" --stat /tier2file >/dev/null 2>&1 && absent=0
  sr=$(store_root)
  if [[ $absent = 1 && ${O2:-0} -gt ${O1:-0} && $sr = "$R0" ]]; then
    ok "row2 kill9_after_fsync (tier2file absent from tree; orphans ${O1} -> ${O2}; root unchanged)"
  else
    bad "row2 (absent=$absent orphans ${O1}->${O2} root=$sr vs $R0)"
  fi
fi
stop_daemon

# --- row 3: SIGTERM during write load -> checkpoint, nothing acked lost -------------
log "row 3: SIGTERM during write load"
start_daemon r3
mkdir -p "$OUT/irfs4-r3"
cat > "$OUT/irfs4-r3/init" <<INIT
$INIT_PRE
mkdir -p /mnt/vfs/acked
i=0
while [ \$i -lt 600 ]; do
  i=\$((i+1))
  /bench/wfile /mnt/vfs/acked/f\$i payload-\$i
done
echo ROW3_LOAD_DONE
exec /bin/sh
INIT
pack_initramfs r3
if ! boot_guest r3 'FSYNC_ACK /mnt/vfs/acked/f5' 90; then
  bad "row3 (fewer than 5 acks; $GLOG)"
else
  kill -TERM "$NYDUS_PID"
  term_exited=0
  for _ in $(seq 100); do   # up to 10 s for checkpoint + exit
    kill -0 "$NYDUS_PID" 2>/dev/null || { term_exited=1; break; }
    sleep 0.1
  done
  [[ $term_exited = 1 ]] || kill_pid "$NYDUS_PID"
  wait "$NYDUS_PID" 2>/dev/null || true; NYDUS_PID=""
  kill_guest
  ckline=$(grep 'agentvfs checkpoint branch=' "$NLOG" | tail -1 || true)
  missing=0
  for i in 1 2 3 4 5; do
    "$store_dump" "$STORE" --stat "/acked/f$i" >/dev/null 2>&1 || missing=$((missing+1))
  done
  if [[ -n $ckline && $missing = 0 && $term_exited = 1 ]]; then
    ok "row3 sigterm_during_load (checkpoint logged; pre-signal acks f1..f5 all present; daemon exited)"
  else
    bad "row3 (checkpoint line: '${ckline:-none}'; missing acked files: $missing/5; daemon exited on SIGTERM: $term_exited)"
  fi
fi
stop_daemon

# --- row 4: SIGUSR1 mid-load, more writes, kill -9 -> tree == SIGUSR1 boundary -----
log "row 4: SIGUSR1 mid-load, more writes, kill -9"
start_daemon r4
mkdir -p "$OUT/irfs4-r4"
cat > "$OUT/irfs4-r4/init" <<INIT
$INIT_PRE
mkdir -p /mnt/vfs/row4
i=0
while [ \$i -lt 600 ]; do
  i=\$((i+1))
  /bench/wfile /mnt/vfs/row4/f\$i payload-\$i
done
exec /bin/sh
INIT
pack_initramfs r4
if ! boot_guest r4 'FSYNC_ACK /mnt/vfs/row4/f3' 90; then
  bad "row4 (load never started; $GLOG)"
else
  n0=$(ckpt_count "$NLOG")
  kill -USR1 "$NYDUS_PID"
  wait_ckpt "$NLOG" "$n0" 10 || true
  R4=$(last_root "$NLOG")
  # more writes after the checkpoint commit
  for _ in $(seq 100); do
    grep -q 'FSYNC_ACK /mnt/vfs/row4/f6' "$GLOG" 2>/dev/null && break
    sleep 0.1
  done
  kill -9 "$NYDUS_PID" 2>/dev/null || true; wait "$NYDUS_PID" 2>/dev/null || true; NYDUS_PID=""
  kill_guest
  sr=$(store_root)
  if [[ -n $R4 && $sr = "$R4" ]]; then
    ok "row4 sigusr1_boundary (tree == SIGUSR1 checkpoint root ${R4:0:12}…)"
  else
    bad "row4 (R4=$R4 store_root=$sr)"
  fi
fi
stop_daemon

# --- row 5: kill -9 during a checkpoint loop -> ref consistent, store opens --------
#     (also stages the sqlite DB that row 6 verifies from a fresh guest)
log "row 5: kill during checkpoint loop (+ sqlite stage for row 6)"
start_daemon r5
mkdir -p "$OUT/irfs4-r5"
cat > "$OUT/irfs4-r5/init" <<INIT
$INIT_PRE
mkdir -p /mnt/vfs/db
/mnt/vfs/usr/local/bin/sqlite3 /mnt/vfs/db/test.db < /bench/rung5.sql 2>&1 | sed 's/^/ROW5_SQL /'
echo ROW5_DB_DONE
i=0
while :; do
  i=\$((i+1))
  echo "r5-\$i" > /mnt/vfs/r5-load-\$i
done
INIT
pack_initramfs r5
if ! boot_guest r5 ROW5_DB_DONE 120; then
  bad "row5 (sqlite stage never finished; $GLOG)"
else
  sleep 1   # write load is running
  sr0=$(store_root)   # ref value entering the checkpoint loop
  for k in $(seq 1 15); do
    kill -USR1 "$NYDUS_PID" 2>/dev/null || true
    [[ $k = 8 ]] && kill -9 "$NYDUS_PID" 2>/dev/null || true
    sleep 0.1
  done
  wait "$NYDUS_PID" 2>/dev/null || true; NYDUS_PID=""
  kill_guest
  mapfile -t roots < <(grep 'agentvfs checkpoint branch=' "$NLOG" | sed -E 's/.*root=([0-9a-f]+).*/\1/')
  sr=$(store_root)
  # The contract (spec row 5) is "ref at a consistent previous value; store
  # opens". The daemon commits (objects -> ref) and only THEN logs the
  # checkpoint line — commit-then-ack, which row 4's boundary assertion
  # relies on — so a kill -9 landing in the ref->log window leaves the ref
  # one commit ahead of the last flushed log line: a consistent previous
  # value the logged set does not contain (observed as a one-off flake,
  # version-independent). Logged-set membership is therefore only the
  # common-case proxy; when sr is not logged, prove consistency directly:
  # sr is either the pre-loop value (kill before the first commit's ref
  # write) or a completed-but-unlogged checkpoint, whose tree must extend
  # the last logged (or pre-loop) tree path-wise (append-only workload;
  # hashes are not compared — mid-creation captures change, see
  # tree_extends).
  in_set=1; is_last=1
  [[ ${#roots[@]} -gt 0 && $sr = "${roots[-1]}" ]] && is_last=0
  for r in "${roots[@]:-}"; do [[ -n $r && $sr = "$r" ]] && in_set=0; done
  note=""
  if [[ $in_set = 0 ]]; then
    note="root == last completed checkpoint"
    [[ $is_last != 0 ]] && note="root == an earlier completed checkpoint"
  elif [[ -n $sr && $sr = "$sr0" ]]; then
    note="root == pre-loop value (kill landed before the first commit's ref write)"
  elif [[ -n $sr ]]; then
    base=$sr0
    [[ ${#roots[@]} -gt 0 ]] && base=${roots[-1]}
    if [[ -n $base ]] && tree_extends "$base" "$sr"; then
      note="root == completed-but-unlogged checkpoint (kill in the ref->log window; tree extends ${base:0:12}…)"
    fi
  fi
  if "$store_dump" "$STORE" --list >/dev/null 2>&1 && [[ -n $note ]]; then
    ok "row5 kill_during_checkpoint_loop (store opens; $note; ${#roots[@]} checkpoints logged)"
  else
    bad "row5 (store_root=$sr pre_loop=$sr0 logged_roots=${roots[*]:-none})"
  fi
fi
stop_daemon

# --- row 6: fresh guest, sqlite integrity at the checkpoint state -------------------
log "row 6: fresh guest, sqlite integrity_check"
start_daemon r6
mkdir -p "$OUT/irfs4-r6"
cat > "$OUT/irfs4-r6/init" <<INIT
$INIT_PRE
/mnt/vfs/usr/local/bin/sqlite3 /mnt/vfs/db/test.db < /bench/integrity.sql 2>&1 | sed 's/^/ROW6_SQL /'
echo ROW6_DONE
exec /bin/sh
INIT
pack_initramfs r6
if ! boot_guest r6 ROW6_DONE 60; then
  bad "row6 (guest never finished; $GLOG)"
else
  if grep -q 'ROW6_SQL ROWCOUNT=10000' "$GLOG" && grep -q 'ROW6_SQL ok' "$GLOG"; then
    ok "row6 sqlite_integrity_fresh_guest (ROWCOUNT=10000, integrity_check ok)"
  else
    bad "row6 ($(grep 'ROW6_SQL' "$GLOG" | head -5))"
  fi
fi
kill_guest
stop_daemon

echo
echo "guest logs:  $OUT/gate4-dur-guest-*.log"
echo "nydusd logs: $OUT/gate4-dur-nydusd-*.log"
if [[ $fail = 0 && $pass -gt 0 ]]; then
  echo "GATE4_DURABILITY_PASS (6 rows, $pass checks)"
  exit 0
else
  echo "GATE4_DURABILITY_FAIL ($pass passed, $fail failed)"
  exit 1
fi
