#!/usr/bin/env bash
# gate15: multi-queue virtio-fs serving (Phase 15).
#
# Spec: docs/superpowers/specs/2026-08-14-agentvfs-phase15-multi-queue-design.md
#
# Cells:
#   C1 functional: FC + nydusd at --request-queues 4 (4 vCPUs) — mount, a
#      single-pass metadata dig with content oracles, and a daemon
#      thread-count check proving N worker threads actually spawned. This
#      is the first exercise of the FC fork's num_request_queues surface
#      (Phase 9c's "untested device surface").
#   C2 storm (same boot): rename-exchange writers + stat/cat readers on
#      shared dirs. Oracle: every observed (ino, content) pair per dir
#      carries ONE distinct inode and the right content — a rename-racing
#      lookup minting a duplicate nodeid (the pre-Phase-14 race class)
#      shows as a second ino.
#   C3 shutdown: after guest poweroff (VMM gone), SIGTERM the daemon; it
#      must exit promptly with a clean shutdown (no bounded-teardown
#      force-exit) — proves the per-worker exit eventfds wake EVERY vring
#      worker.
#   C4 A/B latency: the same parallel metadata dig at request-queues 1 vs
#      4, 3+3 interleaved cells, fresh store per cell. RECORD-ONLY
#      (gate13 convention: no perf budgets in the gate; the record lives
#      in baselines-config.md): the 2026-08-14 runs measured mq4
#      ~1.2-1.3x SLOWER than mq1 on this dig — the single worker batches
#      kicks and was never saturated — so the gate asserts the functional
#      oracles and records the numbers. Guest entry/attr caches are 0 so
#      every lookup/stat really is a round trip.
#   C5 drain under load (QEMU): dig running at num-request-queues=4, QMP
#      stop + migrate mid-dig (the device-state SAVE runs the Phase 15
#      quiesce/inflight drain with concurrency actually present), kill,
#      fresh daemon (child store layered on the parent) + QEMU -incoming:
#      the dig resumes and every pre/post-migration file verifies.
#
# Exit 0 iff every check passes.

set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p15-gate}
FC=${FC:-$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker}
NYDUSD=${NYDUSD:-$ROOT/target/release/nydusd}
NYDUS_IMAGE=${NYDUS_IMAGE:-$ROOT/thirdparty/nydus/target/debug/nydus-image}
if [[ -z ${G15_KERNEL:-} ]] && [[ -f /mnt/disk/agentstate/fc-fixture/vmlinuz-dax ]]; then
  FIXKERNEL=/mnt/disk/agentstate/fc-fixture/vmlinuz-dax
else
  FIXKERNEL=${G15_KERNEL:-/mnt/disk/agentstate/fc-fixture/vmlinuz}
fi
NQ_HI=4        # multi-queue arm
VCPUS=4        # enough vCPUs for the guest's per-CPU queue pick to spread
AB_REPS=3      # interleaved on-cells per arm

pass=0; fail=0; seen=""
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE15_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE15_FAIL $1${2:+ $2}"; }
summary() { echo "GATE15_SUMMARY pass=$pass fail=$fail checks:${seen}"; }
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
  log "gate15: building fixture"
  rm -rf "$FIX"; mkdir -p "$FIX/rootfs/etc" "$FIX/blobs"
  echo "agentvfs g15 base" > "$FIX/rootfs/etc/issue"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$FIX/boot.rafs" -D "$FIX/blobs" \
    --compressor none "$FIX/rootfs" >/dev/null
fi

