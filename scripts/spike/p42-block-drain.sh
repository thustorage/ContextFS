#!/usr/bin/env bash
# p42 — BLOCK-ARM GUEST-SIDE DRAIN spike (Phase 42; spec
# docs/superpowers/specs/2026-08-19-agentvfs-phase42-block-drain-design.md).
# The Phase 39 recorded residual (kept-open-fd / MAP_SHARED guest-state
# resurrection) closed on the block arm, mechanism-first, no production
# code touched: the drain lives guest-side in the init's sequencing and the
# spike's rbdrain-apply helper. Key ordering (the design's load-bearing
# insight): quiesce processes BEFORE freezing the fs — a task reaches state
# T only after its in-flight syscalls complete, so at FIFREEZE there are
# zero in-flight writes and zero blocked writers; FITHAW releases nothing.
# And the apply REPLACES the inode (same-dir mkstemp → full metadata stamp
# → rename) so a kept-open fd / MAP_SHARED mapping is orphaned onto the old
# inode instead of resurrecting over the rewound tree.
#
# Topology (mini block-arm bring-up, p28/p31 shape; own probe initrd):
#   guest root = overlayfs(lower = RO base ext4 on vda via ensure_image,
#   upper = fresh mke2fs RW ext4 on vdb at /newroot/mnt/rwupper); the
#   virtio-fs CAS serve side-mounted READ-ONLY at /newroot/mnt/agentvfs.
#   THREE live ticker shapes ride THROUGH TWO in-place rollbacks:
#     fpos-ticker   one kept-open fd, write(2) at f_pos per 300 ms — the
#                   kept-open-fd resurrection vector.
#     mmap-ticker   MAP_SHARED fixed 4 KiB window over a 4 KiB seed ring,
#                   64-byte counter record rewritten in place per 300 ms —
#                   the strongest resurrection demonstrator.
#     bash-ticker   the dig's own `echo $i >> log` per 500 ms (per-tick
#                   open(O_APPEND) + write + close) — the production log
#                   shape; the drain must leave it rewound and growing.
#   A poke between the rollbacks (fresh-fd append to fpos.log + pwrite into
#   the mmap ring's 'M' region) keeps the VISIBLE tree dirty so rollback #2
#   also carries a delta op for every rewound file.
#
# Drain sequence per rollback (guest init, spec §"the exact sequence"):
#   arm the dead-man watchdog (30 s guest-live, /dev/shm cancel-file;
#   best-effort FITHAW + SIGCONT-all on fire) → two-pass SIGSTOP sweep of
#   /proc with exclusions {self=PID 1, kthreadd, kthreads (ppid 2),
#   watchdog and its children} → all-T wait (≤100 ms polls inside a 30 s
#   budget — the p41 over-sleep lesson; timeout is a LOUD marker naming the
#   unstoppable pids) → sync + FIFREEZE (freeze-hold helper, spawned AFTER
#   the sweep) → P42_ATVERB → host: FC pause → tail checkpoint (harvest of
#   the frozen upper) → rollback verb (include_delta) → FC resume → GO →
#   FITHAW → rbdrain-apply (holder sweep vs the pack's op path set →
#   replace-apply → post-apply orphan verification → RBDRAIN line) →
#   SIGCONT the sweep set → cancel the watchdog → P42_DRAINED.
#
# Modes (P42_DRAIN):
#   1 (default) — drain ON. Gate: P42_VERDICT[fixed] — fpos and mmap logs
#                 byte-exactly the rewound (R1) content across BOTH
#                 rollbacks (post-apply sizes + final byte-audit); bash log
#                 rewound ("0" head) and still growing, NUL-free; all
#                 tickers alive post-CONT; open_rewound == [] on both verb
#                 responses; RBDRAIN viol=0 ∧ held=orphaned+closed ∧
#                 shared=0 on both rollbacks, held ≥ 2 (the fpos fd + the
#                 mmap mapping prove the sweep is real).
#   0           — drain OFF (today's pre-drain flow: freeze-first, no stop,
#                 in-place O_TRUNC apply). Gate: P42_VERDICT[off] — the
#                 pre-drain residual REPRODUCES: fpos log NUL-holed at
#                 exactly the rewound end (f_pos outlived the rewind), mmap
#                 ring ≠ the rewound seed (the ticker rewrote its record
#                 over the rewound content). PASS-DEMO — the A/B that makes
#                 the closure claim honest.
#
# Budgets (frozen before the runs): sweep/all-T 30 s, poll ≤ 100 ms,
# watchdog 30 s guest-live, freeze-hold 120 s, host GO waits 300 s.
# Usage: OUT=<dir> P42_DRAIN=0|1 bash scripts/spike/p42-block-drain.sh
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p42-block-drain}"
FIX=/mnt/disk/agentstate/fc-fixture
IID=fsdig8__pytest-5631
NYDUSD=$ROOT/target/release/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
DRAIN="${P42_DRAIN:-1}"
EXPECT=fixed; [ "$DRAIN" = "0" ] && EXPECT=off

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
for b in "$NYDUSD" "$FC"; do [ -x "$b" ] || { echo "missing $b" >&2; exit 1; }; done
[ -f "$FIX/$IID/boot.rafs" ] || { echo "fixture $IID missing (run fc_fixture.sh)" >&2; exit 1; }
[ -f "$FIX/vmlinuz-dax" ] || { echo "missing $FIX/vmlinuz-dax" >&2; exit 1; }
[ -d "$FIX/irfs-block-overlay" ] || { echo "missing $FIX/irfs-block-overlay (run block-overlay-initrd.sh)" >&2; exit 1; }
case "$DRAIN" in 0|1) ;; *) echo "P42_DRAIN must be 0|1" >&2; exit 1;; esac

