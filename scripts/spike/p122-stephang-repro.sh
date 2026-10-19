#!/usr/bin/env bash
# p122 step-hang repro — the gate14 column-B (drained in-place) failure:
# psf__requests-1921 reset, the trajectory's step-65 shape (start a
# background httpbin on the fixed port 8765, sleep 3, curl it) ran 3.0 s
# rc=0 in lineage inplace2 and burned the 180 s driver timeout (rc=124)
# in lineage inplace3 — deterministic, both runs, and only under
# in-place rollback (restore mode = the 48/48 column-A green). This
# spike isolates the mechanism on one guest:
#
#   phase A1: the step, first time (server S1 binds 8765, lives on)
#   phase A2: the step again, NO rollback — the repetition control
#             (a second server fails to bind; the curl hits S1)
#   drain+rollback to R0 (the p122 flow: sweep + sync + verb, no pause)
#   phase B1: the step again — the column-B shape (S1 survives the swap)
#   drain+rollback again, then phase C1 — the failing cell's lineage-3
#             shape (S1 has survived TWO swaps; v8 added this leg)
#
# The step runs through the driver's exact shape (python subprocess.run
# with stdout=PIPE + timeout) — /bin/steprun.py. On a timeout it dumps
# /proc stacks/wchan for the whole process group BEFORE reaping, so the
# hang names its kernel wait. Busybox userspace does the orchestration;
# the workload userland runs via chroot into the served rootfs.
#
# Verdict reading:
#   A2 hangs too  -> the fixed-port repetition alone (swap-independent;
#                    the restore envelope was hiding it by killing S1)
#   only B1 hangs -> the in-place swap/drain is implicated
#
# Usage: OUT=<dir> bash scripts/spike/p122-stephang-repro.sh
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p122-stephang-repro}"
FIX=${FIX:-/mnt/disk/agentstate/fc-fixture}
KERNEL="${KERNEL:-$FIX/vmlinuz-notify2probe}"
IID=psf__requests-1921
NYDUSD=$ROOT/target/release/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
for b in "$NYDUSD" "$FC"; do [ -x "$b" ] || { echo "missing $b" >&2; exit 1; }; done
[ -f "$FIX/$IID/boot-dax.rafs" ] || { echo "fixture $IID missing" >&2; exit 1; }

rm -rf "$OUT"; mkdir -p "$OUT"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

# --- probe initrd ------------------------------------------------------------
PROBE=$OUT/irfs-stephang
rm -rf "$PROBE"; cp -a "$FIX/irfs" "$PROBE"
mkdir -p "$PROBE/bin"
cat > "$PROBE/bin/steprun.py" <<'PYEOF'
# The driver's step shape verbatim (subprocess.run + PIPE + timeout),
# plus a /proc stack dump of the process group when the timeout fires.
import subprocess, sys, time, os, glob
t0 = time.monotonic()
cmd = ('cd /testbed && nohup python -m http.server 8765 '
       '> /tmp/httpbin.log 2>&1 & echo M1; echo $! > /tmp/httpbin.pid; '
       'echo M2; sleep 3; echo M3; curl -s -m 5 http://127.0.0.1:8765/ | '
       'head -c 200; echo M4; echo')
try:
    r = subprocess.run(["bash", "-c", cmd], cwd="/testbed",
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                       stdin=subprocess.DEVNULL, timeout=40)
    print(f"STEP_RESULT rc={r.returncode} t={time.monotonic()-t0:.1f} outlen={len(r.stdout)}")