# --- initramfs images (busybox; virtiofs.ko only for the stock kernel) ----------
build_irfs() { # <name> — expects $OUT/irfs-$name/init to exist already
  local name=$1
  GUEST_KVER=$(file "$FIXKERNEL" | grep -oE 'version [0-9][0-9.]*-[0-9]+-generic' | awk '{print $2}' || true)
  mkdir -p "$OUT/irfs-$name/bin" "$OUT/irfs-$name/lib/modules"
  cp "$(command -v busybox)" "$OUT/irfs-$name/bin/busybox"
  if [[ -n $GUEST_KVER ]]; then
    zstd -d -c "/lib/modules/$GUEST_KVER/kernel/fs/fuse/virtiofs.ko.zst" \
      > "$OUT/irfs-$name/lib/modules/virtiofs.ko" 2>/dev/null \
      || cp "/lib/modules/$GUEST_KVER/kernel/fs/fuse/virtiofs.ko" "$OUT/irfs-$name/lib/modules/"
  fi
  chmod +x "$OUT/irfs-$name/init"
  (cd "$OUT/irfs-$name" && find . | cpio -o -H newc --quiet | gzip) > "$OUT/irfs-$name.cpio.gz"
}

IRFS_COMMON='#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "G15_FATAL: devtmpfs"
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /newroot
mount -t virtiofs agentvfs /newroot || echo "G15_FATAL: mount rc=$?"
echo G15_MOUNT_OK'

# initA: C1 functional dig + C2 rename storm, then poweroff.
if [[ ! -f $OUT/irfs-a.cpio.gz ]]; then
  rm -rf "$OUT/irfs-a"; mkdir -p "$OUT/irfs-a"
  cat > "$OUT/irfs-a/init" <<INIT
$IRFS_COMMON
FAIL=0
# --- C1: single-pass metadata dig with content oracles -------------------
dig_one() {
  d=\$1; n=\$2; i=0
  mkdir -p "\$d" || { echo "G15_FATAL mkdir \$d"; return; }
  while [ \$i -lt \$n ]; do echo "g15-c1-\$d-\$i" > "\$d/f\$i"; i=\$((i+1)); done
  i=0
  while [ \$i -lt \$n ]; do
    [ "\$(cat "\$d/f\$i")" = "g15-c1-\$d-\$i" ] || { echo "G15_C1_CONTENT_FAIL \$d/f\$i"; FAIL=1; }
    mv "\$d/f\$i" "\$d/g\$i"
    [ "\$(cat "\$d/g\$i")" = "g15-c1-\$d-\$i" ] || { echo "G15_C1_RENAME_FAIL \$d/g\$i"; FAIL=1; }
    i=\$((i+1))
  done
  i=0; while [ \$i -lt \$n ]; do rm -f "\$d/g\$i"; i=\$((i+3)); done
  got=\$(ls "\$d" | wc -l); want=\$((n - (n + 2) / 3))
  [ "\$got" = "\$want" ] || { echo "G15_C1_COUNT_FAIL \$d got=\$got want=\$want"; FAIL=1; }
}
dig_one /newroot/c1a 60
dig_one /newroot/c1b 60
[ \$FAIL = 0 ] && echo G15_C1_OK
# --- C2: rename-exchange storm with inode-identity oracles ---------------
storm_writer() {
  d=\$1; i=0
  echo "storm-content-\${d##*/}" > "\$d/a"
  while [ \$i -lt 300 ]; do mv "\$d/a" "\$d/b"; mv "\$d/b" "\$d/a"; i=\$((i+1)); done
}
storm_reader() {
  d=\$1; log=\$2; i=0
  while [ \$i -lt 800 ]; do
    for f in a b; do
      if [ -f "\$d/\$f" ]; then
        ino=\$(stat -c %i "\$d/\$f" 2>/dev/null)
        c=\$(cat "\$d/\$f" 2>/dev/null)
        [ -n "\$ino" ] && [ -n "\$c" ] && echo "\$ino \$c" >> "\$log"
      fi
    done
    i=\$((i+1))
  done
}
mkdir -p /newroot/s1 /newroot/s2
storm_writer /newroot/s1 & storm_writer /newroot/s2 &
storm_reader /newroot/s1 /newroot/s1.log & storm_reader /newroot/s2 /newroot/s2.log &
wait
storm_check() {
  awk -v want="storm-content-\$1" '
    { if (\$2 != want) bad=1; inos[\$1]=1 }
    END { n=0; for (i in inos) n++; if (bad || n != 1) exit 1 }
  ' "\$2"
}
SFAIL=0
storm_check s1 /newroot/s1.log || SFAIL=1
storm_check s2 /newroot/s2.log || SFAIL=1
[ \$SFAIL = 0 ] && echo G15_C2_STORM_OK || echo G15_C2_STORM_FAIL
echo G15_A_DONE
poweroff -f
INIT
  build_irfs a
