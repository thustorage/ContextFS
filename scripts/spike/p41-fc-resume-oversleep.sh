#!/usr/bin/env bash
# p41 — FC PAUSE/RESUME OVER-SLEEP MINIMAL REPRO (2026-08-19). The p32
# spike's ticker gremlin, isolated: is a plain Firecracker guest's
# CLOCK_REALTIME nanosleep enough to reproduce the ~10-11 s over-sleep at
# the first >=0.5 s sleep after the SECOND Pause/Resume cycle — with ZERO
# agentvfs involvement (no nydusd, no virtiofs, no served pages)?
#
#   s500   p32's ticker shape: 500 ms clock_nanosleep(CLOCK_REALTIME)
#   s50    the exec-loop class: 50 ms (p32's unaffected control)
#
# Four pauses in p32's rhythm (checkpoint ~1 s, rollback ~50 ms, twice),
# each bracketed by guest-side marks carrying /proc/uptime, and every
# sleep line carries its CLOCK_MONOTONIC completion time — so the
# analyzer separates STRADDLERS (in-flight across a pause; expected
# extension ~= the pause length) from POST-RESUME starts (the p32
# anomaly class: an over-sleep with no pause to blame).
#   P41_REPRODUCED  a post-resume sleep exceeds req + 2 s of excess
#   P41_CLEAN       only straddle extensions (or nothing) observed
# Firing was ~half the runs in p32 (4/7) — gauge by repetition.
#
# Arms (VHOSTUSER env):
#   0 (default) — pure FC: no devices, no nydusd. RESULT 2026-08-19:
#                 8/8 CLEAN (2 pilots + 6 runs) — plain FC pause/resume +
#                 CLOCK_REALTIME nanosleep is NOT sufficient; p32's shape
#                 carries a necessary ingredient the minimal guest lacks.
#   1           — add the vhost-user ingredient: plain nydusd (NO agentvfs
#                 layer) serving the fixture bootstrap, virtiofs mounted,
#                 a light reader loop for FUSE traffic across the pauses.
#                 Discriminates "FC + vhost-user pause/resume" (the Gate
#                 12 warmup-9 neighborhood) from anything agentvfs-side.
#                 RESULT 2026-08-19: 7/7 CLEAN (pilot + 6 runs) — the
#                 device + traffic are not sufficient either. The untested
#                 ingredients, in suspicion order: the sleepers' SERVED
#                 text pages (p32's ticker rides the swap; both arms here
#                 run initrd-resident sleepers — a read-only plain-nydus
#                 mount can't carry a probe binary), the agentvfs swap
#                 DURING the pause (both arms idle the daemon through it),
#                 2 GiB guests, the 7-probe storm. The anomaly stays
#                 p32-shaped (4/7 there), absorbed spike-side by the p32
#                 poll window; mechanism open, recorded in docs/explore.md.
#   2           — v3: add the SERVED-TEXT + swap ingredients (v2's shape
#                 plus the agentvfs layer): the sleepers exec FROM the
#                 served tree (their text pages ride the swaps), and the
#                 pauses are p32's REAL five — checkpoint R1, checkpoint
#                 R2, rollback#1, checkpoint R3, rollback#2 — with the
#                 daemon committing/swapping DURING each pause. Still one
#                 sleeper pair, no probe storm, 256 MiB: the isolated
#                 delta over v2 is served-text + swap-during-pause.
#                 RESULT 2026-08-19: 7/7 CLEAN (pilot + 6 runs) — not
#                 sufficient either. 22/22 across the ladder; what remains
#                 is the 2 GiB guest RAM, the 7-probe storm (mmap/exec/cwd
#                 crossing the pauses), or a COMBINATION — the anomaly
#                 stays p32-shaped (4/7 there), absorbed spike-side by the
#                 p32 poll window; mechanism open, recorded in
#                 docs/explore.md.
#   3           — v4: v3's full shape PLUS both remaining ingredients at
#                 once: 2 GiB guest RAM (p32's mem_size_mib) and the
#                 p32-shaped 7-probe storm crossing the pauses — mmap-keep
#                 x4 (rewound big.bin, the deleted doomed.bin, 15 MB
#                 libpython, /bin/true), cwd-sit, exec-loop (/bin/true 20/s
#                 + conda python every 5th), and the 0.5 s ticker (its
#                 TICKDBG slp= lines double as a second sleeper class).
#                 Probes arm right after R1 and doomed.bin is born at MUT2,
#                 so all seven cross pauses 2-5 — exactly p32's exposure.
#                 Fills go through p32probe (p41probe has no fill
#                 subcommand — v3's `p41probe fill` calls were silent
#                 no-ops, so v3's checkpoint deltas were EMPTY; v4's are
#                 real, one more delta over v3-as-run). A P41_SLWATCH
#                 sampler polls the sleepers' State/SigPnd/wchan/syscall/
#                 vCPU at 2 Hz (guest uptime-stamped) for post-hoc
#                 forensics if the anomaly fires.
#                 RESULT 2026-08-19: 7/7 CLEAN (pilot + 6 runs, host load
#                 0.4-1.3 under the concurrent cargo-test loop) — BOTH
#                 remaining ingredients together are not sufficient either:
#                 29/29 across the ladder. Every isolable ingredient is now
#                 refuted in p41's shape (plain FC; +device+traffic; +
#                 served-text+swap-during-pause; +2 GiB+the full 7-probe
#                 storm). The anomaly stays p32-shaped (4/7 there): its
#                 trigger lives in p32's residual deltas (full rootfs
#                 fixture vs p41's 3-file scratch — p32's served tree IS
#                 the guest root; longer wall clock; the stop-window
#                 context) or their exact conjunction; absorbed spike-side
#                 by the p32 poll window; mechanism open, docs/explore.md.
#
# Usage: OUT=<dir> [VHOSTUSER=1|2|3] bash scripts/spike/p41-fc-resume-oversleep.sh
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p41-fc-resume-oversleep}"
FIX=/mnt/disk/agentstate/fc-fixture
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
NYDUSD=$ROOT/target/release/nydusd
VHOSTUSER=${VHOSTUSER:-0}