except subprocess.TimeoutExpired as e:
    print(f"STEP_TIMEOUT t={time.monotonic()-t0:.1f} outlen={len(e.stdout or b'')}")
    captured = e.stdout or b""
    print("CAPTURED_STDOUT=" + repr(captured))
    # unfiltered: every task, with ppid + wchan + fd targets + kernel stack.
    for stat in sorted(glob.glob("/proc/[0-9]*/stat"), key=lambda p: int(p.split("/")[2])):
        try:
            pid = int(stat.split("/")[2])
            s = open(stat).read()
            comm = s[s.index("(") + 1:s.rindex(")")]
            rest = s[s.rindex(")") + 2:].split()
            state, ppid = rest[0], rest[1]
            wchan = open(f"/proc/{pid}/wchan").read().strip()
            cmdline = open(f"/proc/{pid}/cmdline", "rb").read().replace(b"\0", b" ").decode(errors="replace")[:110]
            print(f"PROCDUMP pid={pid} ppid={ppid} comm={comm} state={state} wchan={wchan} cmd={cmdline}")
            for fd in sorted(glob.glob(f"/proc/{pid}/fd/*"), key=lambda p: int(p.rsplit("/",1)[1])):
                try:
                    print(f"  FD pid={pid} {os.path.basename(fd)} -> {os.readlink(fd)}")
                except Exception:
                    pass
            if comm in ("bash", "curl", "head", "sleep"):
                try:
                    print(f"  STACK pid={pid}: " + " ".join(open(f"/proc/{pid}/stack").read().splitlines()))
                except Exception as ex:
                    print(f"  STACK pid={pid}: <{ex}>")
        except Exception:
            pass
    try:
        print("TCP: " + " | ".join(l.strip() for l in open("/proc/net/tcp").read().splitlines() if "22:0F" in l or "1F91" in l))
    except Exception:
        pass
    sys.stdout.flush()
PYEOF
cat > "$PROBE/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /dev 2>/dev/null; mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /newroot
mount -t virtiofs -o dax=inode agentvfs /newroot || echo "ASRUN_FATAL: virtiofs mount failed"
mkdir -p /newroot/tmp/p122/ctl
mount -t tmpfs tmpfs /newroot/tmp/p122/ctl || echo "ASRUN_FATAL: ctl tmpfs failed"
# procfs must exist INSIDE the chroot too (the served rootfs's /proc is an
# inert directory) — the timeout procdump reads /proc from the chroot
mount -t proc proc /newroot/proc 2>/dev/null || true
R=/newroot
PY=/opt/miniconda3/envs/testbed/bin/python
PIPFX="/opt/miniconda3/envs/testbed/bin/pip"
# steprun.py lives on the ctl tmpfs so the chroot'd python sees the same
# file at /tmp/p122/ctl/steprun.py regardless of fs rollbacks
cp /bin/steprun.py $R/tmp/p122/ctl/steprun.py

echo "STEPHANG_BOOTED"
while :; do
  read l < /dev/console
  case "$l" in
    PIP)    # stage httpbin offline from the baked mirror (the driver's exact
            # flow: both packages, the PIP_* env split; full output to the log)
      chroot $R env PIP_NO_INDEX=1 PIP_FIND_LINKS="/mirror/wheels/py3 /mirror/wheels/py36" \
        $PIPFX install --no-cache-dir pytest-httpbin httpbin
      echo "pip rc=$?"
      chroot $R $PIPFX show httpbin 2>&1 | grep -iE "location|name" 
      chroot $R ls /opt/miniconda3/envs/testbed/lib/python3.9/site-packages/ | grep -i httpbin
      chroot $R $PY -c "import sys; print('sys.path:', sys.path)"
      chroot $R $PY -c "import httpbin; print('httpbin import ok')" && echo "PIP_READY" ;;
    STEP)   chroot $R env PATH=/opt/miniconda3/envs/testbed/bin:/usr/bin:/bin:/usr/local/bin $PY /tmp/p122/ctl/steprun.py ;;
    WARM)   chroot $R env PATH=/opt/miniconda3/envs/testbed/bin:/usr/bin:/bin $PY -c "print('warm')" >/dev/null
            chroot $R /bin/bash -c "cd /tmp && echo warm > warm.bin && curl -s -m 2 http://127.0.0.1:1/ >/dev/null; true"
            echo "WARM_DONE" ;;
    DRAIN)
      for _pass in 1 2; do
        for d in /proc/[0-9]*; do
          p=${d#/proc/}
          [ "$p" = "$$" ] && continue
          [ -n "$(cat $d/cmdline 2>/dev/null)" ] || continue
          kill -STOP $p 2>/dev/null
        done
      done
      sync
      echo "P122_DRAIN_SYNCED" ;;
    REL)
      for d in /proc/[0-9]*; do kill -CONT ${d#/proc/} 2>/dev/null; done
      echo "P122_RELEASED" ;;
    OFF)    break ;;
  esac