fi

# initB: C4 timed parallel dig, then poweroff.
if [[ ! -f $OUT/irfs-b.cpio.gz ]]; then
  rm -rf "$OUT/irfs-b"; mkdir -p "$OUT/irfs-b"
  cat > "$OUT/irfs-b/init" <<INIT
$IRFS_COMMON
dig_worker() {
  w=\$1; d=0; f=0
  while [ \$d -lt 25 ]; do
    mkdir -p /newroot/dig/w\$w/d\$d
    f=0
    while [ \$f -lt 30 ]; do
      echo "g15ab-w\$w-\$d-\$f" > /newroot/dig/w\$w/d\$d/f\$f
      f=\$((f+1))
    done
    d=\$((d+1))
  done
  find /newroot/dig/w\$w -type f > /dev/null
  d=0
  while [ \$d -lt 25 ]; do
    f=0
    while [ \$f -lt 15 ]; do
      mv /newroot/dig/w\$w/d\$d/f\$f /newroot/dig/w\$w/d\$d/g\$f
      f=\$((f+1))
    done
    d=\$((d+1))
  done
  d=0
  while [ \$d -lt 25 ]; do cat /newroot/dig/w\$w/d\$d/f20 > /dev/null 2>&1; d=\$((d+1)); done
  d=0
  while [ \$d -lt 25 ]; do rm -rf /newroot/dig/w\$w/d\$d; d=\$((d+4)); done
}
read up _ < /proc/uptime
dig_worker 1 & dig_worker 2 & dig_worker 3 & dig_worker 4 &
wait
read up_end _ < /proc/uptime
# awk does the arithmetic: busybox sh misparses leading-zero uptime
# fractions ("095") as octal and dies with "arithmetic syntax error".
echo \$up \$up_end | awk '{ printf "G15_DIG_CS=%d\n", (\$2 - \$1) * 100 }'
got=\$(find /newroot/dig -type f | wc -l)
[ "\$got" = 2160 ] && echo G15_DIG_ORACLE_OK || echo "G15_DIG_ORACLE_FAIL got=\$got"
echo G15_B_DONE
poweroff -f
INIT
  build_irfs b
fi

# initC: C5 round dig (two diggers, progress markers), verify, poweroff.
if [[ ! -f $OUT/irfs-c.cpio.gz ]]; then
  rm -rf "$OUT/irfs-c"; mkdir -p "$OUT/irfs-c"
  cat > "$OUT/irfs-c/init" <<INIT
$IRFS_COMMON
dig_rounds() {
  p=\$1; r=0
  while [ \$r -lt 30 ]; do
    mkdir -p /newroot/c5/\$p/r\$r
    i=0
    while [ \$i -lt 40 ]; do echo "c5-\$p-\$r-\$i" > /newroot/c5/\$p/r\$r/f\$i; i=\$((i+1)); done
    sync
    echo "G15_ROUND_\${p}_\$r"
    r=\$((r+1))
  done
}
dig_rounds p0 & dig_rounds p1 &
wait
FAIL=0
for p in p0 p1; do
  r=0
  while [ \$r -lt 30 ]; do
    i=0
    while [ \$i -lt 40 ]; do
      [ "\$(cat /newroot/c5/\$p/r\$r/f\$i 2>/dev/null)" = "c5-\$p-\$r-\$i" ] || FAIL=1
      i=\$((i+1))
    done
    r=\$((r+1))
  done
