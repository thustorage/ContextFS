#!/usr/bin/env bash
# p39 — NEGATIVE-ENTRY-CACHE COHERENCE ENVELOPE (Phase 39 spike).
#
# The recorded Part-1 gap: the reset dig's frozen trajectory has zero
# delete/move ops, so the pre-registered negative-caching risk — a path
# probed missing (negative dentry cached in the guest), then made
# existent by a rollback — was never exercised. This spike closes it
# deterministically on the FS arm in IN-PLACE rollback mode (the exposed
# mode: restore rewinds the guest dcache wholesale — coherent by
# construction; in-place swaps the served root under a running guest, and
# Phase 38's precise generation bumps cannot reach a negative dentry —
# it carries no inode, so the entry_timeout is its only coherence
# mechanism).
#
# Sequence (guest-side, driven through the console channel like p32):
#   1. boot, settle
#   2. create F (served, pattern-filled, verified)
#   3. checkpoint c1 (F exists, committed)
#   4. rm F; stat F at 5 ms for 1.2 s — installs the cached negative and
#      hammers it (~240 probes; with the knob ON only the install + ~1 TTL
#      refresh reach the daemon — the census lookup.enoent_miss window
#      delta vs the probe count is the absorption witness)
#   5. in-place rollback to c1 (pause → verb → resume; the same primitive
#      as the harness's AGENTVFS_FC_ROLLBACK=inplace fs-arm path)
#   6. the await-visible stat loop (10 ms) rides THROUGH the swap; time to
#      first success is measured host-side from the resume
#      (resume→marker console latency ≪ the 1 s envelope)
#   7. F content re-verified byte-for-byte on visibility
#
# ASSERTS (arm ON, NEG=1): F becomes visible; host time-to-visible from
# resume ≤ entry_timeout (1.0 s) + 250 ms slack (the census/harness sample
# margin); content ok; census window miss-delta ≪ probe count (absorption).
# Control arm (NEG=0): immediate visibility (first post-resume probe
# re-issues the lookup) and window miss-delta ≈ probe count (the counter
# methodology check).
#
# One boot cycle per invocation. Stability = run it 3× (RUN=on-1..3);
# control = RUN=off-1 NEG=0.
#
# Usage: RUN=on-1 NEG=1 bash scripts/spike/p39-negcache-envelope.sh
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SPIKE_OUT=${SPIKE_OUT:-$ROOT/benchmarks/agent-state/out/p39-envelope-1}
RUN=${RUN:-on-1}
NEG=${NEG:-1}
OUT=$SPIKE_OUT/$RUN
FIX=/mnt/disk/agentstate/fc-fixture
IID=pytest-dev__pytest-5631
NYDUSD=$ROOT/target/release/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
for b in "$NYDUSD" "$FC"; do [ -x "$b" ] || { echo "missing $b" >&2; exit 1; }; done
[ -f "$FIX/$IID/boot.rafs" ] || { echo "fixture $IID missing (run fc_fixture.sh)" >&2; exit 1; }

rm -rf "$OUT"; mkdir -p "$OUT" "$OUT/census"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }
now_ms() { date +%s%3N; }

gcc -static -O2 -Wall -Wextra -o "$OUT/p39probe" "$ROOT/scripts/spike/p39probe.c"

# --- mini fs-arm prepare (p32 precedent; entry_timeout is the envelope) ------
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

# The knob arms at AgentVfs::new from the daemon env (default ON; =0 opts
# out, bit-for-bit the bare-ENOENT reply shape).
export AGENTVFS_CENSUS_DIR="$OUT/census"
if [[ $NEG == 1 ]]; then unset AGENTVFS_NEG_ENTRY_CACHE || true; else export AGENTVFS_NEG_ENTRY_CACHE=0; fi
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

# --- probe initrd (p32 precedent: fs-arm root mount + console driver) --------
PROBE=$OUT/irfs-p39
rm -rf "$PROBE"; cp -a "$FIX/irfs" "$PROBE"
cp "$OUT/p39probe" "$PROBE/bin/p39probe"
cat > "$PROBE/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /newroot
mount -t virtiofs agentvfs /newroot || echo "ASRUN_FATAL: virtiofs mount failed"
mkdir -p /newroot/p39
echo "P39_INIT_DONE"
P=/newroot/p39/negf
while :; do
  read l < /dev/console
  case "$l" in
    SETUP)   /bin/p39probe setup $P 65536; sync; echo "P39_READY_A" ;;
    RM_PROBE) rm -f $P; /bin/p39probe probe-miss $P 1200 5000; echo "P39_MISSPROBE_DONE" ;;
    AWAIT)   /bin/p39probe await-visible $P 10 8000; echo "P39_AWAIT_DONE" ;;
    OFF)     break ;;
  esac