done
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs.cpio.gz"

# --- boot (one cell, single daemon) -------------------------------------------
A=$OUT/cell
mkdir -p "$A/census"
python3 - "$A" "$FIX/$IID" <<'PYEOF'
import json, sys
out, fix = sys.argv[1], sys.argv[2]
cfg = {
    "version": 2,
    "backend": {"type": "localfs", "localfs": {"dir": fix + "/blobs-dax"}},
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
  --config "$A/cfg.json" --bootstrap "$FIX/$IID/boot-dax.rafs" &
PIDS+=($!)
for _ in $(seq 150); do [ -S "$A/api.sock" ] && break; sleep 0.2; done
[ -S "$A/api.sock" ] || { tail -n 30 "$A/nydusd.log" >&2; echo "nydusd never came up" >&2; exit 1; }

api() { curl -sS --unix-socket "$A/api.sock" -X "$1" ${3:+-H 'Content-Type: application/json' -d "$3"} "http://localhost$2"; }

: > "$A/guest.log"
mkfifo "$A/fifo"; exec {FCFD}<>"$A/fifo"
( cd "$A" && exec "$FC" --api-sock fc.sock --id "p122-stephang-$$" ) <&"$FCFD" > "$A/guest.log" 2> "$A/fc.log" &
PIDS+=($!)
for _ in $(seq 100); do [ -S "$A/fc.sock" ] && break; sleep 0.1; done
[ -S "$A/fc.sock" ] || { tail -n 20 "$A/fc.log" >&2; echo "FC socket never appeared" >&2; exit 1; }
fcapi() {
  local code
  code=$(curl -sS --unix-socket "$A/fc.sock" -X "$1" -H 'Content-Type: application/json' \
           ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2")
  [[ $code == 2* ]] || { echo "fc $1 $2 -> $code"; exit 1; }
}
wait_guest() { # <marker> <timeout-s> [min-count]
  local t0=$SECONDS n=${3:-1}
  until [ "$(grep -c "$1" "$A/guest.log" 2>/dev/null || true)" -ge "$n" ]; do
    (( SECONDS - t0 > $2 )) && { tail -n 40 "$A/guest.log" >&2; echo "timeout waiting for $1 x$n" >&2; exit 1; }
    grep -q 'ASRUN_FATAL' "$A/guest.log" && { tail -n 40 "$A/guest.log" >&2; echo "fatal in guest" >&2; exit 1; }
    sleep 0.2
  done
}

fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 4096}'
fcapi PUT /boot-source "{
  \"kernel_image_path\": \"$KERNEL\",
  \"initrd_path\": \"$OUT/irfs.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
}"
fcapi PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"$A/vhost.sock\", \"tag\": \"agentvfs\", \"dax_window_size_mib\": 512}"
fcapi PUT /actions '{"action_type": "InstanceStart"}'

wait_guest STEPHANG_BOOTED 120
echo "WARM" > "$A/fifo"; wait_guest WARM_DONE 120