done
[ \$FAIL = 0 ] && echo G15_C5_VERIFY_OK || echo G15_C5_VERIFY_FAIL
echo G15_C5_DONE
poweroff -f
INIT
  build_irfs c
fi

# --- daemon / FC helpers ---------------------------------------------------
write_cfg() { # <dest> <store> <cache> [parent-store] [entry-timeout]
  local dest=$1 store=$2 cache=$3 parent=${4:-} eto=${5:-1.0} extra=""
  [[ -n $parent ]] && extra=',
    "parent_store": "'"$parent"'"'
  cat > "$dest" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$FIX/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$cache" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": $eto,
    "attr_timeout_secs": $eto$extra
  }
}
JSON
}

LAST_PID=""
start_nydusd() { # <cfg> <vhost-sock> <api-sock> <log> <errlog> <request-queues>
  rm -f "$2" "$3"; : > "$4"
  "$NYDUSD" virtiofs --sock "$2" --rlimit-nofile 0 \
    --apisock "$3" --log-file "$4" \
    --request-queues "$6" \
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
  ( cd "$OUT/run" && exec "$FC" --api-sock "$1" --id "gate15-$$" ) \
    <&"$LAST_FC_FD" > "$2" 2> "$3" &
  LAST_FC_PID=$!; PIDS+=("$LAST_FC_PID")
  for _ in $(seq 100); do [[ -S $1 ]] && break; sleep 0.1; done
  [[ -S $1 ]] || { tail -n 20 "$3" >&2 || true; echo "FC never created $1" >&2; exit 1; }
}

boot_fc_cell() { # <rundir> <initramfs> <request-queues> <entry-timeout>
  local R=$1 irfs=$2 nq=$3 eto=$4
  rm -rf "$R"; mkdir -p "$R"
  write_cfg "$R/nydusd.json" "$R/store" "$R/cache" "" "$eto"
  start_nydusd "$R/nydusd.json" "$R/vhost.sock" "$R/api.sock" "$R/nydusd.log" "$R/nydusd.err" "$nq"
  CELL_NYPID=$LAST_PID
  start_fc "$R/fc.sock" "$R/guest.log" "$R/fc.log" "$R/fifo"
  CELL_FCPID=$LAST_FC_PID
  fc_must "$R/fc.sock" PUT /machine-config "{\"vcpu_count\": $VCPUS, \"mem_size_mib\": 512}"
  fc_must "$R/fc.sock" PUT /boot-source "{
    \"kernel_image_path\": \"$FIXKERNEL\",
    \"initrd_path\": \"$irfs\",
    \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
  }"
  fc_must "$R/fc.sock" PUT /fs/agentvfs "{
    \"fs_id\": \"agentvfs\",
    \"socket\": \"$R/vhost.sock\",
    \"tag\": \"agentvfs\",
    \"num_request_queues\": $nq
  }"
  fc_must "$R/fc.sock" PUT /actions '{"action_type": "InstanceStart"}'
  wait_grep "$R/guest.log" G15_MOUNT_OK 60 || { tail -n 40 "$R/guest.log" >&2; echo "no mount marker" >&2; exit 1; }
}

# =============================================================================
log "C1/C2: FC at request-queues=$NQ_HI ($VCPUS vCPUs) — functional dig + rename storm"
# entry/attr timeouts 0: every LOOKUP/GETATTR is a real daemon round trip —
# the storm only exercises the Phase 14 race class if renames actually race
# daemon-side lookups, not guest-cached entries.
boot_fc_cell "$OUT/c1" "$OUT/irfs-a.cpio.gz" "$NQ_HI" 0.0

# C1: functional dig + multi-worker proof.
ny_threads=$(awk '/^Threads:/{print $2}' "/proc/$CELL_NYPID/status" 2>/dev/null || echo 0)
[[ $ny_threads -ge $((NQ_HI + 2)) ]] \
  && ok c1_workers "(nydusd threads=$ny_threads >= $((NQ_HI + 2)))" \
  || bad c1_workers "(nydusd threads=$ny_threads < $((NQ_HI + 2)) — workers missing)"