if pgrep -x firecracker >/dev/null || { [[ $VHOSTUSER != 0 ]] && pgrep -x nydusd >/dev/null; }; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
[ -x "$FC" ] || { echo "missing $FC" >&2; exit 1; }
[ -f "$FIX/vmlinuz" ] || { echo "missing $FIX/vmlinuz" >&2; exit 1; }
if [[ $VHOSTUSER != 0 ]]; then
  [ -x "$NYDUSD" ] || { echo "missing $NYDUSD" >&2; exit 1; }
  [ -f "$FIX/pytest-dev__pytest-5631/boot.rafs" ] || { echo "fixture boot.rafs missing" >&2; exit 1; }
fi

rm -rf "$OUT"; mkdir -p "$OUT"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

gcc -static -O2 -Wall -Wextra -o "$OUT/p41probe" "$ROOT/scripts/spike/p41probe.c"
if [[ $VHOSTUSER = 3 ]]; then
  # v4's storm rides p32probe (mmap-keep/cwd-sit/exec-loop/ticker/fill —
  # p41probe has none of those; in particular v3's `p41probe fill` was a
  # silent no-op, so v4 fills through p32probe for real mutation churn)
  gcc -static -O2 -Wall -Wextra -o "$OUT/p32probe" "$ROOT/scripts/spike/p32probe.c"
fi

# --- nydusd: v2 plain (NO agentvfs layer), v3 the agentvfs layer (v2 + the
#     served-text/swap ingredients) ------------------------------------------------
if [[ $VHOSTUSER = 1 ]]; then
  log "starting plain nydusd (no agentvfs section)"
  cat > "$OUT/cfg.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$FIX/pytest-dev__pytest-5631/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true }
}
JSON
elif [[ $VHOSTUSER = 2 || $VHOSTUSER = 3 ]]; then
  log "starting nydusd with the agentvfs layer (v3; v4 shares it)"
  cat > "$OUT/cfg.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$FIX/pytest-dev__pytest-5631/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": { "store": "$OUT/store", "branch": "main",
                "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0 }
}
JSON
fi
if [[ $VHOSTUSER != 0 ]]; then
  "$NYDUSD" virtiofs --sock "$OUT/vhost.sock" --rlimit-nofile 0 \
    --apisock "$OUT/api.sock" --log-file "$OUT/nydusd.log" \
    --config "$OUT/cfg.json" --bootstrap "$FIX/pytest-dev__pytest-5631/boot.rafs" &
  PIDS+=($!)
  for _ in $(seq 150); do [ -S "$OUT/vhost.sock" ] && break; sleep 0.2; done
  [ -S "$OUT/vhost.sock" ] || { tail -n 30 "$OUT/nydusd.log" >&2; echo "nydusd never came up" >&2; exit 1; }
