#!/usr/bin/env bash
# p40 — FS-ARM IN-PLACE ROLLBACK REWOUND-LOG NUL HOLES (Phase 39; the
# "Recorded, not fixed" item surfaced by Phase 38, docs/explore.md). The fs
# arm's in-place rollback rewinds an appended log under a RUNNING guest;
# virtio-fs has no notify channel in this stack, and with WRITEBACK_CACHE
# negotiated the guest flushes dirty pages WHOLE: a per-tick writer
# invalidates the page at each open (no KEEP_CACHE), lands the tick at the
# STALE cached i_size in a fresh page, and flushes (offset 0, len = stale
# i_size) — rewound prefix + a ZERO RUN (the page's sparse middle) + the
# new ticks. The hole arrives INSIDE the payload. Three live ticker shapes
# ride THROUGH TWO rollbacks:
#   seekopen-ticker   fresh open + lseek(SEEK_END) per tick — the recorded
#                     hole class. GATED CLEAN post-fix.
#   bash-ticker       the dig's own `echo $i >> log` per tick (per-tick
#                     open(O_APPEND) + write + close) — the production log
#                     shape; same delivery, same hole. GATED CLEAN post-fix.
#   fpos-ticker       one kept-open fd, plain write(2) at f_pos — NOT a
#                     hole class: no per-tick open → no invalidation, the
#                     full STALE page re-flushes wholesale and every
#                     pre-rollback tick silently RESURRECTS (rollback
#                     defeated, not holed — fs-arm-side unfixable without
#                     a notify channel; the block arm's guest-side apply is
#                     the structural answer). Reported as the boundary
#                     witness: the scan must show seed + EVERY tick
#                     (lines == 1 + ticks). Phase 40: the verb now NAMES
#                     the vector too — both rollbacks' open_rewound must
#                     list /p40/fpos.log with rewound=false (guest-dirty
#                     only, never staged — the boundary class). seek.log
#                     must NOT be named (per-tick open/close: no kept-open
#                     fd at the rollback instant — the shrink window's
#                     hole class, not the kept-open class). GATED.
# Post-stop the guest byte-audits all three logs (nul-scan): size, NUL
# count, first NUL offset, line count.
#
# The Phase 39 fix (the per-node shrink window, armed on every swap-shrunk
# file and held for 2× max(entry, attr) timeout + 250 ms — sized past the
# guest's worst-case revalidation; deadline-only, no evidence hooks): (a)
# past-end collapse for direct writes; (b) stale-view flush
# reconstruction — a full-file flush sharing the rewound prefix has its
# zero run stripped and the nonzero suffix landed contiguously.
#
# Modes (P40_EXPECT):
#   fixed (default) — PASS: seek AND bash logs NUL-free across both
#                     rollbacks; fpos log shows the recorded
#                     wholesale-resurrection residual; tickers alive;
#                     per-tick op rc's clean.
#   hole            — the PRE-FIX demonstration: PASS means the hole
#                     reproduced — the seek log's first NUL sits exactly at
#                     the rewound end (first_nul_off == seed size), fpos
#                     resurrects as above.
#
# Usage: OUT=<dir> P40_EXPECT=fixed|hole bash scripts/spike/p40-stale-write-hole.sh
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p40-stale-write-hole}"
FIX=/mnt/disk/agentstate/fc-fixture
IID=pytest-dev__pytest-5631
NYDUSD=$ROOT/target/release/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
EXPECT="${P40_EXPECT:-fixed}"
SEED_SIZE=5   # "SEED\n"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
for b in "$NYDUSD" "$FC"; do [ -x "$b" ] || { echo "missing $b" >&2; exit 1; }; done
[ -f "$FIX/$IID/boot.rafs" ] || { echo "fixture $IID missing (run fc_fixture.sh)" >&2; exit 1; }
case "$EXPECT" in fixed|hole) ;; *) echo "P40_EXPECT must be fixed|hole" >&2; exit 1;; esac