done
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p39.cpio.gz"

# --- boot --------------------------------------------------------------------
log "booting the p39 envelope probe (arm: NEG=$NEG)"
: > "$OUT/guest.log"
mkfifo "$OUT/fifo"; exec {FCFD}<>"$OUT/fifo"
( cd "$OUT" && exec "$FC" --api-sock fc.sock --id "p39-$$" ) <&"$FCFD" > "$OUT/guest.log" 2> "$OUT/fc.log" &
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

# --- boot --------------------------------------------------------------------
fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
fcapi PUT /boot-source "{
  \"kernel_image_path\": \"$FIX/vmlinuz\",
  \"initrd_path\": \"$OUT/irfs-p39.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
}"
fcapi PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"$OUT/vhost.sock\", \"tag\": \"agentvfs\"}"
fcapi PUT /actions '{"action_type": "InstanceStart"}'

# --- the sequence ------------------------------------------------------------
wait_guest P39_INIT_DONE 120
echo "SETUP" > "$OUT/fifo"
wait_guest P39_F_SETUP 120
wait_guest P39_READY_A 60
R1=$(checkpoint)
log "c1=$R1 (F exists, committed)"

echo "RM_PROBE" > "$OUT/fifo"
wait_guest P39_MISSPROBE_STARTED 60; T_WS=$(now_ms)
wait_guest P39_MISSPROBE_DONE 60;   T_WE=$(now_ms)

echo "AWAIT" > "$OUT/fifo"
wait_guest P39_AWAIT_STARTED 60

# in-place rollback under the running await loop (the harness's
# AGENTVFS_FC_ROLLBACK=inplace fs-arm path: pause → verb → resume, no
# guest replay — the virtiofs root serves the swapped tree directly)
T_GO=$(now_ms)
fcapi PATCH /vm '{"state": "Paused"}'
RB_T0=$(date +%s%N)
rep=$(api POST /api/v2/agentvfs/rollback "{\"root\": \"$R1\", \"include_delta\": true}") \
  || { echo "rollback verb failed" >&2; exit 1; }