rm -rf "$OUT"; mkdir -p "$OUT/images/uppers"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

gcc -static -O2 -Wall -Wextra -o "$OUT/p42probe" "$ROOT/scripts/spike/p42probe.c"
gcc -static -O2 -Wall -Wextra -o "$OUT/rbdrain-apply" "$ROOT/scripts/spike/rbdrain-apply.c"

# --- mini block-prepare (p28/p31 shape: daemon + root0 + ensure_image) ----
python3 - "$OUT" "$FIX/$IID" <<'PYEOF'
import json, sys
out, fix = sys.argv[1], sys.argv[2]
cfg = {
    "version": 2,
    "backend": {"type": "localfs", "localfs": {"dir": fix + "/blobs"}},
    "cache": {"type": "blobcache", "compressed": False, "validate": False,
              "filecache": {"work_dir": out + "/cache"}},
    "rafs": {"mode": "direct", "validate": False, "enable_xattr": True},
    "agentvfs": {"store": out + "/store", "branch": "main", "dax": False,
                 "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0,
                 "block": {"images_dir": out + "/images", "upper_mb": 512}},
}
open(out + "/cfg.json", "w").write(json.dumps(cfg))
PYEOF
"$NYDUSD" virtiofs --sock "$OUT/vhost.sock" --rlimit-nofile 0 \
  --apisock "$OUT/api.sock" --log-file "$OUT/nydusd.log" \
  --config "$OUT/cfg.json" --bootstrap "$FIX/$IID/boot.rafs" &
PIDS+=($!)
for _ in $(seq 150); do [ -S "$OUT/api.sock" ] && break; sleep 0.2; done
[ -S "$OUT/api.sock" ] || { tail -n 30 "$OUT/nydusd.log" >&2; echo "nydusd never came up" >&2; exit 1; }
api() {
  curl -sS --unix-socket "$OUT/api.sock" -X "$1" \
    ${3:+-H 'Content-Type: application/json' -d "$3"} "http://localhost$2"
}

truncate -s 512M "$OUT/images/upper-fresh.img"
mke2fs -q -t ext4 -F "$OUT/images/upper-fresh.img" > /dev/null
printf 'mkdir /upper\nmkdir /work\n' > "$OUT/mk.cmds"
debugfs -w -f "$OUT/mk.cmds" "$OUT/images/upper-fresh.img" > /dev/null 2>&1
rm -f "$OUT/mk.cmds"
ln -sfn "$OUT/images/upper-fresh.img" "$OUT/images/upper.img"
ROOT0=$(api POST /api/v2/agentvfs/checkpoint | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
[ -n "$ROOT0" ] || { echo "root0 checkpoint failed" >&2; exit 1; }
rep=$(api POST /api/v2/agentvfs/block/ensure_image "{\"root\": \"$ROOT0\", \"fresh_upper\": false}")
IMG=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin)['image'])")
[ -f "$IMG" ] || { echo "ensure_image failed: $rep" >&2; exit 1; }
ln -sfn "$IMG" "$OUT/images/base.ext4"