rm -rf "$OUT"; mkdir -p "$OUT"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

gcc -static -O2 -Wall -Wextra -o "$OUT/p40probe" "$ROOT/scripts/spike/p40probe.c"

# --- mini fs-arm prepare (NO block key: the guest root IS the served fs) --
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
                 "dax_prefixes": ["/opt/miniconda3", "/usr"],
                 "dax_exclude_prefixes": ["/opt/miniconda3/conda-meta"],
                 "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0},
}
open(out + "/cfg.json", "w").write(json.dumps(cfg))
PYEOF
"$NYDUSD" virtiofs --sock "$OUT/vhost.sock" --rlimit-nofile 0 \
  --apisock "$OUT/api.sock" --log-file "$OUT/nydusd.log" --log-level debug \
  --config "$OUT/cfg.json" --bootstrap "$FIX/$IID/boot.rafs" &
PIDS+=($!)
for _ in $(seq 150); do [ -S "$OUT/api.sock" ] && break; sleep 0.2; done
[ -S "$OUT/api.sock" ] || { tail -n 30 "$OUT/nydusd.log" >&2; echo "nydusd never came up" >&2; exit 1; }
api() {
  curl -sS --unix-socket "$OUT/api.sock" -X "$1" \
    ${3:+-H 'Content-Type: application/json' -d "$3"} "http://localhost$2"
}

# --- probe initrd: fs-arm root mount + interactive probe driver -----------
PROBE=$OUT/irfs-p40
rm -rf "$PROBE"; cp -a "$FIX/irfs" "$PROBE"
cp "$OUT/p40probe" "$PROBE/bin/p40probe"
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
mount -t virtiofs agentvfs /newroot || echo "ASRUN_FATAL: virtiofs mount failed"
# probe control tmpfs: UNSERVED, so probe state rides through the root swap
# untouched; the probe BINARY is copied into the served tree in phase A and
# exec'd from there — the probes' own text pages ride the swap.
mkdir -p /newroot/tmp/p40/ctl
mount -t tmpfs tmpfs /newroot/tmp/p40/ctl || echo "ASRUN_FATAL: ctl tmpfs failed"

R=/newroot
P=$R/p40
CTL=$R/tmp/p40/ctl