RB_T1=$(date +%s%N)
VERB_MS=$(( (RB_T1 - RB_T0) / 1000000 ))
echo "$rep" | python3 -c "
import json, sys
r = json.load(sys.stdin)
assert r.get('head') == '$R1', f'rollback head wrong: {r}'
ops = r['delta']['ops']
print('  rollback verb: head == target; delta ops=%d: %s' % (len(ops), ', '.join(f\"{o['op']}:{o['path']}\" for o in ops)))"
fcapi PATCH /vm '{"state": "Resumed"}'
T_RESUME=$(now_ms)
log "in-place rollback done (verb ${VERB_MS} ms); await loop resumed — polling for visibility"

T_SEEN=""; VISIBLE_TIMEOUT=0
t0=$SECONDS
while :; do
  if grep -q 'P39_VISIBLE ttv_us' "$OUT/guest.log" 2>/dev/null; then T_SEEN=$(now_ms); break; fi
  if grep -q 'P39_VISIBLE_TIMEOUT' "$OUT/guest.log" 2>/dev/null; then VISIBLE_TIMEOUT=1; break; fi
  (( SECONDS - t0 > 15 )) && break
  sleep 0.005
done
wait_guest P39_AWAIT_DONE 30
echo "OFF" > "$OUT/fifo"
# let FC exit on the guest poweroff (bounded), then the trap reaps nydusd
for _ in $(seq 100); do kill -0 "${PIDS[1]}" 2>/dev/null || break; sleep 0.1; done

# --- timeline + census analysis + verdict ------------------------------------
cat > "$OUT/timeline.env" <<EOF
ARM=$([ "$NEG" = 1 ] && echo on || echo off)
T_WS=$T_WS
T_WE=$T_WE
T_GO=$T_GO
VERB_MS=$VERB_MS
T_RESUME=$T_RESUME
T_SEEN=${T_SEEN:-0}
VISIBLE_TIMEOUT=$VISIBLE_TIMEOUT
EOF
python3 - "$OUT" <<'PYEOF' | tee "$OUT/summary.txt"
import glob, json, os, re, sys

out = sys.argv[1]
env = dict(l.split("=", 1) for l in open(out + "/timeline.env") if "=" in l)
env = {k: v.strip() for k, v in env.items()}
log = open(out + "/guest.log", errors="replace").read()

# guest-side facts
m_setup = re.search(r"P39_F_SETUP size=(\d+) verify=(\d)", log)
m_probe = re.search(r"P39_MISSPROBE probes=(\d+) enoents=(\d+) oks=(\d+) other=(\d+) win_ms=(\d+) last_errno=(-?\d+)", log)
m_vis   = re.search(r"P39_VISIBLE ttv_us=(\d+) iters=(\d+) size=(\d+) content_ok=(\d+) last_errno=(-?\d+)", log)
probes = int(m_probe.group(1)) if m_probe else -1
enoents = int(m_probe.group(2)) if m_probe else -1

# census: miss counter at window edges (snap boundary error <=250 ms/side,
# the census_join.py documented bound)
snaps = []
for p in sorted(glob.glob(out + "/census/census-fs-*.jsonl")):
    for line in open(p):
        try: o = json.loads(line)
        except json.JSONDecodeError: continue
        if o.get("type") == "snap":
            snaps.append((o["wall_ms"],
                          o.get("fs", {}).get("lookup", [0]*4)[0],
                          o.get("stages", {}).get("lookup.enoent_miss", [0]*4)[0]))
def at(t):
    v = (None, 0, 0)
    for w, lk, miss in snaps:
        if w <= t: v = (w, lk, miss)
        else: break
    return v
ws, lk0, m0 = at(int(env["T_WS"]) - 250)
we, lk1, m1 = at(int(env["T_WE"]) + 250)
miss_delta = m1 - m0
lookup_delta = lk1 - lk0

t_resume, t_seen = int(env["T_RESUME"]), int(env["T_SEEN"])
ttv_resume = t_seen - t_resume if t_seen else -1
ttv_go = t_seen - int(env["T_GO"]) if t_seen else -1
arm = env["ARM"]

print(f"p39 envelope run (arm={arm}, run={os.path.basename(out)})")
print(f"  probe window: {probes} probes / {enoents} ENOENTs "
      f"(census lookup.enoent_miss window delta = {miss_delta}, "
      f"lookup op delta = {lookup_delta}; snaps bracket "
      f"[T_WS-250, T_WE+250] = edges {ws}..{we})")
if m_vis:
    print(f"  visible: guest ttv (incl. pause) = {int(m_vis.group(1))/1e6:.3f} s, "
          f"{m_vis.group(2)} loop iters, size={m_vis.group(3)}, "
          f"content_ok={m_vis.group(4)}")
print(f"  rollback verb wall = {env['VERB_MS']} ms")
print(f"  host time-to-visible: from resume = {ttv_resume} ms, from GO = {ttv_go} ms")

bad = []
if env.get("VISIBLE_TIMEOUT") == "1" or not m_vis:
    bad.append("F never became visible (timeout or no marker)")
elif m_vis.group(4) != "1":
    bad.append("F visible but CONTENT MISMATCH")
if arm == "on":
    if not (ttv_resume <= 1250):
        bad.append(f"time-to-visible {ttv_resume} ms > envelope 1000 ms + 250 ms slack")
    # absorption: expect ~2 daemon misses (install + ~1 TTL refresh) vs ~240 probes
    if not (miss_delta <= max(6, probes // 10)):
        bad.append(f"absorption failed: census miss delta {miss_delta} not << probes {probes}")
else:
    if not (ttv_resume <= 500):
        bad.append(f"control arm not immediate: {ttv_resume} ms > 500 ms")
    # methodology check: every probe is a fresh daemon miss (bare ENOENT is uncached)
    if probes > 0 and not (miss_delta >= probes // 2):
        bad.append(f"control arm miss delta {miss_delta} != probes {probes} (counter methodology?)")

print("P39_VERDICT: " + ("FAIL — " + "; ".join(bad) if bad else
      f"PASS (arm={arm}: visible, content ok, ttv_from_resume={ttv_resume} ms "
      f"{'<= 1000+250 ms envelope' if arm == 'on' else '(immediate, control)'}, "
      f"absorption {miss_delta}/{probes} daemon misses)"))
sys.exit(1 if bad else 0)
PYEOF
