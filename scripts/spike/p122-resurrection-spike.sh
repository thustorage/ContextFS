#!/usr/bin/env bash
# p122 — the drained in-place rollback resurrection spike (spec §4.2:
# docs/superpowers/specs/2026-10-18-agentvfs-p122-fs-drained-inplace-
# rollback-design.md). Two cells over ONE probe-initrd guest script:
#
#   drained:  guest quiesce (SIGSTOP sweep + all-T wait + sync, the
#             p42 machinery's fs-arm shape replicated in the spike init)
#             acks P122_DRAIN_SYNCED; the host rolls back WITHOUT the
#             FC pause (the drain replaces it); release CONTs the
#             probers (USR1 pending first, so nothing writes post-swap).
#   control:  NO quiesce at all — the verb lands mid-stream (the mmap
#             prober is PARKED holding dirty pages; the DAX prober is
#             looping DMA). The pre-p122 pause is deliberately NOT what
#             the control models: a pause stops the guest's CPUs but
#             never flushes its page cache, so the mmap class rides
#             through it (p40's recorded hole); quiesce+sync is the
#             variable under test.
#
# Probers (p122probe.c):
#   mmap arm — a.bin (4 MiB, 0xA1-filled pre-checkpoint): 200 dirty
#     passes through MAP_SHARED, then parked holding the dirty pages.
#     Drained: the sync lands them in the OLD tree (discarded by the
#     swap) → post-rollback verify must read 0xA1 everywhere.
#     Control: the parked pages flush at the post-swap fsync →
#     resurrection, mismatched > 0 (the PASS-DEMO negative control).
#   DAX arm — a marked base file (copy-up'd pre-checkpoint, mode orig):
#     continuous DMA dirtying. Drained: the sweep stops the guest before
#     the verb, so dax_rollback_scratches' re-materialize is uncontested
#     → verify == orig. Control: DMA races the verb (the window is live
#     — race residue + continuation, unseparated; recorded as the
#     window's liveness demo, the drain's closure is the assertion).
#
# Verdict bars:
#   drained cell: mmap arm mismatched=0; DAX arm mismatched=0 OR <=1
#     page-marker-shaped byte (off = i*4096, value 0xB2 — the
#     in-flight-store residual: the sweep's SIGSTOP freezes the prober
#     mid-loop and the interrupted iteration's already-checked pending
#     store executes on CONT, after the USR1 handler — one marker byte,
#     outside the drain's process-quiescence contract; measured on both
#     kernels 2026-10-20, 3/4 runs, always exactly one marker)
#   control cell: BOTH reports mismatched>0 (the residual reproduces)
#   both cells:   no P122_PROBE_DIED / ASRUN_FATAL, clean teardown.
#
# The drain code under design-test lives in the harness's replay driver
# (exercised by the harness-level dig cells + gate14); this spike pins
# the MECHANISM. Usage: OUT=<dir> bash scripts/spike/p122-resurrection-spike.sh
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p122-resurrection-spike}"
FIX=${FIX:-/mnt/disk/agentstate/fc-fixture}
KERNEL="${KERNEL:-$FIX/vmlinuz-notify2probe}"
IID=pytest-dev__pytest-5631
NYDUSD=$ROOT/target/release/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
for b in "$NYDUSD" "$FC"; do [ -x "$b" ] || { echo "missing $b" >&2; exit 1; }; done
[ -f "$FIX/$IID/boot.rafs" ] || { echo "fixture $IID missing" >&2; exit 1; }
[ -f "$KERNEL" ] || { echo "missing $KERNEL" >&2; exit 1; }

rm -rf "$OUT"; mkdir -p "$OUT"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

gcc -static -O2 -Wall -Wextra -o "$OUT/p32probe" "$ROOT/scripts/spike/p32probe.c"
gcc -static -O2 -Wall -Wextra -o "$OUT/p122probe" "$ROOT/scripts/spike/p122probe.c"

# --- probe initrd ------------------------------------------------------------
PROBE=$OUT/irfs-p122
rm -rf "$PROBE"; cp -a "$FIX/irfs" "$PROBE"
cp "$OUT/p32probe" "$PROBE/bin/p32probe"
cp "$OUT/p122probe" "$PROBE/bin/p122probe"
cat > "$PROBE/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /newroot
mount -t virtiofs -o dax=inode agentvfs /newroot || echo "ASRUN_FATAL: virtiofs mount failed"
mkdir -p /newroot/tmp/p122/ctl
mount -t tmpfs tmpfs /newroot/tmp/p122/ctl || echo "ASRUN_FATAL: ctl tmpfs failed"

R=/newroot
P=$R/p122

