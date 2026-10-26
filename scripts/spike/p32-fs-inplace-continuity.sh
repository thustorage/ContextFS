#!/usr/bin/env bash
# p32 — FS-ARM IN-PLACE SWAP CONTINUITY (Phase 38; the §4aa surfaced
# hazard). The fs arm's in-place rollback swaps the served root under a
# RUNNING guest (no guest-side apply — the virtiofs tree just changes).
# The Phase-37 fs-arm probe dig scored the hazard class: ticker processes
# dead post-swap, one pytest exec SIGBUS (rc=-7), a getcwd ENOENT right
# after. This spike reproduces it deterministically and names the failing
# mechanism: an interactive fs-arm boot with live probes riding THROUGH
# TWO rollback swaps —
#   mmap-keep big.bin    rewound content, same size (the AUTO_INVAL hole)
#   mmap-keep doomed.bin deleted by the rollbacks (fallback semantics)
#   mmap-keep libpython  unchanged 15 MB overlay lib (the dig's victim
#                        class: a process faulting served-lib pages)
#   mmap-keep /bin/true  unchanged small base binary
#   cwd-sit              getcwd loop in an UNCHANGED dir (the ENOENT storm)
#   exec-loop            chroot'd execs: /bin/true 20/s + conda python
#                        every 5th (fresh interpreter+lib fault storms
#                        across the swap — the dig's SIGBUS shape)
#   ticker               the dig's casualty, verbatim-ish: a SERVED-binary
#                        process appending to a served log the rollbacks
#                        keep rewinding. Its continuity contract = alive at
#                        stop + clean per-tick op rc's (the TICKDBG lines,
#                        slp= per-sleep ms) + a present, clean exit report
#                        (rides the ctl tmpfs, echoed by init). The recorded
#                        "vanishes mid-exit ~half the runs" gremlin is
#                        RE-DIAGNOSED 2026-08-19 (4 runs): NOT death and NOT
#                        console/job-control — the first ≥0.5 s sleep after
#                        the SECOND FC pause/resume over-sleeps ~10 s
#                        (State S, hrtimer_nanosleep, no pending signals, on
#                        EITHER vCPU; self-reviving). The old fixed 8 s
#                        stop window ended before the over-sleep did, so the
#                        report landed after init moved on. An FC
#                        pause/resume timekeeping anomaly, NOT the fs arm
#                        (zero fs involvement in the wedged state; §4ab's
#                        forensics stand). Absorbed: the stop window polls
#                        for the report file.
#
# The probe binary itself is served (committed at R1): the long-lived
# probes' own text pages ride the swap. Probe STATE rides a tmpfs
# (unserved). The continuity contract (POSIX-shaped): NO SIGBUS anywhere;
# the deleted-file mmap keeps serving old bytes (the open-time
# fallback_blob); a surviving cwd stays resolvable; execs never fail; the
# ticker lives. Rewound-mmap pages faulted pre-swap may legitimately keep
# their old bytes (recorded as byte_v2/v3); pages faulted post-swap must
# see the rewound content.
#
# Usage: OUT=<dir> bash scripts/spike/p32-fs-inplace-continuity.sh
# P32_DAX=1 selects the DAX fixture and requires open.relless engagement.
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p32-fs-inplace-continuity}"
FIX=${FIX:-/mnt/disk/agentstate/fc-fixture}
# p122 era: the stock $FIX/vmlinuz needs virtiofs.ko in the initrd and the
# current shared irfs no longer carries it — the fs-arm default kernel
# (virtiofs built in) is the battery's posture now; KERNEL overrides.
IID=pytest-dev__pytest-5631
DAX=${P32_DAX:-0}
if [[ $DAX = 1 ]]; then
  KERNEL=${KERNEL:-$FIX/vmlinuz-rellessprobe}
else
  KERNEL=${KERNEL:-$FIX/vmlinuz-notify2probe}
fi
BOOT=boot.rafs
BLOBS=blobs
if [[ $DAX = 1 ]]; then BOOT=boot-dax.rafs; BLOBS=blobs-dax; fi
NYDUSD=$ROOT/target/release/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
for b in "$NYDUSD" "$FC"; do [ -x "$b" ] || { echo "missing $b" >&2; exit 1; }; done
[ -f "$FIX/$IID/$BOOT" ] || { echo "fixture $IID missing (run fc_fixture.sh)" >&2; exit 1; }