wait_grep "$OUT/c1/guest.log" G15_C1_OK 120 && ok c1_functional || { bad c1_functional; tail -n 30 "$OUT/c1/guest.log" >&2; }

# C2: rename storm oracles.
wait_grep "$OUT/c1/guest.log" G15_A_DONE 180 || { tail -n 30 "$OUT/c1/guest.log" >&2; echo "no storm completion" >&2; exit 1; }
grep -q G15_C2_STORM_OK "$OUT/c1/guest.log" \
  && ok c2_storm "(single-ino + content oracles held at N=$NQ_HI)" \
  || { bad c2_storm; tail -n 20 "$OUT/c1/guest.log" >&2; }

# C3: clean daemon shutdown — kill the VMM first (the guest "poweroff"
# only halts under FC, leaving the vhost-user socket connected and the
# request thread parked; the bounded teardown would then force-exit for
# a reason unrelated to worker exits). With the VMM gone, SIGTERM must
# produce a prompt, GRACEFUL stop: every vring worker exits on its own
# eventfd, so the bounded teardown must not hit its force-exit path.
kill_pid "$CELL_FCPID" 2>/dev/null || true
kill -TERM "$CELL_NYPID" 2>/dev/null || true
c3_exited=0
for _ in $(seq 50); do kill -0 "$CELL_NYPID" 2>/dev/null || { c3_exited=1; break; }; sleep 0.1; done
[[ $c3_exited = 1 ]] \
  && ok c3_shutdown "(SIGTERM after VMM disconnect -> exit within 5s)" \
  || bad c3_shutdown "(daemon still alive 5s after SIGTERM — a worker never exited)"
if grep -q "did not finish within 2s" "$OUT/c1/nydusd.err" "$OUT/c1/nydusd.log" 2>/dev/null; then
  bad c3_clean_join "(bounded teardown force-exited — a vring worker missed its exit event)"
else
  ok c3_clean_join "(graceful join, no force-exit)"
fi
kill_pid "$CELL_NYPID" 2>/dev/null || true

# =============================================================================
log "C4: A/B metadata dig latency — request-queues 1 vs $NQ_HI, ${AB_REPS}+${AB_REPS} interleaved"
declare -a AB1 AB4
for rep in $(seq 1 $AB_REPS); do
  for nq in 1 $NQ_HI; do
    R=$OUT/ab-r$rep-q$nq
    boot_fc_cell "$R" "$OUT/irfs-b.cpio.gz" "$nq" 0.0
    wait_grep "$R/guest.log" G15_B_DONE 300 || { tail -n 30 "$R/guest.log" >&2; echo "dig never finished (rep=$rep nq=$nq)" >&2; exit 1; }
    grep -q G15_DIG_ORACLE_OK "$R/guest.log" || { bad c4_oracle "(rep=$rep nq=$nq)"; tail -n 10 "$R/guest.log" >&2; exit 1; }
    cs=$(grep -o 'G15_DIG_CS=[0-9]*' "$R/guest.log" | head -1 | cut -d= -f2)
    echo "GATE15_AB_SAMPLE rep=$rep nq=$nq dig_cs=$cs"
    if [[ $nq = 1 ]]; then AB1+=("$cs"); else AB4+=("$cs"); fi
    kill_pid "$CELL_FCPID" 2>/dev/null || true
    kill_pid "$CELL_NYPID" 2>/dev/null || true
  done