fi

# --- minimal initrd: busybox + probe + init (virtiofs.ko in the vhost-user
#     arms — the pure-FC arm carries NO device by design) -------------------
PROBE=$OUT/irfs-p41
rm -rf "$PROBE"; mkdir -p "$PROBE/bin" "$PROBE/proc" "$PROBE/dev" "$PROBE/mnt"
cp "$(command -v busybox)" "$PROBE/bin/busybox"
cp "$OUT/p41probe" "$PROBE/bin/p41probe"
[[ $VHOSTUSER = 3 ]] && cp "$OUT/p32probe" "$PROBE/bin/p32probe"
if [[ $VHOSTUSER != 0 ]]; then
  # the module must match the FIXTURE's vmlinuz, not the host's running
  # kernel (2026-08-19: the host /lib/modules copy insmods as "invalid
  # module format" in the guest)
  mkdir -p "$PROBE/lib/modules"
  cp "$FIX/irfs/lib/modules/virtiofs.ko" "$PROBE/lib/modules/virtiofs.ko"
fi
case "$VHOSTUSER" in
2) cat > "$PROBE/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t devtmpfs devtmpfs /dev || true
insmod /lib/modules/virtiofs.ko
mkdir -p /newroot
mount -t virtiofs agentvfs /newroot || echo "ASRUN_FATAL: virtiofs mount failed"
mkdir -p /newroot/tmp/p41/ctl
mount -t tmpfs tmpfs /newroot/tmp/p41/ctl || echo "ASRUN_FATAL: ctl tmpfs failed"
R=/newroot
P=$R/p41
CTL=$R/tmp/p41/ctl
# v2's light FUSE traffic, kept so v3 = v2 + served-text + swaps
( while :; do ls /newroot > /dev/null 2>&1; sleep 0.1; done ) &
phase_a() {
  mkdir -p $P
  p41probe fill $P/big.bin 1048576 17
  echo SEED > $P/seed.log
  cp /bin/p41probe $P/p41probe     # the SERVED sleepers (text rides the swaps)
  sync
  echo P41_READY_A
}
arm() {
  $P/p41probe slp s500 500 90 &
  $P/p41probe slp s50 50 700 &
  echo P41_ARMED
}
phase_a
while :; do
  read l < /dev/console
  case "$l" in
    ARM)   arm ;;
    MUT2)  p41probe fill $P/big.bin 1048576 34; sync; echo P41_READY_M2 ;;
    MUT3)  p41probe fill $P/big.bin 1048576 68; sync; echo P41_READY_M3 ;;
    P*|R*) read u _ < /proc/uptime; echo "P41_MARK $l up=$u" ;;
    OFF)   break ;;
  esac