rm -rf "$OUT"; mkdir -p "$OUT"
if [[ $DAX = 1 ]]; then
  mkdir -p "$OUT/census"
  export AGENTVFS_CENSUS_DIR="$OUT/census"
fi
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

gcc -static -O2 -Wall -Wextra -o "$OUT/p32probe" "$ROOT/scripts/spike/p32probe.c"

# --- mini fs-arm prepare (NO block key: the guest root IS the served fs) --
python3 - "$OUT" "$FIX/$IID" "$BLOBS" <<'PYEOF'
import json, sys
out, fix, blobs = sys.argv[1:4]
cfg = {
    "version": 2,
    "backend": {"type": "localfs", "localfs": {"dir": fix + "/" + blobs}},
    "cache": {"type": "blobcache", "compressed": False, "validate": False,
              "filecache": {"work_dir": out + "/cache"}},
    "rafs": {"mode": "direct", "validate": False, "enable_xattr": True},
    "agentvfs": {"store": out + "/store", "branch": "main",
                 "dax": blobs == "blobs-dax",
                 "dax_prefixes": ["/opt/miniconda3", "/usr"],
                 "dax_exclude_prefixes": ["/opt/miniconda3/conda-meta"],
                 "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0},
}
open(out + "/cfg.json", "w").write(json.dumps(cfg))
PYEOF
"$NYDUSD" virtiofs --sock "$OUT/vhost.sock" --rlimit-nofile 0 \
  --apisock "$OUT/api.sock" --log-file "$OUT/nydusd.log" --log-level debug \
  --config "$OUT/cfg.json" --bootstrap "$FIX/$IID/$BOOT" &
PIDS+=($!)
for _ in $(seq 150); do [ -S "$OUT/api.sock" ] && break; sleep 0.2; done
[ -S "$OUT/api.sock" ] || { tail -n 30 "$OUT/nydusd.log" >&2; echo "nydusd never came up" >&2; exit 1; }
api() {
  curl -sS --unix-socket "$OUT/api.sock" -X "$1" \
    ${3:+-H 'Content-Type: application/json' -d "$3"} "http://localhost$2"
}

# --- probe initrd: fs-arm root mount + interactive probe driver -----------
PROBE=$OUT/irfs-p32
rm -rf "$PROBE"; cp -a "$FIX/irfs" "$PROBE"
cp "$OUT/p32probe" "$PROBE/bin/p32probe"
if [[ $DAX = 1 ]]; then touch "$PROBE/p32-dax"; fi
cat > "$PROBE/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
ip link set lo up 2>/dev/null || true
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /newroot
if [ -e /p32-dax ]; then
  mount -t virtiofs -o dax=inode agentvfs /newroot || echo "ASRUN_FATAL: virtiofs mount failed"
else
  mount -t virtiofs agentvfs /newroot || echo "ASRUN_FATAL: virtiofs mount failed"
fi
# probe control tmpfs: UNSERVED, so probe state rides through the root swap
# untouched; the probe BINARY is copied into the served tree in phase A and
# exec'd from there — the probes' own text pages ride the swap.
mkdir -p /newroot/tmp/p32/ctl
mount -t tmpfs tmpfs /newroot/tmp/p32/ctl || echo "ASRUN_FATAL: ctl tmpfs failed"

R=/newroot
P=$R/p32
CTL=$R/tmp/p32/ctl
LP=$(ls $R/opt/miniconda3/envs/*/lib/libpython3.9.so.1.0 2>/dev/null | head -1)
[ -n "$LP" ] || echo "ASRUN_FATAL: libpython probe target missing"

phase_a() {
  mkdir -p $P/dir/sub
  p32probe fill $P/big.bin 1048576 17        # v1 = 0x11, 1 MB (rewind target)
  echo 0 > $P/tick.log                       # committed at R1 → REWOUND (not deleted) by the rollbacks
  cp /bin/p32probe $P/p32probe               # the SERVED probe binary (committed at R1)
  sync
  echo "P32_READY_A"
}
phase_b() {
  p32probe fill $P/big.bin 1048576 34        # v2 = 0x22, SAME SIZE
  p32probe fill $P/doomed.bin 1048576 51     # 0x33; both rollbacks delete it
  mkdir -p $P/doomed-dir
  echo doomed > $P/doomed-dir/f
  sync
  echo "P32_READY_B"
}
arm() {
  $P/p32probe mmap-keep $P/big.bin big $CTL &
  $P/p32probe mmap-keep $P/doomed.bin doomed $CTL &
  $P/p32probe mmap-keep $LP libpy $CTL &
  $P/p32probe mmap-keep $R/bin/true bintrue $CTL &
  $P/p32probe cwd-sit $P/dir/sub $CTL &
  $P/p32probe exec-loop $CTL &
  $P/p32probe ticker $P/tick.log $CTL/hb $CTL &
  TICKER=$!
  sleep 2
  echo "P32_TICK_EARLY fds: $(ls /proc/$TICKER/fd 2>/dev/null | tr '\n' ' ') syscall: $(cat /proc/$TICKER/syscall 2>/dev/null | cut -d' ' -f1)"
  echo "P32_ARMED_ALL"
}
mutate_c() {
  p32probe fill $P/big.bin 1048576 68        # v3 = 0x44, same size again
  p32probe fill $P/doomed2.bin 65536 85      # 0x55; the second rollback deletes it
  sync
  echo "P32_READY_C"
}
stop_all() {
  # liveness BEFORE touching stop: the ticker exits its loop on the flag,
  # so a post-stop kill -0 would false-positive as death
  if kill -0 $TICKER 2>/dev/null; then
    echo "P32_TICK_ALIVE alive=1"
  else
    echo "P32_TICK_ALIVE alive=0"
  fi
  touch $CTL/stop
  sleep 8     # probes sweep + report; the ticker exits its loop
  # 2026-08-19: the first ≥0.5 s sleep after the SECOND FC pause/resume
  # over-sleeps ~10 s (4 runs; self-reviving; State S, no pending signals,
  # on EITHER vCPU — not death, not the fs, not a console artifact). The
  # old fixed window ended before the over-sleep did — the historical
  # "vanishes mid-exit ~half the runs". Poll for the report file; the
  # alive-but-silent dump below stays as the forensic backstop.
  for _ in $(seq 60); do
    [ -s $CTL/tick.report ] && break
    sleep 0.5
  done
  echo "P32_HB_TAIL_BEGIN"; tail -15 $CTL/hb 2>/dev/null; echo "P32_HB_TAIL_END"
  # the ticker's exit report, echoed by init from the ctl tmpfs (its own
  # final console printf rides best-effort; init's cat lands always)
  echo "P32_TICK_REPORTFILE_BEGIN"; cat $CTL/tick.report 2>/dev/null; echo "P32_TICK_REPORTFILE_END"
  if kill -0 $TICKER 2>/dev/null; then
    # alive past the report deadline — a TRUE wedge (the known ~10 s
    # over-sleep is absorbed by the poll above). Forensics: State/Sig
    # lines, wchan, last-CPU, per-vCPU LOC counters, syscall + stack
    # samples across a taskset nudge (2026-08-19: the over-sleep shape
    # was State S / hrtimer_nanosleep / no pending signals / either vCPU).
    echo "P32_TICK_FD_BEGIN"
    tr '\0' ' ' < /proc/$TICKER/cmdline; echo
    grep -E '^(State|SigQ|SigPnd|ShdPnd|SigBlk|SigCgt)' /proc/$TICKER/status 2>/dev/null
    echo "wchan: $(cat /proc/$TICKER/wchan 2>/dev/null)"
    awk '{print "last_cpu:", $39}' /proc/$TICKER/stat 2>/dev/null
    grep -E '^( *CPU|LOC)' /proc/interrupts 2>/dev/null
    echo "hb_head: $(tail -1 $CTL/hb 2>/dev/null)"
    echo "syscall: $(cat /proc/$TICKER/syscall 2>/dev/null)"
    cat /proc/$TICKER/stack 2>/dev/null
    taskset -pc 0 $TICKER 2>/dev/null || taskset -p 1 $TICKER 2>/dev/null
    echo "taskset rc=$? (pinned to vCPU0)"
    sleep 3
    echo "--- after taskset -pc 0:"
    grep -E '^State' /proc/$TICKER/status 2>/dev/null
    awk '{print "last_cpu:", $39}' /proc/$TICKER/stat 2>/dev/null
    grep -E '^LOC' /proc/interrupts 2>/dev/null
    echo "hb_head: $(tail -1 $CTL/hb 2>/dev/null)"
    cat $CTL/tick.report 2>/dev/null
    echo "syscall: $(cat /proc/$TICKER/syscall 2>/dev/null)"
    cat /proc/$TICKER/stack 2>/dev/null
    echo "P32_TICK_FD_END"
    kill -9 $TICKER 2>/dev/null
  else
    echo "P32_TICK_EXITED"
  fi
  echo "P32_STOPPED"
}

phase_a
while :; do
  read l < /dev/console
  case "$l" in
    GO_B)   phase_b ;;
    ARM)    arm ;;
    MUTATE) mutate_c ;;
    STOP)   stop_all ;;
    OFF)    break ;;
  esac
done
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p32.cpio.gz"

# --- boot -------------------------------------------------------------------
log "booting the fs-arm continuity probe"
: > "$OUT/guest.log"
mkfifo "$OUT/fifo"; exec {FCFD}<>"$OUT/fifo"
( cd "$OUT" && exec "$FC" --api-sock fc.sock --id "p32-$$" ) <&"$FCFD" > "$OUT/guest.log" 2> "$OUT/fc.log" &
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
    (( SECONDS - t0 > $2 )) && { tail -n 30 "$OUT/guest.log" >&2; echo "timeout waiting for $1" >&2; exit 1; }
    grep -q 'ASRUN_FATAL' "$OUT/guest.log" && { tail -n 30 "$OUT/guest.log" >&2; echo "fatal in guest" >&2; exit 1; }
    sleep 0.1
  done
}
checkpoint() { # pause → commit → resume; prints the root
  fcapi PATCH /vm '{"state": "Paused"}'
  local rep r
  rep=$(api POST /api/v2/agentvfs/checkpoint) || { echo "checkpoint verb failed" >&2; exit 1; }
  r=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
  [ -n "$r" ] || { echo "no root in checkpoint response: $rep" >&2; exit 1; }
  fcapi PATCH /vm '{"state": "Resumed"}'
  echo "$r"
}
inplace_rollback() { # <root> — pause → verb → resume (the fs arm: no guest apply)
  local t0 t1 rep
  t0=$(date +%s%N)
  fcapi PATCH /vm '{"state": "Paused"}'
  rep=$(api POST /api/v2/agentvfs/rollback "{\"root\": \"$1\", \"include_delta\": true}") \
    || { echo "rollback verb failed" >&2; exit 1; }
  fcapi PATCH /vm '{"state": "Resumed"}'
  t1=$(date +%s%N)
  echo "$rep" | python3 -c "
import json, sys
r = json.load(sys.stdin)
assert r.get('head') == '$1', f'rollback head wrong: {r}'
ops = r['delta']['ops']
print('  rollback verb: head == target; delta ops=%d: %s' % (len(ops), ', '.join(f\"{o['op']}:{o['path']}\" for o in ops)))" \
    | tee -a "$OUT/summary.txt"
  echo "  rollback verb wall: $(( (t1 - t0) / 1000000 )) ms" | tee -a "$OUT/summary.txt"
}

fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
fcapi PUT /boot-source "{
  \"kernel_image_path\": \"$KERNEL\",
  \"initrd_path\": \"$OUT/irfs-p32.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
}"
DAX_WINDOW=
if [[ $DAX = 1 ]]; then DAX_WINDOW=', "dax_window_size_mib": 512'; fi
fcapi PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"$OUT/vhost.sock\", \"tag\": \"agentvfs\"${DAX_WINDOW}}"
fcapi PUT /actions '{"action_type": "InstanceStart"}'

# --- cycle 1: gen A → R1 → gen B → arm → R2 → ROLLBACK 1 -------------------
wait_guest P32_READY_A 120
R1=$(checkpoint)
log "R1=$R1"
echo "GO_B" > "$OUT/fifo"
wait_guest P32_READY_B 120
echo "ARM" > "$OUT/fifo"
wait_guest P32_ARMED_ALL 120
R2=$(checkpoint)
log "R2=$R2 (probes armed, running across the checkpoint pause)"
sleep 2
log "in-place rollback #1 to R1 under live probes"
inplace_rollback "$R1"
sleep 3

# --- cycle 2: mutate → R3 → ROLLBACK 2 (cumulative swap churn) -------------
echo "MUTATE" > "$OUT/fifo"
wait_guest P32_READY_C 120
R3=$(checkpoint)
log "R3=$R3"
sleep 2
log "in-place rollback #2 to R1 under live probes"
inplace_rollback "$R1"
sleep 3

# --- collect ----------------------------------------------------------------
echo "STOP" > "$OUT/fifo"
wait_guest P32_STOPPED 120
echo "OFF" > "$OUT/fifo"

echo "== probe reports ==" | tee -a "$OUT/summary.txt"
grep -E 'P32_(MMAP_REPORT|SIGBUS|CWD_FAIL|CWD_REPORT|EXEC_FAIL|EXEC_SIGNALED|EXEC_REPORT|TICK_|TICK_ALIVE)' \
  "$OUT/guest.log" | tee -a "$OUT/summary.txt"
{ grep -a 'P32_TICKDBG' "$OUT/guest.log" | head -3
  echo "  ... (cadence in guest.log)"
  grep -a 'P32_TICKDBG' "$OUT/guest.log" | tail -3 ; } | sed 's/\r$//' | tee -a "$OUT/summary.txt"

# --- the continuity contract -------------------------------------------------
python3 - "$OUT/guest.log" <<'PYEOF' | tee -a "$OUT/summary.txt"
import re, sys
log = open(sys.argv[1], errors="replace").read()
bad = []
mmap_reports = re.findall(
    r"P32_MMAP_REPORT (\S+) pages=(\d+) ok=(\d+) sigbus=(\d+)", log)
for tag, pages, ok, sigbus in mmap_reports:
    if int(sigbus):
        bad.append(f"mmap-keep {tag}: {sigbus} SIGBUS faults in the sweep")
for tag in ("big", "doomed", "libpy", "bintrue"):
    if not any(r[0] == tag for r in mmap_reports):
        bad.append(f"mmap-keep {tag}: NO REPORT (the probe died?)")
sigbus_lines = re.findall(r"P32_SIGBUS \S+ page=\d+ phase=\S+", log)
if sigbus_lines:
    bad.append(f"run-phase SIGBUS lines: {len(sigbus_lines)}")
cwd = re.findall(r"P32_CWD_REPORT (\S+) checks=(\d+) fails=(\d+)", log)
if not cwd:
    bad.append("cwd-sit: NO REPORT (the probe died?)")
for tag, checks, fails in cwd:
    if int(fails):
        bad.append(f"cwd-sit {tag}: {fails}/{checks} getcwd failures")
m = re.search(r"P32_EXEC_REPORT runs=(\d+) failed=(\d+) signaled=(\d+) sigbus=(\d+)", log)
if m:
    runs, failed, signaled, sigbus = map(int, m.groups())
    if failed or signaled:
        bad.append(f"exec-loop: {failed} failed, {signaled} signaled ({sigbus} SIGBUS) of {runs}")
else:
    bad.append("exec-loop: NO REPORT (the probe died?)")
# the ticker's continuity evidence = alive at stop + every tick's op rc's
# clean (the TICKDBG cadence lines) + its exit report present and clean.
# The report rides the ctl tmpfs (echoed by init between the
# TICK_REPORTFILE markers) and the stop window polls for it: the first
# ≥0.5 s sleep after the second FC pause/resume over-sleeps ~10 s
# (2026-08-19, 4 runs — self-reviving; not death, not the fs), so a fixed
# window raced the report.
m = re.search(r"P32_TICK_ALIVE alive=(\d)", log)
if not m or m.group(1) != "1":
    bad.append("ticker died across the swap")
m = re.search(r"P32_TICK_REPORT ticks=(\d+) fails=(\d+)", log)
if not m:
    bad.append("ticker: NO REPORT (the loop never exited?)")
elif int(m.group(2)):
    bad.append(f"ticker: {m.group(2)} tick op failures of {m.group(1)} ticks")
ticks = re.findall(r"P32_TICKDBG i=(\d+) fd=(-?\d+)\((\d+)\) wrc=(-?\d+) crc=(\d+)", log)
if len(ticks) < 10:
    bad.append(f"ticker cadence: only {len(ticks)} ticks recorded")
for i, fd, oerrno, wrc, crc in ticks:
    if int(fd) < 0 or int(wrc) <= 0 or int(crc) != 0:
        bad.append(f"ticker op failure at i={i}: fd={fd} errno={oerrno} wrc={wrc} crc={crc}")
        break
print("P32_VERDICT: " + ("FAIL — " + "; ".join(bad) if bad
      else "PASS (no SIGBUS across two swaps, deleted-mmap served from fallback, cwd stable, execs clean, ticker alive)"))
sys.exit(1 if bad else 0)
PYEOF

if [[ $DAX = 1 ]]; then
  if ! grep -q '"open.relless":\[[1-9][0-9]*,' "$OUT"/census/census-fs-*.jsonl; then
    echo "P32_RELLESS: FAIL — DAX armed but no release-less open was counted" >&2
    exit 1
  fi
  echo "P32_RELLESS_ENGAGED" | tee -a "$OUT/summary.txt"
fi
