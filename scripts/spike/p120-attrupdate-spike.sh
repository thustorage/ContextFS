#!/usr/bin/env bash
# p120 — notify phase 2 live-guest spike (spec §4 kill condition 2):
# the ATTR_UPDATE push + the dir-attr suppression + the lifted TTL, on
# vmlinuz-notify2, TWO arms over the IDENTICAL guest script:
#
#   arm A (control): vmlinuz-notify2, daemon WITHOUT AGENTVFS_NOTIFY —
#     the channel never negotiates: no LISTENs, no suppression, stock
#     1 s TTLs. Pins the notify2 kernel's dark path byte-stock AND
#     baselines the getattr volume the probe shape generates.
#   arm B (armed):   same kernel, AGENTVFS_NOTIFY=1 — channel live,
#     suppression on, TTL lifted, ATTR_UPDATEs flow.
#
# Guest workload = the p32 fs-arm in-place continuity battery verbatim
# (two swaps under mmap/cwd/exec/ticker probes — proves the swap-path
# INVAL records still land and apply with suppression armed) PLUS the
# p120 dirstorm probe: 400 rounds of create/stat/unlink/stat against one
# dir. Under stock, every post-mutation stat(dir) revalidates (~2
# getattrs/round); armed, the suppression + the ATTR_UPDATE push keep
# the cache — zero. (The daemon's dir attrs are CONSTANT across child
# mutations — the pinned p120 premise, vfs.rs
# p120_dir_attrs_constant_across_child_mutations — so mtime-movement
# freshness probes measure nothing; the op count IS the freshness
# evidence, and the child's create/unlink visibility is the correctness
# surface.) Bars: dirstorm clean in both arms; census: arm B's
# attr_updates flow and swap batches land, arm A stays dark, and the
# getattr total collapses B vs A (≥5x).
#
# Usage: OUT=<dir> bash scripts/spike/p120-attrupdate-spike.sh
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p120-attrupdate-spike}"
FIX=${FIX:-/mnt/disk/agentstate/fc-fixture}
KERNEL="${KERNEL:-$FIX/vmlinuz-notify2}"
IID=pytest-dev__pytest-5631
NYDUSD=$ROOT/target/release/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
for b in "$NYDUSD" "$FC"; do [ -x "$b" ] || { echo "missing $b" >&2; exit 1; }; done
[ -f "$FIX/$IID/boot.rafs" ] || { echo "fixture $IID missing" >&2; exit 1; }
[ -f "$KERNEL" ] || { echo "missing $KERNEL (NOTIFY2=1 build-guest-kernel.sh)" >&2; exit 1; }

rm -rf "$OUT"; mkdir -p "$OUT"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

gcc -static -O2 -Wall -Wextra -o "$OUT/p32probe" "$ROOT/scripts/spike/p32probe.c"
gcc -static -O2 -Wall -Wextra -o "$OUT/p120probe" "$ROOT/scripts/spike/p120probe.c"

# --- probe initrd (p32 verbatim + p120probe + the DIRFRESH command) ---------
PROBE=$OUT/irfs-p120
rm -rf "$PROBE"; cp -a "$FIX/irfs" "$PROBE"
cp "$OUT/p32probe" "$PROBE/bin/p32probe"
cp "$OUT/p120probe" "$PROBE/bin/p120probe"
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
mkdir -p /newroot/tmp/p32/ctl
mount -t tmpfs tmpfs /newroot/tmp/p32/ctl || echo "ASRUN_FATAL: ctl tmpfs failed"