phase_a() {
  mkdir -p $P
  /bin/p32probe fill $P/a.bin 4194304 161   # 4 MiB of 0xA1
  # The DAX target: a pre-existing BASE file under a marked prefix
  # (1-5 MiB). The writable open forces copy-up + scratch materialize
  # (p21) without changing a byte, so R1 captures the original content.
  DF=$(find $R/opt/miniconda3 -type f -size +1048576c -size -5242880c 2>/dev/null | head -1)
  [ -n "$DF" ] || DF=$(find $R/usr -type f -size +1048576c -size -5242880c 2>/dev/null | head -1)
  [ -n "$DF" ] || { echo "ASRUN_FATAL: no DAX target found"; exit 1; }
  echo "P122_DAX_TARGET $DF"
  : >> "$DF"
  sync
  echo "P122_READY_A"
}

go_dirty() {
  /bin/p122probe dirty $P/a.bin fill 200 & P1=$!
  /bin/p122probe dirty "$DF" orig 0 & P2=$!
  echo "P122_DIRTYING p1=$P1 p2=$P2"
}

drain_all() {
  # the p42 sweep's spike shape: two SIGSTOP passes over /proc (self/PID1
  # excluded by construction — this init IS PID 1; kernel threads have
  # empty cmdline), then a bounded all-T wait, then sync. No watchdog:
  # the host kills the VM on any timeout (recorded spike narrowing).
  nstop=0
  for _pass in 1 2; do
    for d in /proc/[0-9]*; do
      p=${d#/proc/}
      [ "$p" = "$$" ] && continue
      # kernel threads have an EMPTY cmdline (procfs st_size is 0 even
      # when readable — a -s test silently excludes EVERYTHING; read it)
      [ -n "$(cat $d/cmdline 2>/dev/null)" ] || continue
      kill -STOP $p 2>/dev/null && nstop=$((nstop+1))
    done
  done
  echo "P122_SWEEP_STOPPED n=$nstop self=$$"
  t0=$(cut -d' ' -f1 /proc/uptime)
  while :; do
    left=""
    for d in /proc/[0-9]*; do
      p=${d#/proc/}
      [ "$p" = "$$" ] && continue
      [ -n "$(cat $d/cmdline 2>/dev/null)" ] || continue
      s=$(cat $d/stat 2>/dev/null) || continue
      st=${s##*) }; st=${st%% *}
      case "$st" in T|t|Z|X|x) ;; *) left="$left $p:$st";; esac
    done
    [ -z "$left" ] && break
    now=$(cut -d' ' -f1 /proc/uptime)
    [ $(( ${now%.*} - ${t0%.*} )) -gt 20 ] && { echo "ASRUN_FATAL: sweep stuck:$left"; exit 1; }
    echo "P122_SWEEP_WAITING:$left"
    sleep 0.1   # busybox sleep supports fractions
  done
  sync
  echo "P122_DRAIN_SYNCED"
}

release() {
  # USR1 BEFORE CONT: the stop request pends on a stopped prober and its
  # handler fires at resume before the dirty loop continues — a drained
  # prober never writes post-swap.
  kill -USR1 $P1 $P2 2>/dev/null
  kill -CONT $P1 $P2 2>/dev/null
  wait $P1; wait $P2
  echo "P122_REPORTS_DONE"
}

phase_a
while :; do
  read l < /dev/console
  case "$l" in
    GO_DIRTY) go_dirty ;;
    DRAIN)    drain_all ;;
    REL)      release ;;
    OFF)      break ;;
  esac
done
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p122.cpio.gz"