# --- probe initrd: the block overlay pair + the drain driver ---------------
PROBE=$OUT/irfs-p42
rm -rf "$PROBE"; cp -a "$FIX/irfs-block-overlay" "$PROBE"
cp "$OUT/p42probe" "$PROBE/bin/p42probe"
cp "$OUT/rbdrain-apply" "$PROBE/bin/rbdrain-apply"
mkdir -p "$PROBE/etc"
echo "$DRAIN" > "$PROBE/etc/p42-drain"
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
i=0; while [ ! -e /dev/vdb ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
[ -e /dev/vda ] && [ -e /dev/vdb ] || echo "ASRUN_FATAL: missing drive pair (vda/vdb)"
mkdir -p /robase /rwupper /newroot
mount -t ext4 -o ro /dev/vda /robase || echo "ASRUN_FATAL: base mount failed"
mount -t ext4 -o rw /dev/vdb /rwupper || echo "ASRUN_FATAL: upper mount failed"
mount -t overlay overlay -o lowerdir=/robase,upperdir=/rwupper/upper,workdir=/rwupper/work /newroot \
  || echo "ASRUN_FATAL: overlay mount failed"
if ! touch /newroot/.p42rw 2>/dev/null; then echo "ASRUN_FATAL: overlay root is read-only"; else rm -f /newroot/.p42rw; fi
# the control plane (the CAS tree the rollback moves), READ-ONLY: a guest
# write through it would be invisible to the harvest — the open_rewound==[]
# precondition gate rides on this.
mkdir -p /newroot/mnt/agentvfs
mount -t virtiofs -o ro agentvfs /newroot/mnt/agentvfs || echo "ASRUN_FATAL: side virtiofs mount failed"
# the upper reachable in the guest namespace for the FIFREEZE (Phase 34:
# the host harvest reads home blocks; only the freeze checkpoints jbd2).
mkdir -p /newroot/mnt/rwupper
mount -o move /rwupper /newroot/mnt/rwupper || echo "ASRUN_FATAL: upper move-mount failed"
mkdir -p /dev/shm
mount -t tmpfs tmpfs /dev/shm || echo "ASRUN_FATAL: tmpfs /dev/shm failed"
mkdir -p /ctl /dev/shm/p42
DRAIN=$(cat /etc/p42-drain 2>/dev/null || echo 1)
echo "P42_BUDGETS sweep_s=30 poll_ms=100 watchdog_s=30 freezehold_s=120 drain=$DRAIN"

export R=/newroot
export P=$R/p42
export CTL=/ctl
SHM=/dev/shm/p42
UPPER=$R/mnt/rwupper
FREEZEPID=""
WDPID=""
SWEPT=""

now_ms() { local u; read u _ < /proc/uptime; echo $(( ${u/.} * 10 )); }

phase_a() {
  mkdir -p $P
  echo SEED > $P/fpos.log                  # committed at R1 → REWOUND by both rollbacks
  echo 0 > $P/bash.log                     # ditto ("0\n" — the dig's ticker seed)
  p42probe mmap-seed $P/mmap.log || echo "ASRUN_FATAL: mmap-seed failed"
  cp $P/fpos.log $CTL/expected-fpos        # the R1 images, RAM-side (never
  cp $P/mmap.log $CTL/expected-mmap        # harvested — the byte-exact oracle)
  sync
  echo "P42_READY_A"
}

# freeze-hold spawn + wait for its frozen flag (tmpfs — writable under the
# freeze). Spawned AFTER the stop sweep: the spawned-after-sweep rule keeps
# it out of the stopped set.
freeze_arm() { # <tag>
  rm -f $SHM/frozen-$1 $SHM/thaw-$1
  p42probe freeze-hold $UPPER $SHM/frozen-$1 $SHM/thaw-$1 $1 &
  FREEZEPID=$!
  i=0; while [ ! -e $SHM/frozen-$1 ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done
  [ -e $SHM/frozen-$1 ] || echo "P42_FREEZE_TIMEOUT_$1"
}
thaw_now() { # <tag>
  touch $SHM/thaw-$1
  i=0
  while kill -0 $FREEZEPID 2>/dev/null && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done
  wait $FREEZEPID 2>/dev/null
  FREEZEPID=""
}

at_ckpt() { # freeze-only (checkpoints discard nothing — they pay no stop)
  sync
  freeze_arm C
  echo "P42_ATCKPT"
  read l < /dev/console
  thaw_now C
  echo "P42_CKPTDONE"
}

arm() {
  p42probe fpos-ticker $P/fpos.log $CTL/fpos.hb $CTL &
  FPOSPID=$!
  p42probe mmap-ticker $P/mmap.log $CTL/mmap.hb $CTL &
  MAPPID=$!
  # the dig's own ticker shape (replay_driver.py:716), counter values
  # intact: detached sh appending one counter line per 0.5 s with `>>`
  sh -c 'i=1; while [ ! -e "$CTL/bash.stop" ]; do echo $i >> "$P/bash.log"; i=$((i+1)); sleep 0.5; done' &
  BASHPID=$!
  sleep 1
  if kill -0 $FPOSPID 2>/dev/null && kill -0 $MAPPID 2>/dev/null && kill -0 $BASHPID 2>/dev/null; then
    echo "P42_ARMED_ALL"
  else
    echo "ASRUN_FATAL: a ticker died at arm"
  fi
}

# the dead-man watchdog: 30 s of GUEST-LIVE time (an FC pause stops the
# guest clock) without the cancel file → best-effort FITHAW + SIGCONT-all.
# A misfire is harmless (CONT on a running task is a no-op; FITHAW on an
# unfrozen sb errors and is ignored).
arm_watchdog() {
  ( i=0
    while [ $i -lt 300 ]; do
      [ -e $SHM/cancel ] && exit 0
      sleep 0.1; i=$((i+1))
    done
    echo "P42_WATCHDOG_FIRED"
    p42probe thaw $UPPER
    for s in /proc/[0-9]*; do
      pid=${s#/proc/}
      if [ "$pid" = "1" ] || [ "$pid" = "2" ]; then continue; fi
      kill -CONT $pid 2>/dev/null
    done
  ) &
  WDPID=$!
}

# the two-pass SIGSTOP sweep: repeat until a full pass finds no new
# unstopped pid (absorbs fork races). Exclusions: self = PID 1 (the init
# itself), kthreadd (2), kernel threads (ppid 2), the watchdog and its
# children (its current sleep — the watchdog must stay live to un-wedge).
sweep_stop() { # <watchdog pid> → SWEPT
  local wd=$1 pid pp st l rest new pass
  SWEPT=""
  pass=0
  while [ $pass -lt 20 ]; do
    new=0
    for s in /proc/[0-9]*/stat; do
      [ -r "$s" ] || continue
      pid=${s#/proc/}; pid=${pid%/stat}
      if [ "$pid" = "1" ] || [ "$pid" = "2" ] || [ "$pid" = "$wd" ]; then continue; fi
      read -r l < "$s" 2>/dev/null || continue
      rest=${l##*) }
      set -- $rest
      st=$1; pp=$2
      if [ "$pp" = "2" ] || [ "$pp" = "$wd" ]; then continue; fi
      case "$st" in
        R|S|D)
          if kill -STOP $pid 2>/dev/null; then new=1; SWEPT="$SWEPT $pid"; fi ;;
      esac
    done
    [ $new -eq 0 ] && break
    pass=$((pass+1))
  done
  echo "P42_SWEPT n=$(echo $SWEPT | wc -w) passes=$pass pids:$SWEPT"
}

# all-T wait: a task reaches state T only after its in-flight syscalls
# complete — at FIFREEZE there are then zero in-flight writes and zero
# blocked writers, and FITHAW releases nothing. ≤100 ms polls inside a
# 30 s budget (the p41 over-sleep lesson); timeout = LOUD, the watchdog
# un-wedges.
wait_all_t() {
  local t0 i notyet pid l rest
  t0=$(now_ms)
  i=0
  while [ $i -lt 300 ]; do
    notyet=""
    for pid in $SWEPT; do
      [ -r /proc/$pid/stat ] || continue      # gone mid-window (ESRCH-tolerant)
      read -r l < /proc/$pid/stat 2>/dev/null || continue
      rest=${l##*) }
      set -- $rest
      case "$1" in T|t) ;; *) notyet="$notyet $pid:$1" ;; esac
    done
    if [ -z "$notyet" ]; then echo "P42_ALL_T ms=$(( $(now_ms) - t0 ))"; return 0; fi
    sleep 0.1; i=$((i+1))
  done
  echo "P42_SWEEP_TIMEOUT unstoppable:$notyet"
  return 1
}

drain_rb() { # <n> — the full drained rollback sequence (see the header)
  local n=$1 t0 t1 t2 stop_ms l rc pid
  rm -f $SHM/cancel
  t0=$(now_ms)
  if [ "$DRAIN" = "1" ]; then
    arm_watchdog
    sweep_stop $WDPID
    wait_all_t || true
    stop_ms=$(( $(now_ms) - t0 ))
  else
    stop_ms=0
    SWEPT=""
  fi
  sync
  freeze_arm $n
  echo "P42_ATVERB_$n"
  read l < /dev/console          # the host's verb window runs here
  case "$l" in GO*) ;; *) echo "P42_BAD_GO_$n got=$l" ;; esac
  thaw_now $n                    # nothing is released — nobody was blocked
  if [ "$DRAIN" = "1" ]; then
    RBDRAIN_ROOT=$R rbdrain-apply $stop_ms
  else
    RBDRAIN_ROOT=$R rbdrain-apply 0 --inplace
  fi
  rc=$?
  [ $rc -eq 0 ] || echo "P42_DRAIN_FAIL_$n rc=$rc"
  # the rewound state, pre-CONT (the per-rollback byte-evidence)
  echo "P42_POST_RB$n fpos_size=$(wc -c < $P/fpos.log | tr -d ' ') mmap_size=$(wc -c < $P/mmap.log | tr -d ' ') bash_size=$(wc -c < $P/bash.log | tr -d ' ') bash_lines=$(wc -l < $P/bash.log | tr -d ' ')"
  t1=$(now_ms)
  if [ "$DRAIN" = "1" ]; then
    for pid in $SWEPT; do kill -CONT $pid 2>/dev/null; done
    touch $SHM/cancel
    wait $WDPID 2>/dev/null
  fi
  t2=$(now_ms)
  echo "P42_DRAINED_$n stop_ms=$stop_ms cont_ms=$((t2-t1))"
}

poke() { # <n> — legitimate post-rollback writes through FRESH fds: the
         # kept-open holders ride their orphans, so only a fresh-fd write
         # keeps the VISIBLE tree dirty for the second rollback's delta.
  echo "postrb$1" >> $P/fpos.log
  p42probe poke $P/mmap.log 100 "poke$1" || echo "ASRUN_FATAL: poke failed"
  sync
  echo "P42_POKED_$1"
}

stop_all() {
  local grew i
  if kill -0 $FPOSPID 2>/dev/null; then echo "P42_TICK_ALIVE fpos alive=1"; else echo "P42_TICK_ALIVE fpos alive=0"; fi
  if kill -0 $MAPPID 2>/dev/null; then echo "P42_TICK_ALIVE mmap alive=1"; else echo "P42_TICK_ALIVE mmap alive=0"; fi
  if kill -0 $BASHPID 2>/dev/null; then echo "P42_TICK_ALIVE bash alive=1"; else echo "P42_TICK_ALIVE bash alive=0"; fi
  # "still growing" evidence in guest-live time: bash.log must gain lines
  # post-RB2 (≤100 ms polls, 30 s budget — absorbs a p41-class over-sleep)
  grew=$(wc -l < $P/bash.log | tr -d ' ')
  i=0
  while [ "$grew" -lt 2 ] && [ $i -lt 300 ]; do sleep 0.1; grew=$(wc -l < $P/bash.log | tr -d ' '); i=$((i+1)); done
  echo "P42_BASH_GREW lines=$grew polls=$i"
  touch $CTL/stop $CTL/bash.stop
  sleep 3     # tickers exit their loops; orphans/visible files both stable now
  p42probe byte-audit $P/fpos.log $CTL/expected-fpos fpos
  p42probe byte-audit $P/mmap.log $CTL/expected-mmap mmap
  p42probe nul-scan $P/fpos.log fpos
  p42probe nul-scan $P/mmap.log mmap
  p42probe nul-scan $P/bash.log bash
  echo "P42_BASH head=$(head -1 $P/bash.log) lines=$(wc -l < $P/bash.log | tr -d ' ')"
  echo "P42_DUMP_FPOS_BEGIN"; od -An -tx1 -v $P/fpos.log | head -8; echo "P42_DUMP_FPOS_END"
  echo "P42_DUMP_MMAP_BEGIN"; od -An -tx1 -v $P/mmap.log | head -3; echo "P42_DUMP_MMAP_END"
  echo "P42_STOPPED"
}

phase_a
while :; do
  read l < /dev/console
  case "$l" in
    CKPT1)  at_ckpt ;;
    ARM)    arm ;;
    RB1)    drain_rb 1 ;;
    POKE1)  poke 1 ;;
    RB2)    drain_rb 2 ;;
    STOP)   stop_all ;;
    OFF)    break ;;
  esac