phase_a() {
  mkdir -p $P
  echo SEED > $P/seek.log                 # committed at R1 → REWOUND by the rollbacks
  echo SEED > $P/fpos.log                 # ditto
  echo 0 > $P/bash.log                    # the dig's ticker shape (committed "0\n" at R1)
  cp /bin/p40probe $P/p40probe            # the SERVED probe binary (committed at R1)
  sync
  echo "P40_READY_A"
}
arm() {
  $P/p40probe seekopen-ticker $P/seek.log $CTL/seek.hb $CTL &
  SEEKPID=$!
  $P/p40probe fpos-ticker $P/fpos.log $CTL/fpos.hb $CTL &
  FPOSPID=$!
  # the dig's own ticker shape, verbatim (replay_driver.py:716): a detached
  # shell appending one counter line per 0.5 s with `>>` (per-tick
  # open(O_APPEND) + write + close — the production log-append class)
  # plain background (no setsid: the spike has no criu dump to escape) —
  # $! is the ticker's own sh pid, kill -0-able
  sh -c "i=1; while [ ! -e $CTL/bash.stop ]; do echo $i >> $P/bash.log; i=$((i+1)); sleep 0.5; done" &
  BASHPID=$!
  sleep 1
  kill -0 $SEEKPID 2>/dev/null && kill -0 $FPOSPID 2>/dev/null && kill -0 $BASHPID 2>/dev/null \
    && echo "P40_ARMED_ALL" || echo "ASRUN_FATAL: a ticker died at arm"
}
dump_bash() { # <tag> — byte snapshot of the dig-shape log between rollbacks
  echo "P40_DUMP_BASH_$1_BEGIN"
  od -An -tx1 -v $P/bash.log 2>/dev/null | head -5
  echo "P40_DUMP_BASH_$1_END"
}
stop_all() {
  # liveness BEFORE touching stop: the tickers exit their loops on the flag
  if kill -0 $SEEKPID 2>/dev/null; then echo "P40_TICK_ALIVE seek alive=1"; else echo "P40_TICK_ALIVE seek alive=0"; fi
  if kill -0 $FPOSPID 2>/dev/null; then echo "P40_TICK_ALIVE fpos alive=1"; else echo "P40_TICK_ALIVE fpos alive=0"; fi
  if kill -0 $BASHPID 2>/dev/null; then echo "P40_TICK_ALIVE bash alive=1"; else echo "P40_TICK_ALIVE bash alive=0"; fi
  touch $CTL/stop $CTL/bash.stop
  sleep 3     # tickers exit their loops; the fpos ticker's close flushes
  $P/p40probe nul-scan $P/seek.log seek
  $P/p40probe nul-scan $P/fpos.log fpos
  $P/p40probe nul-scan $P/bash.log bash
  echo "P40_DUMP_SEEK_BEGIN"; od -An -tx1 -v $P/seek.log | head -6; echo "P40_DUMP_SEEK_END"
  echo "P40_SEEK_TAIL_BEGIN"; tail -c 48 $P/seek.log | od -An -c; echo "P40_SEEK_TAIL_END"
  echo "P40_DUMP_FPOS_BEGIN"; od -An -tx1 -v $P/fpos.log | head -6; echo "P40_DUMP_FPOS_END"
  dump_bash FINAL
  echo "P40_STOPPED"
}

phase_a
while :; do
  read l < /dev/console
  case "$l" in
    ARM)    arm ;;
    DUMPBASH1) dump_bash RB1 ;;
    DUMPBASH2) dump_bash RB2 ;;
    STOP)   stop_all ;;
    OFF)    break ;;
  esac
done
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p40.cpio.gz"

# --- boot -------------------------------------------------------------------
log "booting the fs-arm stale-write-hole probe (expect=$EXPECT)"
: > "$OUT/guest.log"
mkfifo "$OUT/fifo"; exec {FCFD}<>"$OUT/fifo"
( cd "$OUT" && exec "$FC" --api-sock fc.sock --id "p40-$$" ) <&"$FCFD" > "$OUT/guest.log" 2> "$OUT/fc.log" &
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
  echo "$rep" >> "$OUT/rollback-responses.jsonl"
  echo "$rep" | python3 -c "