# checkpoint R0 (the rollback target; the stdlib http.server needs no staging)
fcapi PATCH /vm '{"state": "Paused"}'
R0=$(api POST /api/v2/agentvfs/checkpoint | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
fcapi PATCH /vm '{"state": "Resumed"}'
log "R0=$R0"

echo "STEP" > "$A/fifo"   # A1: first run (server S1 binds and lives)
wait_guest "STEP_RESULT\|STEP_TIMEOUT" 90
echo "STEP" > "$A/fifo"   # A2: repetition control, NO rollback
wait_guest "STEP_RESULT\|STEP_TIMEOUT" 90 2

# drained in-place rollback to R0 (the p122 shape: quiesce+sync, no pause)
echo "DRAIN" > "$A/fifo"; wait_guest P122_DRAIN_SYNCED 60
api POST /api/v2/agentvfs/rollback "{\"root\": \"$R0\", \"include_delta\": true}" > "$A/rollback-resp.json"
python3 -c "import json; d=json.load(open('$A/rollback-resp.json')); print('rollback head_ok:', d.get('head')=='$R0', 'ops:', len((d.get('delta') or {}).get('ops') or []))" >&2
echo "REL" > "$A/fifo"; wait_guest P122_RELEASED 30

echo "STEP" > "$A/fifo"   # B1: the column-B shape (S1 survived the swap)
wait_guest "STEP_RESULT\|STEP_TIMEOUT" 90 3

# second drained rollback -> lineage 3 (the real failing cell's shape:
# step-65 burned at inplace3, i.e. after TWO in-place rollbacks)
echo "DRAIN" > "$A/fifo"; wait_guest P122_DRAIN_SYNCED 60 2
api POST /api/v2/agentvfs/rollback "{\"root\": \"$R0\", \"include_delta\": true}" > "$A/rollback-resp2.json"
echo "REL" > "$A/fifo"; wait_guest P122_RELEASED 30 2

echo "STEP" > "$A/fifo"   # C1: third lineage, S1 has survived two swaps
wait_guest "STEP_RESULT\|STEP_TIMEOUT" 90 4

echo "OFF" > "$A/fifo"
sleep 2
pkill -f "p122-stephang-$$" 2>/dev/null || true
pkill -f "nydusd virtiofs --sock $A/vhost.sock" 2>/dev/null || true
sleep 2

# --- verdict ------------------------------------------------------------------
tr -d '\r' < "$A/guest.log" | grep -E "STEP_RESULT|STEP_TIMEOUT|PROCDUMP" | sed 's/^/  /'
python3 - "$A/guest.log" <<'EOF'
import re, sys
log = open(sys.argv[1], errors="replace").read().replace("\r", "")
results = re.findall(r"STEP_RESULT rc=(\d+) t=([\d.]+)", log)
timeouts = re.findall(r"STEP_TIMEOUT t=([\d.]+)", log)
print(f"  step outcomes: ok={results} timeouts={timeouts}")
hangs = [len(results) + i for i in range(len(timeouts))]
# A2 = second step (index 1), B1 = third (index 2)
if not timeouts:
    print("STEPHANG_REPRO: NO HANG — the shape does not reproduce in isolation")
    sys.exit(0)
hang_idx = [len(re.findall(r'STEP_', log[:m.start()])) - 0 for m in re.finditer(r'STEP_TIMEOUT', log)]
# hang_idx is a 0-based step ordinal (count of prior STEP_ lines):
# A1=0 A2=1 B1=2 C1=3
print(f"  hangs at step ordinals (0-based: A1=0 A2=1 B1=2 C1=3): {hang_idx}")
late = [h for h in hang_idx if h >= 2]   # B1/C1 = post-rollback hangs
if late and 1 not in hang_idx:
    print("STEPHANG_REPRO: REPRODUCED, swap/drain-implicated (A2 clean, post-rollback hangs)")
elif 1 in hang_idx:
    print("STEPHANG_REPRO: REPRODUCED, repetition-implicated (A2 hangs with no rollback)")
else:
    print("STEPHANG_REPRO: mixed/unclear — read the dumps")
sys.exit(0)
EOF