done
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p42.cpio.gz"

# --- boot -------------------------------------------------------------------
log "booting the block-arm drain probe (drain=$DRAIN, expect=$EXPECT)"
: > "$OUT/guest.log"
mkfifo "$OUT/fifo"; exec {FCFD}<>"$OUT/fifo"
( cd "$OUT" && exec "$FC" --api-sock fc.sock --id "p42-$$" ) <&"$FCFD" > "$OUT/guest.log" 2> "$OUT/fc.log" &
PIDS+=($!)
for _ in $(seq 100); do [ -S "$OUT/fc.sock" ] && break; sleep 0.1; done
[ -S "$OUT/fc.sock" ] || { tail -n 20 "$OUT/fc.log" >&2; echo "FC socket never appeared" >&2; exit 1; }
fcapi() {
  local code
  code=$(curl -sS --unix-socket "$OUT/fc.sock" -X "$1" -H 'Content-Type: application/json' \
           ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2")
  [[ $code == 2* ]] || { echo "fc $1 $2 -> $code"; exit 1; }
}
wait_guest() { # <marker> <timeout-s>
  local t0=$SECONDS
  until grep -q "$1" "$OUT/guest.log" 2>/dev/null; do
    (( SECONDS - t0 > $2 )) && { tail -n 40 "$OUT/guest.log" >&2; echo "timeout waiting for $1" >&2; exit 1; }
    grep -q 'ASRUN_FATAL\|Kernel panic' "$OUT/guest.log" && { tail -n 40 "$OUT/guest.log" >&2; echo "fatal in guest" >&2; exit 1; }
    sleep 0.1
  done
}

fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
fcapi PUT /boot-source "{
  \"kernel_image_path\": \"$FIX/vmlinuz-dax\",
  \"initrd_path\": \"$OUT/irfs-p42.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
}"
fcapi PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"$OUT/vhost.sock\", \"tag\": \"agentvfs\"}"
fcapi PUT /drives/vda "{\"drive_id\": \"vda\", \"path_on_host\": \"$OUT/images/base.ext4\", \"is_root_device\": false, \"is_read_only\": true}"
fcapi PUT /drives/vdb "{\"drive_id\": \"vdb\", \"path_on_host\": \"$OUT/images/upper.img\", \"is_root_device\": false, \"is_read_only\": false}"
fcapi PUT /actions '{"action_type": "InstanceStart"}'