import json, sys
r = json.load(sys.stdin)
assert r.get('head') == '$1', f'rollback head wrong: {r}'
ops = r['delta']['ops']
ow = r['delta'].get('open_rewound', [])
print('  rollback verb: head == target; delta ops=%d: %s' % (len(ops), ', '.join(f\"{o['op']}:{o['path']}\" for o in ops)))
print('  open-fd witness: %s' % (', '.join('%s(fds=%s%s)' % (e['path'], e['fds'], ',rewound' if e.get('rewound') else '') for e in ow) or 'none'))" \
    | tee -a "$OUT/summary.txt"
  echo "  rollback verb wall: $(( (t1 - t0) / 1000000 )) ms" | tee -a "$OUT/summary.txt"
}

fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
fcapi PUT /boot-source "{
  \"kernel_image_path\": \"$FIX/vmlinuz\",
  \"initrd_path\": \"$OUT/irfs-p40.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
}"
fcapi PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"$OUT/vhost.sock\", \"tag\": \"agentvfs\"}"
fcapi PUT /actions '{"action_type": "InstanceStart"}'

# --- cycle: seed → R1 → arm+3 s → RB#1 → 4 s → RB#2 → 4 s → stop/scan ------
wait_guest P40_READY_A 120
R1=$(checkpoint)
log "R1=$R1 (seed logs committed)"
echo "ARM" > "$OUT/fifo"
wait_guest P40_ARMED_ALL 120
log "tickers armed; 3 s of pre-rollback appends"
sleep 3
log "in-place rollback #1 to R1 under live tickers"
inplace_rollback "$R1"
sleep 1.5
echo "DUMPBASH1" > "$OUT/fifo"
sleep 2.5
log "in-place rollback #2 to R1 under live tickers"
inplace_rollback "$R1"
sleep 1.5
echo "DUMPBASH2" > "$OUT/fifo"
sleep 2.5

# --- collect ----------------------------------------------------------------
echo "STOP" > "$OUT/fifo"
wait_guest P40_STOPPED 120
echo "OFF" > "$OUT/fifo"

echo "== probe reports ==" | tee -a "$OUT/summary.txt"
grep -E 'P40_(SCAN|TICK_ALIVE|SEEK_REPORT|FPOS_REPORT|TICK_DIED)' \
  "$OUT/guest.log" | tee -a "$OUT/summary.txt"
{ grep -a 'P40_SEEKDBG' "$OUT/guest.log" | head -3
  echo "  ... (cadence in guest.log)"
  grep -a 'P40_SEEKDBG' "$OUT/guest.log" | tail -3
  grep -a 'P40_FPOSDBG' "$OUT/guest.log" | head -3
  echo "  ... (cadence in guest.log)"
  grep -a 'P40_FPOSDBG' "$OUT/guest.log" | tail -3 ; } | sed 's/\r$//' | tee -a "$OUT/summary.txt"

# --- the hole contract --------------------------------------------------------
python3 - "$OUT/guest.log" "$EXPECT" "$SEED_SIZE" "$OUT/rollback-responses.jsonl" <<'PYEOF' | tee -a "$OUT/summary.txt"
import json, re, sys
log, expect, seed_size = open(sys.argv[1], errors="replace").read(), sys.argv[2], int(sys.argv[3])
bash_seed = 2  # "0\n"
bad = []
scans = {m[0]: {"size": int(m[1]), "nul": int(m[2]), "first": int(m[3]), "lines": int(m[4])}
         for m in re.findall(r"P40_SCAN (\S+) size=(\d+) nul=(\d+) first_nul_off=(-?\d+) lines=(\d+)", log)}
for tag in ("seek", "fpos", "bash"):
    if tag not in scans:
        bad.append(f"{tag}: NO SCAN (the probe or the audit died?)")
alive = re.findall(r"P40_TICK_ALIVE (\S+) alive=(\d)", log)
for tag, a in alive:
    if a != "1":
        bad.append(f"{tag} ticker died across the swap")
if len(alive) != 3:
    bad.append(f"missing liveness witnesses: {alive}")
for i, fd, oerrno, off, wrc, crc in re.findall(
        r"P40_SEEKDBG i=(\d+) fd=(-?\d+)\((\d+)\) off=(-?\d+) wrc=(-?\d+) crc=(-?\d+)", log):
    if int(fd) < 0 or int(off) < 0 or int(wrc) <= 0 or int(crc) != 0:
        bad.append(f"seek ticker op failure at i={i}: fd={fd} errno={oerrno} off={off} wrc={wrc} crc={crc}")
        break
for i, off, wrc in re.findall(r"P40_FPOSDBG i=(\d+) off=(-?\d+) wrc=(-?\d+)", log):
    if int(off) < 0 or int(wrc) <= 0:
        bad.append(f"fpos ticker op failure at i={i}: off={off} wrc={wrc}")
        break
died = re.findall(r"P40_TICK_DIED sig=(\d+)", log)
if died:
    bad.append(f"a ticker took a fatal signal: sig={died[0]}")
fpos_ticks = re.search(r"P40_FPOS_REPORT ticks=(\d+) fails=(\d+)", log)

# the verb-side witness (Phase 40): BOTH rollbacks must NAME the kept-open
# writable fds riding rewound files — the resurrection vectors, enumerable
# by the caller (a witness, not a fix)
responses = []
try:
    responses = [json.loads(l) for l in open(sys.argv[4], errors="replace") if l.strip()]
except FileNotFoundError:
    bad.append("no rollback-responses.jsonl (the verb responses were not captured)")
if responses and len(responses) != 2:
    bad.append(f"expected 2 rollback responses, found {len(responses)}")
for n, r in enumerate(responses, 1):
    ow = {e["path"]: e for e in r.get("delta", {}).get("open_rewound", [])}
    # the kept-open vector MUST be named: fpos.log (kept-open writable fd,
    # guest-dirty only — never staged, so not in the delta: rewound=false
    # pins the boundary class). seek.log is the per-tick open/close class
    # (the shrink window's hole class, not the kept-open class): at the
    # rollback instant its fd is closed, so it must NOT be named — a
    # mid-tick landing would be a ~0.2% coincidence, reported not gated.
    if "/p40/fpos.log" not in ow:
        bad.append(f"rollback #{n}: open-fd witness missing /p40/fpos.log (the kept-open resurrection vector must be NAMED)")
    if ow.get("/p40/fpos.log", {}).get("rewound") is not False:
        bad.append(f"rollback #{n}: /p40/fpos.log must be flagged rewound=false (guest-dirty only, never staged — the boundary class)")
    if "/p40/seek.log" in ow:
        print(f"note: rollback #{n}: seek.log caught mid-tick in the witness (~0.2% coincidence — per-tick open/close class): {ow['/p40/seek.log']}")

if not bad and len(scans) == 3:
    seek, fpos, bash = scans["seek"], scans["fpos"], scans["bash"]
    # the boundary witness (both modes): the kept-open fd's dirty pages
    # re-flush wholesale — seed + EVERY tick (incl. all pre-rollback ticks)
    # present ⇒ the recorded wholesale-resurrection residual, fs-arm-side
    # unfixable without a notify channel.
    total = int(fpos_ticks.group(1)) if fpos_ticks else -1
    if total < 0 or fpos["lines"] != 1 + total:
        bad.append(f"fpos log: lines={fpos['lines']} != 1 + ticks={total} — the wholesale-resurrection boundary moved (was the whole pre-rollback tail supposed to survive?)")
    if expect == "fixed":
        # the fix: both per-tick classes are byte-contiguous across both
        # rollbacks (the shrink window's collapse + flush reconstruction)
        if seek["nul"] != 0:
            bad.append(f"seek log: {seek['nul']} NUL bytes (first at {seek['first']}) — the shrink window did not hold")
        if bash["nul"] != 0:
            bad.append(f"bash log: {bash['nul']} NUL bytes (first at {bash['first']}) — the flush reconstruction did not hold")
    else:  # hole — the pre-fix demonstration
        if seek["nul"] == 0 or seek["first"] != seed_size:
            bad.append(f"DEMO MISSED: seek log nul={seek['nul']} first={seek['first']} (want nul>0 at exactly the rewound end {seed_size})")
        if bash["nul"] == 0 or bash["first"] != bash_seed:
            bad.append(f"DEMO MISSED: bash log nul={bash['nul']} first={bash['first']} (want nul>0 at exactly the rewound end {bash_seed})")

verdict = "FAIL — " + "; ".join(bad) if bad else (
    "PASS (seek+bash classes byte-contiguous across two in-place rollbacks; fpos wholesale-resurrection residual witnessed guest-side and NAMED in the verb's open_rewound)"
    if expect == "fixed" else
    "PASS-DEMO (the rewound-log NUL hole reproduced in both per-tick classes: first NUL exactly at the rewound end; fpos wholesale-resurrection boundary witnessed and NAMED in open_rewound)")
print(f"P40_VERDICT[{expect}]: {verdict}")
sys.exit(1 if bad else 0)
PYEOF