R=/newroot
P=$R/p32
CTL=$R/tmp/p32/ctl
LP=$(ls $R/opt/miniconda3/envs/*/lib/libpython3.9.so.1.0 2>/dev/null | head -1)
[ -n "$LP" ] || echo "ASRUN_FATAL: libpython probe target missing"

phase_a() {
  mkdir -p $P/dir/sub
  mkdir -p $P/fresh
  p32probe fill $P/big.bin 1048576 17
  echo 0 > $P/tick.log
  cp /bin/p32probe $P/p32probe
  sync
  echo "P32_READY_A"
}
phase_b() {
  p32probe fill $P/big.bin 1048576 34
  p32probe fill $P/doomed.bin 1048576 51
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
  echo "P32_ARMED_ALL"
}
dirfresh() {
  # 400 rounds (~seconds) of create/stat/unlink/stat against one dir —
  # the revalidation-storm generator (the getattr count is the signal,
  # daemon-side census) with the child-visibility checks as the
  # correctness surface. $1 = the run suffix (the DONE marker must be
  # unique per invocation — a repeated marker would let wait_guest match
  # the FIRST dirstorm's line and close the second window instantly).
  p120probe dirstorm $P/fresh 400
  echo "P120_DIRSTORM_DONE_$1 rc=$?"
}
mutate_c() {
  p32probe fill $P/big.bin 1048576 68
  p32probe fill $P/doomed2.bin 65536 85
  sync
  echo "P32_READY_C"
}
stop_all() {
  if kill -0 $TICKER 2>/dev/null; then
    echo "P32_TICK_ALIVE alive=1"
  else
    echo "P32_TICK_ALIVE alive=0"
  fi
  touch $CTL/stop
  sleep 8
  for _ in $(seq 60); do
    [ -s $CTL/tick.report ] && break
    sleep 0.5
  done
  echo "P32_TICK_REPORTFILE_BEGIN"; cat $CTL/tick.report 2>/dev/null; echo "P32_TICK_REPORTFILE_END"
  echo "P32_STOPPED"
}

phase_a
while :; do
  read l < /dev/console
  case "$l" in
    GO_B)   phase_b ;;
    ARM)    arm ;;
    FRESH1) dirfresh 1 ;;
    FRESH2) dirfresh 2 ;;
    MUTATE) mutate_c ;;
    STOP)   stop_all ;;
    OFF)    break ;;
  esac
done
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p120.cpio.gz"

# --- one arm = one daemon + one VM; $1 = arm name, $2 = notify env ----------
run_arm() {
  local ARM=$1 NOTIFY_ENV=$2
  local A=$OUT/$ARM
  rm -rf "$A"; mkdir -p "$A" "$A/census"

  python3 - "$A" "$FIX/$IID" <<'PYEOF'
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

  # (env(1) carries the conditional knob — an expanding array element is
  #  never an assignment-prefix word, so VAR=val via "${arr[@]}" would
  #  become the command name. The detail stream is always armed: the
  #  verdict's dir-class bar reads its per-op ga lines — snap totals
  #  cannot separate the parent-dir class from the child create->write->
  #  stat MODSIZE class, which is symmetric and not this phase's claim.)
  if [ "$NOTIFY_ENV" = "1" ]; then
    env AGENTVFS_NOTIFY=1 AGENTVFS_CENSUS_DIR="$A/census" AGENTVFS_CENSUS_DETAIL=1 \
      "$NYDUSD" virtiofs --sock "$A/vhost.sock" --rlimit-nofile 0 \
      --apisock "$A/api.sock" --log-file "$A/nydusd.log" --log-level debug \
      --config "$A/cfg.json" --bootstrap "$FIX/$IID/boot.rafs" &
  else
    env AGENTVFS_CENSUS_DIR="$A/census" AGENTVFS_CENSUS_DETAIL=1 \
      "$NYDUSD" virtiofs --sock "$A/vhost.sock" --rlimit-nofile 0 \
      --apisock "$A/api.sock" --log-file "$A/nydusd.log" --log-level debug \
      --config "$A/cfg.json" --bootstrap "$FIX/$IID/boot.rafs" &
  fi
  PIDS+=($!)
  for _ in $(seq 150); do [ -S "$A/api.sock" ] && break; sleep 0.2; done
  [ -S "$A/api.sock" ] || { tail -n 30 "$A/nydusd.log" >&2; echo "$ARM: nydusd never came up" >&2; exit 1; }

  api() { curl -sS --unix-socket "$A/api.sock" -X "$1" ${3:+-H 'Content-Type: application/json' -d "$3"} "http://localhost$2"; }

  : > "$A/guest.log"
  mkfifo "$A/fifo"; exec {FCFD}<>"$A/fifo"
  ( cd "$A" && exec "$FC" --api-sock fc.sock --id "p120-$ARM-$$" ) <&"$FCFD" > "$A/guest.log" 2> "$A/fc.log" &
  PIDS+=($!)
  for _ in $(seq 100); do [ -S "$A/fc.sock" ] && break; sleep 0.1; done
  [ -S "$A/fc.sock" ] || { tail -n 20 "$A/fc.log" >&2; echo "$ARM: FC socket never appeared" >&2; exit 1; }
  fcapi() {
    local code
    code=$(curl -sS --unix-socket "$A/fc.sock" -X "$1" -H 'Content-Type: application/json' \
             ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2")
    [[ $code == 2* ]] || { echo "$ARM: fc $1 $2 -> $code"; exit 1; }
  }
  wait_guest() { # <marker> <timeout-s>
    local t0=$SECONDS
    until grep -q "$1" "$A/guest.log" 2>/dev/null; do
      (( SECONDS - t0 > $2 )) && { tail -n 30 "$A/guest.log" >&2; echo "$ARM: timeout waiting for $1" >&2; exit 1; }
      grep -q 'ASRUN_FATAL' "$A/guest.log" && { tail -n 30 "$A/guest.log" >&2; echo "$ARM: fatal in guest" >&2; exit 1; }
      sleep 0.1
    done
  }
  checkpoint() {
    fcapi PATCH /vm '{"state": "Paused"}'
    local rep r
    rep=$(api POST /api/v2/agentvfs/checkpoint) || { echo "$ARM: checkpoint verb failed" >&2; exit 1; }
    r=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
    [ -n "$r" ] || { echo "$ARM: no root in checkpoint response: $rep" >&2; exit 1; }
    fcapi PATCH /vm '{"state": "Resumed"}'
    echo "$r"
  }
  inplace_rollback() {
    fcapi PATCH /vm '{"state": "Paused"}'
    api POST /api/v2/agentvfs/rollback "{\"root\": \"$1\", \"include_delta\": true}" >/dev/null \
      || { echo "$ARM: rollback verb failed" >&2; exit 1; }
    fcapi PATCH /vm '{"state": "Resumed"}'
  }

  fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
  fcapi PUT /boot-source "{
    \"kernel_image_path\": \"$KERNEL\",
    \"initrd_path\": \"$OUT/irfs-p120.cpio.gz\",
    \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
  }"
  fcapi PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"$A/vhost.sock\", \"tag\": \"agentvfs\"}"
  fcapi PUT /actions '{"action_type": "InstanceStart"}'

  # p32's flow, reordered so the dirstorm windows carry NO battery
  # traffic (the battery's post-rollback re-warm bursts swamp the probe's
  # op-count signal — the window bar is the probe's own class):
  # FRESH1 runs after phase B with the battery NOT yet armed; FRESH2 runs
  # after STOP (battery swept and reported), post-rollback-2 — the
  # channel's post-swap health probe. The battery still rides BOTH
  # rollback swaps (ARM .. STOP), the p118 continuity contract.
  wait_guest P32_READY_A 120
  R1=$(checkpoint)
  log "$ARM R1=$R1"
  echo "GO_B" > "$A/fifo"
  wait_guest P32_READY_B 120
  echo "FRESH1" > "$A/fifo"; F1_T0=$(date +%s%3N)
  wait_guest P120_DIRSTORM_DONE_1 180; F1_T1=$(date +%s%3N)
  echo "fresh1 $F1_T0 $F1_T1" >> "$A/windows.txt"
  echo "ARM" > "$A/fifo"
  wait_guest P32_ARMED_ALL 120
  R2=$(checkpoint)
  log "$ARM R2=$R2"
  inplace_rollback "$R1"
  sleep 3
  echo "MUTATE" > "$A/fifo"
  wait_guest P32_READY_C 120
  R3=$(checkpoint)
  log "$ARM R3=$R3"
  inplace_rollback "$R1"
  sleep 3
  echo "STOP" > "$A/fifo"
  wait_guest P32_STOPPED 180
  echo "FRESH2" > "$A/fifo"; F2_T0=$(date +%s%3N)
  wait_guest P120_DIRSTORM_DONE_2 180; F2_T1=$(date +%s%3N)
  echo "fresh2 $F2_T0 $F2_T1" >> "$A/windows.txt"
  echo "OFF" > "$A/fifo"
  # one census sampler period past the last traffic, then teardown: the
  # guest has powered off; stop FC and the daemon (SIGTERM — the orderly
  # shutdown resolves arm B's parked LISTENs with -ECONNABORTED, the
  # channel teardown under test) so the census writer flushes and the
  # next arm starts clean.
  sleep 3
  pkill -f "p120-$ARM-$$" 2>/dev/null || true
  pkill -f "nydusd virtiofs --sock $A/vhost.sock" 2>/dev/null || true
  sleep 2
  ! pgrep -x firecracker >/dev/null || { echo "$ARM: firecracker survived teardown" >&2; exit 1; }
  ! pgrep -x nydusd >/dev/null || { echo "$ARM: nydusd survived teardown" >&2; exit 1; }
}

run_arm A 0
run_arm B 1

# --- verdict -----------------------------------------------------------------
python3 - "$OUT" <<'PYEOF' | tee "$OUT/summary.txt"
import json, re, sys, glob

out = sys.argv[1]
bad = []

def guestlog(arm):
    return open(f"{out}/{arm}/guest.log", errors="replace").read()

# The p32 continuity contract, verbatim, per arm.
def p32_verdict(arm, log):
    mmap_reports = re.findall(
        r"P32_MMAP_REPORT (\S+) pages=(\d+) ok=(\d+) sigbus=(\d+)", log)
    for tag, pages, ok, sigbus in mmap_reports:
        if int(sigbus):
            bad.append(f"{arm}: mmap-keep {tag}: {sigbus} SIGBUS faults")
    for tag in ("big", "doomed", "libpy", "bintrue"):
        if not any(r[0] == tag for r in mmap_reports):
            bad.append(f"{arm}: mmap-keep {tag}: NO REPORT")
    if re.findall(r"P32_SIGBUS \S+ page=\d+ phase=\S+", log):
        bad.append(f"{arm}: run-phase SIGBUS lines")
    cwd = re.findall(r"P32_CWD_REPORT (\S+) checks=(\d+) fails=(\d+)", log)
    for tag, checks, fails in cwd:
        if int(fails):
            bad.append(f"{arm}: cwd-sit {tag}: {fails}/{checks} getcwd failures")
    m = re.search(r"P32_EXEC_REPORT runs=(\d+) failed=(\d+) signaled=(\d+) sigbus=(\d+)", log)
    if m and (int(m.group(2)) or int(m.group(3))):
        bad.append(f"{arm}: exec-loop: {m.group(2)} failed, {m.group(3)} signaled")
    m = re.search(r"P32_TICK_ALIVE alive=(\d)", log)
    if not m or m.group(1) != "1":
        bad.append(f"{arm}: ticker died across the swap")
    m = re.search(r"P32_TICK_REPORT ticks=(\d+) fails=(\d+)", log)
    if m and int(m.group(2)):
        bad.append(f"{arm}: ticker: {m.group(2)} tick op failures")

# The dirstorm contract: every child-visibility check exact, every dir
# stat clean, in BOTH arms (the correctness surface that is live under
# the suppression — the child dentry lifecycle is stock, the parent's
# suppressed attr path must never disturb it).
for arm in ("A", "B"):
    log = guestlog(arm)
    p32_verdict(arm, log)
    reps = re.findall(
        r"P120_DIRSTORM rounds=(\d+) child_fails=(\d+) dir_fails=(\d+)", log)
    if len(reps) != 2:
        bad.append(f"{arm}: expected 2 dirstorm reports, got {len(reps)}")
        continue
    for rounds, cf, df in reps:
        if int(cf) or int(df):
            bad.append(f"{arm}: dirstorm child_fails={cf} dir_fails={df}")

# The census evidence: arm B carried ATTR_UPDATEs and the swap batches;
# arm A stayed dark; and the revalidation class (getattr) collapses
# inside the dirstorm WINDOWS (the p32 battery's own getattr volume is
# identical across arms and would swamp a total-run comparison — the
# windows isolate the probe's class).
def census_snaps(arm):
    files = glob.glob(f"{out}/{arm}/census/census-fs-*.jsonl")
    if not files:
        bad.append(f"{arm}: no census file")
        return None
    snaps = []
    for line in open(files[0], errors="replace"):
        line = line.strip()
        if '"type":"snap"' in line:
            try:
                snaps.append(json.loads(line))
            except json.JSONDecodeError:
                pass
    if not snaps:
        bad.append(f"{arm}: census has no snapshot lines")
        return None
    return snaps

sa, sb = census_snaps("A"), census_snaps("B")
def row(snap, section, name):
    return (snap or {}).get(section, {}).get(name, [0, 0, 0, 0])
if sa and sb:
    au_a = row(sa[-1], "stages", "notify.attr_updates")
    au_b = row(sb[-1], "stages", "notify.attr_updates")
    nb_a = row(sa[-1], "stages", "notify.batches")[0]
    nb_b = row(sb[-1], "stages", "notify.batches")[0]
    print(f"census A: attr_updates={au_a} batches={nb_a}")
    print(f"census B: attr_updates={au_b} batches={nb_b}")
    if au_a[0] != 0 or au_a[3] != 0 or nb_a != 0:
        bad.append(f"arm A (dark): notify rows nonzero: attr_updates={au_a} batches={nb_a}")
    if au_b[0] == 0 or au_b[3] == 0:
        bad.append(f"arm B: no ATTR_UPDATE traffic: {au_b}")
    if nb_b < 2:
        bad.append(f"arm B: swap-path batches missing: notify.batches={nb_b} < 2 (two rollbacks)")

    # The probe's class, EXACTLY: dir-mode getattr detail lines inside
    # each dirstorm window. (Snap totals can't separate the parent-dir
    # class from the child create->write->stat MODSIZE class — symmetric,
    # pre-existing, not this phase's claim.) Bar: B <= A/5 per window;
    # the +5 floor absorbs the one post-rollback revalidation (the
    # reverse-inval path deliberately keeps its dir invalidation).
    import bisect, collections
    def dir_ga_per_window(arm):
        f = glob.glob(f"{out}/{arm}/census/census-fs-*.jsonl")[0]
        snaps = [json.loads(l) for l in open(f) if '"type":"snap"' in l]
        m2w = {s["mono_ms"]: s["wall_ms"] for s in snaps}
        monos = sorted(m2w)
        def wall_of(m):
            i = bisect.bisect_right(monos, m) - 1
            return m2w[monos[i]] if i >= 0 else 0
        out_w = []
        for line in open(f"{out}/{arm}/windows.txt"):
            _, t0, t1 = line.split()
            t0, t1 = int(t0), int(t1)
            n = 0
            for l in open(f):
                if '"type":"ga"' not in l:
                    continue
                o = json.loads(l)
                if (o.get("mode", 0) & 0o170000) != 0o040000:
                    continue
                if t0 <= wall_of(o["mono_ms"]) <= t1:
                    n += 1
            out_w.append(n)
        return out_w
    da, db = dir_ga_per_window("A"), dir_ga_per_window("B")
    print(f"dir-class getattr per dirstorm window: A={da} B={db}")
    for i, (a, b) in enumerate(zip(da, db)):
        if b > max(a / 5, 5):
            bad.append(f"dirstorm window {i+1}: dir-class getattr not collapsed: "
                       f"A={a} B={b} (bar: B <= max(A/5, 5))")

print("P120_VERDICT: " + ("FAIL — " + "; ".join(bad) if bad
      else "PASS (arms identical but the channel: dirstorm clean both arms, "
           "swaps clean with suppression armed, census: ATTR_UPDATEs + swap "
           "batches landed, getattr class collapsed vs dark control)"))
sys.exit(1 if bad else 0)
PYEOF