done
median() { printf '%s\n' "$@" | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
M1=$(median "${AB1[@]}"); M4=$(median "${AB4[@]}")
echo "GATE15_AB mq1_median_cs=$M1 mq${NQ_HI}_median_cs=$M4 samples1=${AB1[*]} samples4=${AB4[*]}"
awk -v a="$M4" -v b="$M1" 'BEGIN{printf "GATE15_AB_RATIO=%.3f\n", (a > 0) ? b/a : 0}'
# Record-only (see the header): the measured answer for this dig shape is
# "mq4 slower" — the gate keeps the numbers, asserts only the oracles.
ok c4_ab_recorded "(mq1 ${M1}cs vs mq${NQ_HI} ${M4}cs medians; record in baselines-config)"
ok c4_oracle "(all ${AB_REPS}+${AB_REPS} dig cells verified)"

# =============================================================================
log "C5: QEMU drain under load at num-request-queues=$NQ_HI — migrate mid-dig, restore, verify"
QMPY=$OUT/qmp15.py
cat > "$QMPY" <<'PY'
import json, socket, sys, time
sock, mig = sys.argv[1], sys.argv[2]
s = socket.socket(socket.AF_UNIX); s.connect(sock)
f = s.makefile('rw')
def cmd(c, **kw):
    f.write(json.dumps({'execute': c, 'arguments': kw} if kw else {'execute': c}) + '\n')
    f.flush()
    while True:
        m = json.loads(f.readline())
        if 'return' in m or 'error' in m:
            return m
f.readline()
cmd('qmp_capabilities')
cmd('stop')
cmd('migrate', uri=mig)
t0 = time.time()
while time.time() - t0 < 90:
    st = cmd('query-migrate').get('return', {}).get('status')
    if st == 'completed':
        break
    if st in ('failed', 'cancelled'):
        print('MIGRATE_STATUS=' + st); sys.exit(1)
    time.sleep(0.2)
else:
    print('MIGRATE_STATUS=timeout'); sys.exit(1)
print('MIGRATE_STATUS=completed')
cmd('quit')
PY

QMPY_CONT=$OUT/qmp15cont.py
cat > "$QMPY_CONT" <<'PY'
# The source was QMP-stopped before migrate, so the vmstate restores into
# runstate=paused: poll until the incoming stream finishes (paused), then
# cont. (No -S on the dest does NOT auto-cont a stream saved stopped.)
import json, socket, sys, time
sock = sys.argv[1]
s = socket.socket(socket.AF_UNIX); s.connect(sock)
f = s.makefile('rw')
def cmd(c, **kw):
    f.write(json.dumps({'execute': c, 'arguments': kw} if kw else {'execute': c}) + '\n')
    f.flush()
    while True:
        m = json.loads(f.readline())
        if 'return' in m or 'error' in m:
            return m
f.readline()
cmd('qmp_capabilities')
t0 = time.time()
while time.time() - t0 < 90:
    st = cmd('query-status').get('return', {}).get('status')
    if st == 'paused':
        break
    time.sleep(0.3)
else:
    print('RESTORE_STATUS=timeout'); sys.exit(1)
cmd('cont')
time.sleep(0.5)
print('RESTORE_STATUS=' + str(cmd('query-status').get('return', {}).get('status')))
PY

R=$OUT/c5-src
rm -rf "$R" "$OUT/c5-dst"; mkdir -p "$R" "$OUT/c5-dst"
write_cfg "$R/nydusd.json" "$R/store" "$R/cache"
start_nydusd "$R/nydusd.json" "$R/vhost.sock" "$R/api.sock" "$R/nydusd.log" "$R/nydusd.err" "$NQ_HI"
C5_SRC_NY=$LAST_PID
( cd "$R" && exec qemu-system-x86_64 \
  -m 512 -smp $VCPUS -display none -monitor none -no-reboot \
  -enable-kvm -cpu host \
  -object memory-backend-memfd,id=mem,size=512M,share=on \
  -numa node,memdev=mem \
  -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs,num-request-queues=$NQ_HI,queue-size=1024 \
  -chardev socket,id=vfs,path="$R/vhost.sock" \
  -kernel "$FIXKERNEL" -initrd "$OUT/irfs-c.cpio.gz" \
  -append "console=ttyS0 rdinit=/init" \
  -serial "file:$R/guest.log" \
  -qmp "unix:$R/qmp.sock,server=on,wait=off" \
  > "$R/qemu.err" 2>&1 ) &
C5_SRC_Q=$!; PIDS+=("$C5_SRC_Q")
wait_grep "$R/guest.log" G15_MOUNT_OK 90 || { tail -n 30 "$R/guest.log" "$R/qemu.err" >&2; echo "C5 src no mount" >&2; exit 1; }
# Let the dig get mid-flight, then stop + migrate (device-state SAVE runs
# the Phase 15 drain with concurrency present).
for _ in $(seq 600); do
  [[ $(grep -c G15_ROUND_ "$R/guest.log" 2>/dev/null) -ge 6 ]] && break
  sleep 0.1
done
[[ $(grep -c G15_ROUND_ "$R/guest.log") -ge 6 ]] || { tail -n 20 "$R/guest.log" >&2; echo "C5 dig never got mid-flight" >&2; exit 1; }
python3 "$QMPY" "$R/qmp.sock" "exec:cat > $R/c5.vmstate" > "$R/capture.log" 2>&1 || true
grep -q MIGRATE_STATUS=completed "$R/capture.log" \
  || { cat "$R/capture.log" >&2; echo "C5 migrate failed" >&2; exit 1; }
[[ -s $R/c5.vmstate ]] || { echo "C5 vmstate missing" >&2; exit 1; }
kill_pid "$C5_SRC_Q"; kill_pid "$C5_SRC_NY"

D=$OUT/c5-dst
write_cfg "$D/nydusd.json" "$D/store" "$D/cache" "$R/store"
start_nydusd "$D/nydusd.json" "$D/vhost.sock" "$D/api.sock" "$D/nydusd.log" "$D/nydusd.err" "$NQ_HI"
C5_DST_NY=$LAST_PID
( cd "$D" && exec qemu-system-x86_64 \
  -m 512 -smp $VCPUS -display none -monitor none -no-reboot \
  -enable-kvm -cpu host \
  -object memory-backend-memfd,id=mem,size=512M,share=on \
  -numa node,memdev=mem \
  -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs,num-request-queues=$NQ_HI,queue-size=1024 \
  -chardev socket,id=vfs,path="$D/vhost.sock" \
  -kernel "$FIXKERNEL" -initrd "$OUT/irfs-c.cpio.gz" \
  -append "console=ttyS0 rdinit=/init" \
  -serial "file:$D/guest.log" \
  -qmp "unix:$D/qmp.sock,server=on,wait=off" \
  -incoming "exec:cat $R/c5.vmstate" \
  > "$D/qemu.err" 2>&1 ) &
C5_DST_Q=$!; PIDS+=("$C5_DST_Q")
# The stream was saved stopped (QMP stop before migrate), so the dest
# restores into paused — cont it once the incoming stream completes.
python3 "$QMPY_CONT" "$D/qmp.sock" > "$D/restore.log" 2>&1 || true
grep -q RESTORE_STATUS=running "$D/restore.log" \
  || { cat "$D/restore.log" >&2; tail -n 10 "$D/qemu.err" >&2; echo "C5 dest never resumed" >&2; exit 1; }
wait_grep "$D/guest.log" G15_C5_DONE 180 || { tail -n 30 "$D/guest.log" "$D/qemu.err" >&2; echo "C5 dst never finished" >&2; exit 1; }
grep -q G15_C5_VERIFY_OK "$D/guest.log" \
  && ok c5_drain_under_load "(migrate mid-dig at N=$NQ_HI; all files verified post-restore)" \
  || { bad c5_drain_under_load; grep -c G15_ROUND_ "$D/guest.log" >&2; tail -n 20 "$D/guest.log" >&2; }
kill_pid "$C5_DST_Q" 2>/dev/null || true
kill_pid "$C5_DST_NY" 2>/dev/null || true

summary
[[ $fail = 0 ]]