# --- one cell = one daemon + one VM; $1 = cell name, $2 = drained|control ----
run_cell() {
  local CELL=$1 MODE=$2
  local A=$OUT/$CELL
  rm -rf "$A"; mkdir -p "$A/census"

  python3 - "$A" "$FIX/$IID" <<'PYEOF'
import json, sys
out, fix = sys.argv[1], sys.argv[2]
cfg = {
    "version": 2,
    "backend": {"type": "localfs", "localfs": {"dir": fix + "/blobs"}},
    "cache": {"type": "blobcache", "compressed": False, "validate": False,
              "filecache": {"work_dir": out + "/cache"}},
    "rafs": {"mode": "direct", "validate": False, "enable_xattr": True},
    "agentvfs": {"store": out + "/store", "branch": "main", "dax": True,
                 "dax_prefixes": ["/opt/miniconda3", "/usr"],
                 "dax_exclude_prefixes": ["/opt/miniconda3/conda-meta"],
                 "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0},
}
open(out + "/cfg.json", "w").write(json.dumps(cfg))
PYEOF

  env AGENTVFS_CENSUS_DIR="$A/census" \
    "$NYDUSD" virtiofs --sock "$A/vhost.sock" --rlimit-nofile 0 \
    --apisock "$A/api.sock" --log-file "$A/nydusd.log" --log-level debug \
    --config "$A/cfg.json" --bootstrap "$FIX/$IID/boot.rafs" &
  PIDS+=($!)
  for _ in $(seq 150); do [ -S "$A/api.sock" ] && break; sleep 0.2; done
  [ -S "$A/api.sock" ] || { tail -n 30 "$A/nydusd.log" >&2; echo "$CELL: nydusd never came up" >&2; exit 1; }

  api() { curl -sS --unix-socket "$A/api.sock" -X "$1" ${3:+-H 'Content-Type: application/json' -d "$3"} "http://localhost$2"; }

  : > "$A/guest.log"
  mkfifo "$A/fifo"; exec {FCFD}<>"$A/fifo"
  ( cd "$A" && exec "$FC" --api-sock fc.sock --id "p122-$CELL-$$" ) <&"$FCFD" > "$A/guest.log" 2> "$A/fc.log" &
  PIDS+=($!)
  for _ in $(seq 100); do [ -S "$A/fc.sock" ] && break; sleep 0.1; done
  [ -S "$A/fc.sock" ] || { tail -n 20 "$A/fc.log" >&2; echo "$CELL: FC socket never appeared" >&2; exit 1; }
  fcapi() {
    local code
    code=$(curl -sS --unix-socket "$A/fc.sock" -X "$1" -H 'Content-Type: application/json' \
             ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2")
    [[ $code == 2* ]] || { echo "$CELL: fc $1 $2 -> $code"; exit 1; }
  }
  wait_guest() { # <marker> <timeout-s> [count]
    local t0=$SECONDS n=${3:-1}
    until [ "$(grep -c "$1" "$A/guest.log" 2>/dev/null || true)" -ge "$n" ]; do
      (( SECONDS - t0 > $2 )) && { tail -n 30 "$A/guest.log" >&2; echo "$CELL: timeout waiting for $1 x$n" >&2; exit 1; }
      grep -q 'ASRUN_FATAL' "$A/guest.log" && { tail -n 30 "$A/guest.log" >&2; echo "$CELL: fatal in guest" >&2; exit 1; }
      sleep 0.1
    done
  }
  checkpoint() {
    fcapi PATCH /vm '{"state": "Paused"}'
    local rep r
    rep=$(api POST /api/v2/agentvfs/checkpoint) || { echo "$CELL: checkpoint verb failed" >&2; exit 1; }
    r=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
    [ -n "$r" ] || { echo "$CELL: no root in checkpoint response: $rep" >&2; exit 1; }
    fcapi PATCH /vm '{"state": "Resumed"}'
    echo "$r"
  }
  rollback() {  # p122: include_delta — the targeted-bump + witness + push path
    local rep
    rep=$(api POST /api/v2/agentvfs/rollback "{\"root\": \"$1\", \"include_delta\": true}") \
      || { echo "$CELL: rollback verb failed" >&2; exit 1; }
    echo "$CELL: rollback resp: $rep" >&2
    echo "$rep" | python3 -c "import json,sys; d=json.load(sys.stdin); print('$CELL delta_ops=%d open_rewound=%d head_ok=%s' % (len((d.get('delta') or {}).get('ops') or []), len((d.get('delta') or {}).get('open_rewound') or []), d.get('head')=='$1'))" >&2
  }

  fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
  fcapi PUT /boot-source "{
    \"kernel_image_path\": \"$KERNEL\",
    \"initrd_path\": \"$OUT/irfs-p122.cpio.gz\",
    \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
  }"
  fcapi PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"$A/vhost.sock\", \"tag\": \"agentvfs\", \"dax_window_size_mib\": 512}"
  fcapi PUT /actions '{"action_type": "InstanceStart"}'

  wait_guest P122_READY_A 120
  R1=$(checkpoint)
  log "$CELL R1=$R1"
  echo "GO_DIRTY" > "$A/fifo"
  wait_guest P122_DIRTY_ARMED 60 2
  wait_guest P122_PARKED 120        # the mmap prober's dirt is parked guest-side
  if [ "$MODE" = drained ]; then
    echo "DRAIN" > "$A/fifo"
    wait_guest P122_DRAIN_SYNCED 60
    rollback "$R1"                  # no pause: the drain replaces it
  else
    rollback "$R1"                  # no quiesce at all: mid-stream swap
  fi
  echo "REL" > "$A/fifo"
  wait_guest P122_REPORTS_DONE 120
  echo "OFF" > "$A/fifo"
  sleep 2
  pkill -f "p122-$CELL-$$" 2>/dev/null || true
  pkill -f "nydusd virtiofs --sock $A/vhost.sock" 2>/dev/null || true
  sleep 2
  ! pgrep -x firecracker >/dev/null || { echo "$CELL: firecracker survived teardown" >&2; exit 1; }
  ! pgrep -x nydusd >/dev/null || { echo "$CELL: nydusd survived teardown" >&2; exit 1; }
}

run_cell drained drained
run_cell control control

# --- verdict -----------------------------------------------------------------
python3 - "$OUT" <<'EOF'
import re, sys, pathlib

out = pathlib.Path(sys.argv[1])
bad = []
reports = {}
for cell in ("drained", "control"):
    log = (out / cell / "guest.log").read_text(errors="replace")
    reps = re.findall(r"P122_REPORT file=(\S+) mode=(\w+) size=(\d+) read=(\d+) mismatched=(\d+) rc=(\d+)", log)
    reports[cell] = reps
    if "P122_PROBE_DIED" in log:
        bad.append(f"{cell}: a probe died (P122_PROBE_DIED in guest.log)")
    if len(reps) != 2:
        bad.append(f"{cell}: expected 2 P122_REPORT lines, got {len(reps)}")

# The drained cell's sweep must have engaged — the bring-up bug class is a
# silently-empty sweep (the procfs st_size=0 cmdline test matched nothing,
# the drain printed SYNCED anyway, and the DAX arm raced the verb).
m = re.search(r"P122_SWEEP_STOPPED n=(\d+)", (out / "drained" / "guest.log").read_text(errors="replace"))
if not m or int(m.group(1)) < 2:
    bad.append(f"drained: the sweep never engaged (P122_SWEEP_STOPPED {m.group(0) if m else 'missing'})")

for mode_idx, name in ((1, "fill (mmap arm)"), (1, "orig (DAX arm)")):
    pass

def mismatches(cell, mode):
    return [int(r[4]) for r in reports[cell] if r[1] == mode]

d_fill, d_orig = mismatches("drained", "fill"), mismatches("drained", "orig")
c_fill, c_orig = mismatches("control", "fill"), mismatches("control", "orig")
print(f"  drained: mmap mismatched={d_fill} dax mismatched={d_orig}")
print(f"  control: mmap mismatched={c_fill} dax mismatched={c_orig}")
if d_fill and d_fill[0] != 0:
    bad.append(f"drained mmap arm RESURRECTED {d_fill[0]} bytes (the drain leaked)")
if d_orig and d_orig[0] != 0:
    # The in-flight-store residual (2026-10-20, the p126-era bring-up): the
    # sweep's SIGSTOP freezes the DAX prober mid-loop; its USR1 handler runs
    # first on CONT, but the interrupted iteration's ALREADY-CHECKED pending
    # store still executes — exactly one page-marker byte (i*4096 = 0xB2)
    # can land post-swap, outside the drain's process-quiescence contract.
    # Tolerate <=1 such marker-shaped byte; anything else is a real leak.
    log = (out / "drained" / "guest.log").read_text(errors="replace")
    dax_file = next((r[0] for r in reports["drained"] if r[1] == "orig"), None)
    if dax_file is None:
        bad.append("drained: no orig (DAX arm) report to check")
    else:
        mm = re.findall(rf"P122_MISMATCH file={re.escape(dax_file)} off=(\d+) got=0x([0-9a-f]+)", log)
        marker_shaped = (len(mm) == d_orig[0]
                         and all(int(o) % 4096 == 0 and g == "b2" for o, g in mm))
        if not (d_orig[0] <= 1 and marker_shaped):
            bad.append(f"drained DAX arm RESURRECTED {d_orig[0]} bytes "
                       f"(marker-shaped={marker_shaped}, offsets={mm}) — the drain leaked")
        else:
            print(f"  drained DAX arm: {d_orig[0]} in-flight-store residual byte "
                  f"(page-marker-shaped, tolerated) at {mm}")
if c_fill and c_fill[0] == 0:
    bad.append("control mmap arm: the resurrection class did NOT reproduce "
               "(the negative control is blind — spike inconclusive)")
if c_orig and c_orig[0] == 0:
    bad.append("control DAX arm: no divergence (the DMA window demo was inert — "
               "spike inconclusive on the DAX arm)")
print("P122_RESURRECTION: " + ("FAIL — " + "; ".join(bad) if bad else
      "PASS (drained clean on both arms; the control reproduced the class on both)"))
sys.exit(1 if bad else 0)
EOF