echo "budgets (frozen pre-run): sweep/all-T=30s poll=100ms watchdog=30s freezehold=120s go_wait=300s" | tee "$OUT/summary.txt"

# --- seed → checkpoint R1 (freeze-only) → arm → 3 s → RB#1 → poke → RB#2 ---
wait_guest P42_READY_A 180
echo "CKPT1" > "$OUT/fifo"
wait_guest P42_ATCKPT 120
t0=$(date +%s%N)
fcapi PATCH /vm '{"state": "Paused"}'
rep=$(api POST /api/v2/agentvfs/checkpoint) || { echo "R1 checkpoint failed: $rep" >&2; exit 1; }
R1=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
[ -n "$R1" ] || { echo "no root in checkpoint response: $rep" >&2; exit 1; }
echo "$rep" | python3 -c "
import json, sys
h = json.load(sys.stdin).get('harvest') or {}
print(f'  R1 harvest: dirs={h.get(\"dirs\")} files={h.get(\"files\")} whiteouts={h.get(\"whiteouts\")} reused={h.get(\"reused\")}')" | tee -a "$OUT/summary.txt"
fcapi PATCH /vm '{"state": "Resumed"}'
t1=$(date +%s%N)
echo "GOCKPT" > "$OUT/fifo"
wait_guest P42_CKPTDONE 120
log "R1=$R1 (ckpt wall $(( (t1 - t0) / 1000000 )) ms)"
echo "  R1=$R1 ckpt_wall_ms=$(( (t1 - t0) / 1000000 ))" >> "$OUT/summary.txt"
echo "ARM" > "$OUT/fifo"
wait_guest P42_ARMED_ALL 120
log "tickers armed; 3 s of pre-rollback ticks"
sleep 3