done
poweroff -f
EOF
;;
3) cat > "$PROBE/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t devtmpfs devtmpfs /dev || true
insmod /lib/modules/virtiofs.ko
mkdir -p /newroot
mount -t virtiofs agentvfs /newroot || echo "ASRUN_FATAL: virtiofs mount failed"
mkdir -p /newroot/tmp/p41/ctl
mount -t tmpfs tmpfs /newroot/tmp/p41/ctl || echo "ASRUN_FATAL: ctl tmpfs failed"
R=/newroot
P=$R/p41
CTL=$R/tmp/p41/ctl
LP=$(ls $R/opt/miniconda3/envs/*/lib/libpython3.9.so.1.0 2>/dev/null | head -1)
[ -n "$LP" ] || echo "ASRUN_FATAL: libpython probe target missing"
# v2's light FUSE traffic, kept so v4 = v3 + 2 GiB + the 7-probe storm
( while :; do ls /newroot > /dev/null 2>&1; sleep 0.1; done ) &
phase_a() {
  mkdir -p $P/dir/sub
  p32probe fill $P/big.bin 1048576 17     # v1 = 0x11 (REAL fill — p41probe has none)
  echo 0 > $P/tick.log                     # committed at R1 → REWOUND (not deleted) by the rollbacks
  cp /bin/p41probe $P/p41probe             # the SERVED sleepers (text rides the swaps)
  cp /bin/p32probe $P/p32probe             # the SERVED storm probes (text rides the swaps)
  sync
  echo P41_READY_A
}
slwatch() {
  # 2 Hz sampler over the sleepers: if the anomaly fires, the samples inside
  # the over-sleep window (from the P41_SLP lines' at=/mono=) carry the
  # State/SigPnd/wchan/syscall/vCPU forensics p32 captured by hand
  while [ ! -e $CTL/stop ]; do
    for pid in $(pidof p41probe 2>/dev/null); do
      read u _ < /proc/uptime
      echo "P41_SLWATCH up=$u pid=$pid state=$(awk '/^State:/{print $2}' /proc/$pid/status 2>/dev/null) sigpnd=$(awk '/^SigPnd:/{print $2}' /proc/$pid/status 2>/dev/null) wchan=$(cat /proc/$pid/wchan 2>/dev/null) syscall=$(cut -d' ' -f1 /proc/$pid/syscall 2>/dev/null) cpu=$(awk '{print $39}' /proc/$pid/stat 2>/dev/null)"
    done
    sleep 0.5
  done
}
arm() {
  # p32's storm minus doomed (born at MUT2, post-R1 — p32's phase_b shape):
  # every probe crosses pauses 2-5, exactly p32's exposure
  $P/p32probe mmap-keep $P/big.bin big $CTL &
  $P/p32probe mmap-keep $LP libpy $CTL &
  $P/p32probe mmap-keep $R/bin/true bintrue $CTL &
  $P/p32probe cwd-sit $P/dir/sub $CTL &
  $P/p32probe exec-loop $CTL &
  $P/p32probe ticker $P/tick.log $CTL/hb $CTL &
  $P/p41probe slp s500 500 90 &            # the instrument (served text)
  $P/p41probe slp s50 50 700 &
  slwatch &
  echo P41_ARMED
}
storm_stop() {
  touch $CTL/stop
  # p32's lesson: poll for the ticker report — a ~10 s over-sleep IS the
  # anomaly; a fixed window would race it
  for _ in $(seq 60); do [ -s $CTL/tick.report ] && break; sleep 0.5; done
  echo "P41_HB_TAIL_BEGIN"; tail -3 $CTL/hb 2>/dev/null; echo "P41_HB_TAIL_END"
  echo "P41_TICK_REPORTFILE_BEGIN"; cat $CTL/tick.report 2>/dev/null; echo "P41_TICK_REPORTFILE_END"
  echo P41_STORM_STOPPED
}
phase_a
while :; do
  read l < /dev/console
  case "$l" in
    ARM)   arm ;;
    MUT2)  p32probe fill $P/big.bin 1048576 34; p32probe fill $P/doomed.bin 1048576 51; sync
           $P/p32probe mmap-keep $P/doomed.bin doomed $CTL &   # deleted by both rollbacks
           echo P41_READY_M2 ;;
    MUT3)  p32probe fill $P/big.bin 1048576 68; p32probe fill $P/doomed2.bin 65536 85; sync; echo P41_READY_M3 ;;
    STORMSTOP) storm_stop ;;
    P*|R*) read u _ < /proc/uptime; echo "P41_MARK $l up=$u" ;;
    OFF)   break ;;
  esac
done
poweroff -f
EOF
;;
*) cat > "$PROBE/init" <<EOF
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t devtmpfs devtmpfs /dev || true
if [[ $VHOSTUSER = 1 ]]; then
  insmod /lib/modules/virtiofs.ko
  mount -t virtiofs agentvfs /mnt || echo "ASRUN_FATAL: virtiofs mount failed"
  # light FUSE traffic across the pauses (the p32 guest had it; pure-FC did not)
  ( while :; do ls /mnt > /dev/null 2>&1; cat /mnt/etc/hostname > /dev/null 2>&1; sleep 0.1; done ) &
fi
p41probe slp s500 500 90 &
p41probe slp s50 50 700 &
echo P41_INIT_DONE
while :; do
  read l < /dev/console
  case "\$l" in
    P*|R*)  read u _ < /proc/uptime; echo "P41_MARK \$l up=\$u" ;;
    OFF)    break ;;
  esac
done
poweroff -f
EOF
;;
esac
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p41.cpio.gz"

# --- boot (no block, no fs, no net) ----------------------------------------
log "booting the minimal repro guest"
: > "$OUT/guest.log"
mkfifo "$OUT/fifo"; exec {FCFD}<>"$OUT/fifo"
( cd "$OUT" && exec "$FC" --api-sock fc.sock --id "p41-$$" ) <&"$FCFD" > "$OUT/guest.log" 2> "$OUT/fc.log" &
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
pause_resume() { # <tag> <hold-s>
  echo "P$1" > "$OUT/fifo"
  fcapi PATCH /vm '{"state": "Paused"}'
  sleep "$2"
  fcapi PATCH /vm '{"state": "Resumed"}'
  echo "R$1" > "$OUT/fifo"
}

if [[ $VHOSTUSER = 3 ]]; then
  # v4: p32's RAM (2 GiB vs the ladder's 256 MiB)
  fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
else
  fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 256}'
fi
fcapi PUT /boot-source "{
  \"kernel_image_path\": \"$FIX/vmlinuz\",
  \"initrd_path\": \"$OUT/irfs-p41.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
}"
if [[ $VHOSTUSER != 0 ]]; then
  fcapi PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"$OUT/vhost.sock\", \"tag\": \"agentvfs\"}"
fi
fcapi PUT /actions '{"action_type": "InstanceStart"}'

if [[ $VHOSTUSER = 2 || $VHOSTUSER = 3 ]]; then
  # --- v3/v4: p32's REAL five pauses, daemon working through each -----------
  api() {
    curl -sS --unix-socket "$OUT/api.sock" -X "$1" \
      ${3:+-H 'Content-Type: application/json' -d "$3"} "http://localhost$2"
  }
  mark() { echo "$1" > "$OUT/fifo"; }
  checkpoint() { # <pause-tag>; prints the root
    mark "P$1"
    fcapi PATCH /vm '{"state": "Paused"}'
    local rep r
    rep=$(api POST /api/v2/agentvfs/checkpoint) || { echo "checkpoint verb failed" >&2; exit 1; }
    r=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
    [ -n "$r" ] || { echo "no root in checkpoint response: $rep" >&2; exit 1; }
    fcapi PATCH /vm '{"state": "Resumed"}'
    mark "R$1"
    echo "$r"
  }
  rollback() { # <pause-tag> <root>
    mark "P$1"
    fcapi PATCH /vm '{"state": "Paused"}'
    api POST /api/v2/agentvfs/rollback "{\"root\": \"$2\", \"include_delta\": true}" > /dev/null \
      || { echo "rollback verb failed" >&2; exit 1; }
    fcapi PATCH /vm '{"state": "Resumed"}'
    mark "R$1"
  }
  wait_guest P41_READY_A 120
  R1=$(checkpoint 1)
  log "R1=$R1"
  echo ARM > "$OUT/fifo"
  wait_guest P41_ARMED 60
  sleep 3
  echo MUT2 > "$OUT/fifo"
  wait_guest P41_READY_M2 60
  checkpoint 2 > /dev/null
  sleep 2
  log "in-place rollback #1 to R1"
  rollback 3 "$R1"
  sleep 3
  echo MUT3 > "$OUT/fifo"
  wait_guest P41_READY_M3 60
  checkpoint 4 > /dev/null
  sleep 2
  log "in-place rollback #2 to R1"
  rollback 5 "$R1"
  if [[ $VHOSTUSER = 3 ]]; then
    sleep 3
    log "stopping the probe storm (report poll — an over-sleep IS the anomaly)"
    echo STORMSTOP > "$OUT/fifo"
    wait_guest P41_STORM_STOPPED 120
  fi
else
  # --- v1/v2: four plain pauses in p32's rhythm -----------------------------
  wait_guest P41_INIT_DONE 60
  sleep 6                          # baseline
  log "cycle 1: checkpoint-like pause, then rollback-like"
  pause_resume 1 1
  sleep 4
  pause_resume 2 0.05
  sleep 6
  log "cycle 2: same pair again"
  pause_resume 3 1
  sleep 4
  pause_resume 4 0.05
fi
wait_guest 'P41_DONE s500' 90    # an over-sleep makes this late; 90 s headroom
echo OFF > "$OUT/fifo"
sleep 2

# --- analysis ----------------------------------------------------------------
python3 - "$OUT/guest.log" <<'PYEOF' | tee -a "$OUT/summary.txt"
import re, sys
logf = open(sys.argv[1], errors="replace").read()
marks = {}   # tag -> mono ms (guest uptime at the mark)
rows = {"s500": [], "s50": []}
for line in logf.splitlines():
    m = re.search(r"P41_MARK (\S+) up=([0-9.]+)", line)
    if m:
        marks[m.group(1)] = float(m.group(2)) * 1000
        continue
    m = re.search(r"P41_SLP (\S+) i=(\d+) req=(\d+) mono=(\d+) real=(\d+) at=(\d+)", line)
    if m:
        rows.setdefault(m.group(1), []).append(
            dict(i=int(m.group(2)), req=int(m.group(3)), mono=int(m.group(4)),
                 real=int(m.group(5)), at=int(m.group(6))))
pauses = []  # (tag, pause_ms, resume_ms)
for k in sorted({t[1:] for t in marks if t.startswith("P")}):
    if f"P{k}" in marks and f"R{k}" in marks:
        pauses.append((k, marks[f"P{k}"], marks[f"R{k}"]))
print("pauses: " + ", ".join(f"{t}={r-p:.0f}ms" for t, p, r in pauses))
anomalies, odd = [], []
# v4's second sleeper class: the p32-shaped ticker's 0.5 s sleeps. TICKDBG
# carries no absolute start, so pause attribution is bounded by the longest
# observed pause — anything beyond that excess is the same anomaly class.
ticks = [(int(m.group(1)), int(m.group(2)))
         for m in re.finditer(r"P32_TICKDBG i=(\d+).*? slp=(\d+)", logf)]
if ticks:
    longp = max((r - p for _, p, r in pauses), default=0)
    worst_t = max(ticks, key=lambda t: t[1])
    print(f"ticker: {len(ticks)} ticks, worst slp={worst_t[1]} ms (req=500) at i={worst_t[0]}")
    for i, slp in ticks:
        if slp - 500 - longp >= 2000:
            anomalies.append(f"ticker i={i} (unattributable to pauses <= {longp:.0f} ms): "
                             f"slp={slp} ms req=500 excess={slp-500-longp:.0f} ms")
for tag, rs in rows.items():
    if not rs:
        odd.append(f"{tag}: no sleep lines"); continue
    worst = max(rs, key=lambda r: r["mono"])
    print(f"{tag}: {len(rs)} sleeps, worst mono={worst['mono']} ms (req={worst['req']}) at i={worst['i']}")
    for r in rs:
        start = r["at"] - r["mono"]
        straddle = next(((t, p, q) for t, p, q in pauses if start < q and r["at"] > p), None)
        excess = r["mono"] - r["req"] - ((straddle[2] - straddle[1]) if straddle else 0)
        if excess >= 2000:
            where = f"straddles pause {straddle[0]}" if straddle else "post-resume start"
            anomalies.append(
                f"{tag} i={r['i']} ({where}): mono={r['mono']} real={r['real']} req={r['req']}"
                f" excess={excess:.0f} ms"
                + ("" if abs(r["mono"] - r["real"]) < 500 else f" REALTIME-divergent={r['real']-r['mono']} ms"))
print("P41_VERDICT: " + ("REPRODUCED — " + "; ".join(anomalies) if anomalies
      else "CLEAN (only straddle extensions, none anomalous)" if not odd
      else "ODD — " + "; ".join(odd)))
# informational spike: the verdict rides the report, not the exit code
PYEOF