drained_rollback() { # <n> <root>
  local n=$1 root=$2 rep t0 t1 tail
  echo "RB$n" > "$OUT/fifo"
  wait_guest "P42_ATVERB_$n" 300          # guest: swept (drain on) + frozen
  t0=$(date +%s%N)
  fcapi PATCH /vm '{"state": "Paused"}'
  rep=$(api POST /api/v2/agentvfs/checkpoint) || { echo "tail checkpoint failed: $rep" >&2; exit 1; }
  tail=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
  [ -n "$tail" ] || { echo "no tail root: $rep" >&2; exit 1; }
  echo "$rep" | python3 -c "
import json, sys
h = json.load(sys.stdin).get('harvest') or {}
print(f'  tail harvest #$n: dirs={h.get(\"dirs\")} files={h.get(\"files\")} whiteouts={h.get(\"whiteouts\")} reused={h.get(\"reused\")} dead={h.get(\"dead_slots\")}')" | tee -a "$OUT/summary.txt"
  rep=$(api POST /api/v2/agentvfs/rollback "{\"root\": \"$root\", \"include_delta\": true}") \
    || { echo "rollback verb failed" >&2; exit 1; }
  echo "$rep" >> "$OUT/rollback-responses.jsonl"
  echo "$rep" | python3 -c "
import json, sys
r = json.load(sys.stdin)
assert r.get('head') == '$root', f'rollback head wrong: {r}'
ops = r['delta']['ops']
ow = r['delta'].get('open_rewound', [])
print('  rollback verb #$n: head == target; delta ops=%d: %s' % (len(ops), ', '.join(f\"{o['op']}:{o['path']}\" for o in ops)))
print('  open-fd witness: %s' % (', '.join('%s(fds=%s%s)' % (e['path'], e['fds'], ',rewound' if e.get('rewound') else '') for e in ow) or '[]'))" \
    | tee -a "$OUT/summary.txt"
  fcapi PATCH /vm '{"state": "Resumed"}'
  echo "GO$n" > "$OUT/fifo"
  wait_guest "P42_DRAINED_$n" 300
  t1=$(date +%s%N)
  echo "  rollback #$n host-window wall: $(( (t1 - t0) / 1000000 )) ms" | tee -a "$OUT/summary.txt"
}

log "drained rollback #1 to R1 under live tickers (drain=$DRAIN)"
drained_rollback 1 "$R1"
sleep 2
echo "POKE1" > "$OUT/fifo"
wait_guest P42_POKED_1 120
sleep 2
log "drained rollback #2 to R1 under live tickers (drain=$DRAIN)"
drained_rollback 2 "$R1"
sleep 3

# --- collect -----------------------------------------------------------------
echo "STOP" > "$OUT/fifo"
wait_guest P42_STOPPED 300
echo "OFF" > "$OUT/fifo"

echo "== probe reports ==" | tee -a "$OUT/summary.txt"
grep -aE 'P42_(BUDGETS|SWEPT|ALL_T|DRAINED|POST_RB|BASH_GREW|BASH |AUDIT|SCAN|TICK_ALIVE|FPOS_REPORT|MMAP_REPORT)|RBDRAIN|RBAPPLIED' \
  "$OUT/guest.log" | sed 's/\r$//' | tee -a "$OUT/summary.txt"

# --- the gate -----------------------------------------------------------------
set +e
python3 - "$OUT/guest.log" "$EXPECT" "$OUT/rollback-responses.jsonl" <<'PYEOF' | tee -a "$OUT/summary.txt"
import json, re, sys
log, expect = open(sys.argv[1], errors="replace").read(), sys.argv[2]
bad = []

# hard error markers — any of these is a loud failure in BOTH modes
for pat, why in [
    (r"P42_TICK_DIED", "a ticker took a fatal signal (SIGBUS/SIGSEGV/...)"),
    (r"P42_WATCHDOG_FIRED", "the dead-man watchdog fired — the drain window exceeded 30 s guest-live"),
    (r"P42_SWEEP_TIMEOUT", "the all-T wait timed out (unstoppable pids named above)"),
    (r"P42_FREEZE_TIMEOUT", "the freeze-hold never reported frozen"),
    (r"P42_FREEZE_FAIL", "FIFREEZE failed"),
    (r"P42_FREEZEHOLD_TIMEOUT", "the freeze-hold self-thawed at its 120 s budget — the host window overran"),
    (r"P42_DRAIN_FAIL", "rbdrain-apply exited nonzero"),
    (r"P42_BAD_GO", "the drain window read a non-GO line off the console"),
]:
    m = re.search(pat + r"(\S*)", log)
    if m:
        bad.append(f"{m.group(0)}: {why}")

scans = {m[0]: {"size": int(m[1]), "nul": int(m[2]), "first": int(m[3]), "lines": int(m[4])}
         for m in re.findall(r"P42_SCAN (\S+) size=(\d+) nul=(\d+) first_nul_off=(-?\d+) lines=(\d+)", log)}
audits = {m[0]: {"size": int(m[1]), "expected": int(m[2]), "firstdiff": int(m[3])}
          for m in re.findall(r"P42_AUDIT (\S+) size=(\d+) expected=(\d+) firstdiff=(-?\d+)", log)}
for tag in ("fpos", "mmap", "bash"):
    if tag not in scans:
        bad.append(f"{tag}: NO SCAN (the probe or the audit died?)")
for tag in ("fpos", "mmap"):
    if tag not in audits:
        bad.append(f"{tag}: NO AUDIT")
alive = dict(re.findall(r"P42_TICK_ALIVE (\S+) alive=(\d)", log))
for tag in ("fpos", "mmap", "bash"):
    if alive.get(tag) != "1":
        bad.append(f"{tag} ticker not alive post-CONT across the rollbacks: {alive.get(tag)}")
grew = re.search(r"P42_BASH_GREW lines=(\d+)", log)
bash_head = re.search(r"P42_BASH head=(\S+) lines=(\d+)", log)

drains = []
for m in re.finditer(
        r"RBDRAIN ops=(\d+) stop_ms=(\d+) held=(\d+) orphaned=(\d+) closed=(\d+)"
        r" inplace=(\d+) shared=(\d+) viol=(\d+) apply_ms=(\d+) mode=(\S+)", log):
    drains.append(dict(ops=int(m[1]), stop_ms=int(m[2]), held=int(m[3]),
                       orphaned=int(m[4]), closed=int(m[5]), inplace=int(m[6]),
                       shared=int(m[7]), viol=int(m[8]), apply_ms=int(m[9]),
                       mode=m[10]))
if len(drains) != 2:
    bad.append(f"expected 2 RBDRAIN lines, found {len(drains)}")

post = {}
for m in re.finditer(
        r"P42_POST_RB(\d) fpos_size=(\d+) mmap_size=(\d+) bash_size=(\d+) bash_lines=(\d+)", log):
    post[int(m[1])] = dict(fpos=int(m[2]), mmap=int(m[3]),
                           bash=int(m[4]), bash_lines=int(m[5]))
for n in (1, 2):
    if n not in post:
        bad.append(f"missing P42_POST_RB{n} (the per-rollback rewound-state evidence)")

responses = []
try:
    responses = [json.loads(l) for l in open(sys.argv[3], errors="replace") if l.strip()]
except FileNotFoundError:
    bad.append("no rollback-responses.jsonl")
if responses and len(responses) != 2:
    bad.append(f"expected 2 rollback responses, found {len(responses)}")
for n, r in enumerate(responses, 1):
    ow = r.get("delta", {}).get("open_rewound") or []
    # Gate A (the precondition): the control plane is mounted RO — a
    # non-empty witness means a guest wrote through it and the drain's
    # closure proof is void. Fail loudly.
    if ow:
        bad.append(f"rollback #{n}: open_rewound == [] required on the block arm, got {ow}")
    paths = {o["path"] for o in r.get("delta", {}).get("ops", [])}
    for want in ("/p42/fpos.log", "/p42/mmap.log", "/p42/bash.log"):
        if want not in paths:
            bad.append(f"rollback #{n}: delta missing {want} (the poke/ticker shape broke)")

if not bad:
    if expect == "fixed":
        # Gate C: byte-exact rewound content across BOTH rollbacks
        if audits["fpos"]["firstdiff"] != -1 or audits["fpos"]["size"] != audits["fpos"]["expected"]:
            bad.append(f"fpos log NOT byte-exact: {audits['fpos']} — the kept-open fd resurrected")
        if audits["mmap"]["firstdiff"] != -1 or audits["mmap"]["size"] != audits["mmap"]["expected"]:
            bad.append(f"mmap ring NOT byte-exact: {audits['mmap']} — the MAP_SHARED mapping resurrected")
        if scans["fpos"]["nul"] != 0:
            bad.append(f"fpos log: {scans['fpos']['nul']} NUL bytes (first at {scans['fpos']['first']})")
        if scans["mmap"]["nul"] != 0:
            bad.append(f"mmap ring: {scans['mmap']['nul']} NUL bytes")
        for n in (1, 2):
            p = post.get(n)
            if p and (p["fpos"] != 5 or p["mmap"] != 4096 or p["bash"] != 2 or p["bash_lines"] != 1):
                bad.append(f"P42_POST_RB{n} not the rewound state: {p} (want fpos=5 mmap=4096 bash=2/1)")
        # the bash log: rewound and still growing, NUL-free
        if scans["bash"]["nul"] != 0:
            bad.append(f"bash log: {scans['bash']['nul']} NUL bytes (first at {scans['bash']['first']})")
        if not bash_head or bash_head.group(1) != "0":
            bad.append(f"bash log not rewound: {bash_head.groups() if bash_head else None}")
        if not grew or int(grew.group(1)) < 2:
            bad.append("bash log not growing post-RB2")
        # Gate B: the mechanism
        for i, d in enumerate(drains, 1):
            if d["mode"] != "replace":
                bad.append(f"RBDRAIN #{i}: mode={d['mode']} (want replace)")
            if d["viol"] != 0:
                bad.append(f"RBDRAIN #{i}: viol={d['viol']}")
            if d["held"] != d["orphaned"] + d["closed"]:
                bad.append(f"RBDRAIN #{i}: held={d['held']} != orphaned+closed={d['orphaned']+d['closed']}")
            if d["shared"] != 0:
                bad.append(f"RBDRAIN #{i}: shared={d['shared']} (hardlink fallback — the recorded residual)")
            if d["held"] < 2:
                bad.append(f"RBDRAIN #{i}: held={d['held']} < 2 — the sweep saw neither the fpos fd nor the mmap mapping")
    else:  # off — the pre-drain residual REPRODUCES (PASS-DEMO)
        if scans["fpos"]["nul"] == 0 or scans["fpos"]["first"] != 5:
            bad.append(f"DEMO MISSED: fpos log nul={scans['fpos']['nul']} first={scans['fpos']['first']} "
                       f"(want nul>0 at exactly the rewound end 5 — f_pos must outlive the in-place rewind)")
        if audits["fpos"]["firstdiff"] == -1 and audits["fpos"]["size"] == audits["fpos"]["expected"]:
            bad.append("DEMO MISSED: fpos log byte-exact — the kept-open fd did NOT resurrect")
        if audits["mmap"]["firstdiff"] == -1 and audits["mmap"]["size"] == audits["mmap"]["expected"]:
            bad.append("DEMO MISSED: mmap ring byte-exact — the MAP_SHARED mapping did NOT resurrect")
        for i, d in enumerate(drains, 1):
            if d["mode"] != "inplace":
                bad.append(f"RBDRAIN #{i}: mode={d['mode']} (want inplace — the pre-drain apply)")
        # the O_APPEND class stays safe in-place (mirrors the fs-arm
        # O_APPEND collapse): rewound and growing, NUL-free, in both modes
        if scans["bash"]["nul"] != 0:
            bad.append(f"bash log: {scans['bash']['nul']} NUL bytes")
        if not grew or int(grew.group(1)) < 2:
            bad.append("bash log not growing post-RB2")

for i, d in enumerate(drains, 1):
    print(f"  RBDRAIN #{i}: {d}")
verdict = "FAIL — " + "; ".join(bad) if bad else (
    "PASS (drain ON: fpos+mmap byte-exactly the rewound content across both rollbacks; bash rewound and growing; "
    "tickers alive; open_rewound == []; RBDRAIN viol=0 held=orphaned+closed shared=0 — the Phase 39 residual class "
    "CLOSED on the block arm)"
    if expect == "fixed" else
    "PASS-DEMO (drain OFF: the pre-drain residual reproduced — fpos NUL-holed at exactly the rewound end, "
    "mmap record resurrected over the rewound ring; the A/B that makes the closure claim honest)")
print(f"P42_VERDICT[{expect}]: {verdict}")
sys.exit(1 if bad else 0)
PYEOF
RC=$?
set -e

sleep 2
for _ in $(seq 20); do pgrep -x firecracker >/dev/null || break; sleep 0.5; done
cleanup   # reap the daemon + FC now (the exit trap would, at script end)
sleep 1
if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "WARN: firecracker/nydusd still running after the run" >&2
fi
echo "run wall: ${SECONDS}s (mode=$EXPECT, drain=$DRAIN)" | tee -a "$OUT/summary.txt"
exit $RC
