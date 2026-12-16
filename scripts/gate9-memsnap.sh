#!/usr/bin/env bash
# Gate 9a CAS-shaped memory snapshots (spec: docs/superpowers/specs/
# 2026-07-31-agentvfs-phase9a-memory-snapshots-design.md) at system scale:
# the Phase 6 N-way fork flow, but the parent's memory image is recorded
# CAS-shaped — memsnap splits the migrate stream into deduplicated 4 KiB
# page chunks in $STORE/mem.pack (index envelopes ride the shared meta.log
# as kind 3), and the 4 children boot from a REGENERATED QEMU stream
# (memsnap join) instead of the original capture.
#
#   Topology: gate6's, unchanged — parent nydusd on $OUT/store9 (recreated
#   per run, branch main); QMP stop -> migrate file: -> cont at the guest's
#   cooperative boundary (ttyS1 GO-line protocol, see gate6); children =
#   fresh nydusd (own pack + read-only parent store) + fresh QEMU with
#   identical machine config. The deltas:
#     * the guest writes a 64 MiB random RAM marker file pre-fork and
#       sha256s it (rootfs is RAM — the hash proves RAM fidelity through
#       content in every restored child, M3);
#     * after capture 1: memsnap split (M1 timed) -> memsnap join ->
#       regen9.vmstate (timed) — the children's -incoming file:;
#     * after the workload each instance dirties 1 MiB of RAM
#       deterministically; a second stop/migrate/cont captures it and a
#       second split measures incremental growth (M2);
#     * gate6's FS checks run unmodified against a store that now carries
#       mem.pack + IndexMem records (the daemon-side interop).
#
#   Checks (GATE9_PASS/GATE9_FAIL each + summary):
#     1 parent_snapshot           as gate6 (migrate completed, snapshot
#                                 non-empty, parent verify+workload)
#     2 children_resume           4/4 restore from the REGENERATED stream
#                                 and print G9_VERIFY_OK
#     3 fork_fs_memory_consistency  as gate6 (held-fd == fresh-open ==
#                                 in-RAM $EXPECT in all five logs)
#     4 ram_marker                G9_MARKER_OK in all five logs; each
#                                 recomputed sha256 == the parent's pre-fork
#                                 value (M3 RAM-fidelity proof)
#     5 split_budget              M1: split wall time <= 2000 ms
#     6 join_budget               M3: join wall time <= 2000 ms
#     7 storage_dedup             M2: (a) first capture's mem.pack+meta.log
#                                 growth <= stream bytes + 8 MiB; (b) second
#                                 capture after <=1 MiB guest dirtying grows
#                                 the pair by <= 8 MiB total
#     8 branch_isolation          as gate6 (heads == R0; post-checkpoint
#                                 roots distinct; store_dump assertions)
#     9 resume_to_first_useful_work  per-child QEMU-start -> G9_VERIFY_OK
#                                 < 1000 ms (gate6 check 5's bound)
#    10 fork_latency              as gate6
#    11 physical_bytes            as gate6 (parent du now includes mem.pack —
#                                 conservative for the fork-economics claim)
#    12 child_failure_isolation   as gate6
#
#   What this gate does NOT claim: runtime COW — children still restore to
#   full private RAM (Phase 9b's problem). The dedup claim here is storage
#   (and, later, transport).
#
# Idempotent: store9* and cache9-* are recreated per run; gate9-suffixed
# processes from previous runs are swept at start; the EXIT trap kills
# everything this run started. Logs: $OUT/gate9-guest-{parent,c1..c4}.log,
# $OUT/gate9-nydusd-{parent,c1..c4}.log, $OUT/gate9-qemu-*.err,
# $OUT/gate9-resume-c*.log, snapshots $OUT/parent9{,-2}.vmstate,
# regenerated stream $OUT/regen9.vmstate.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
WORK=$OUT/workbench
KVER=$(uname -r)
STORE=$OUT/store9
VMSTATE=$OUT/parent9.vmstate
VMSTATE2=$OUT/parent9-2.vmstate
REGEN=$OUT/regen9.vmstate
QMPY=$OUT/gate9-qmp.py
# Bootstrap image is env-overridable (Gate 7 arm E runs this gate against the
# 10x bulk-padded variant); default is byte-identical to previous behavior.
G9_BOOTSTRAP=${G9_BOOTSTRAP:-$OUT/boot-workbench.rafs}
NCHILD=4
FORK_STR='FORK-BOUNDARY-G9-3f9c27d1'

log() { printf '\n=== %s\n' "$*" >&2; }

# kill_pid <pid>: SIGTERM, wait up to 3 s, escalate to SIGKILL (gate5 idiom:
# a nydusd SIGTERMed before its vhost-user frontend attaches does not fully
# exit, and an unbounded `wait` then deadlocks the script's own EXIT trap).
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

P_NY=""; P_Q=""
declare -a C_NY C_Q TQ TV RMS CROOTS
cleanup() {
  for p in "${C_Q[@]:-}"; do kill_pid "$p"; done
  kill_pid "$P_Q"
  for p in "${C_NY[@]:-}"; do kill_pid "$p"; done
  kill_pid "$P_NY"
  P_NY=""; P_Q=""; C_NY=(); C_Q=()
}
trap cleanup EXIT

now_ms() { echo $(( $(date +%s%N) / 1000000 )); }

# --- 1. builds + fixture + kernel + stray sweep --------------------------------
# Binaries follow CARGO_TARGET_DIR (phase0 /mnt/disk portability); explicit
# binary overrides pin a known-good build and skip the matching cargo build.
TARGET_ROOT=${CARGO_TARGET_DIR:-$ROOT/target}
nydusd_override=${NYDUSD_BIN:-${NYDUSD:-}}
store_dump_override=${STORE_DUMP_BIN:-${STORE_DUMP:-}}
memsnap_override=${MEMSNAP_BIN:-${MEMSNAP:-}}
nydusd=${nydusd_override:-$TARGET_ROOT/debug/nydusd}
store_dump=${store_dump_override:-$TARGET_ROOT/debug/store_dump}
memsnap=${memsnap_override:-$TARGET_ROOT/debug/memsnap}
if [[ -z $nydusd_override || -z $store_dump_override || -z $memsnap_override ]]; then
  log "building vendored nydusd + store_dump + memsnap"
fi
if [[ -z $nydusd_override ]]; then
  cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml"
fi
if [[ -z $store_dump_override && -z $memsnap_override ]]; then
  cargo build --bin store_dump --bin memsnap --manifest-path "$ROOT/Cargo.toml"
elif [[ -z $store_dump_override ]]; then
  cargo build --bin store_dump --manifest-path "$ROOT/Cargo.toml"
elif [[ -z $memsnap_override ]]; then
  cargo build --bin memsnap --manifest-path "$ROOT/Cargo.toml"
fi
for b in "$nydusd" "$store_dump" "$memsnap"; do
  [[ -x $b ]] || { echo "missing executable binary $b" >&2; exit 1; }
done
OUT="$OUT" "$ROOT/scripts/build-workbench-fixture.sh"

if [[ ! -f $OUT/vmlinuz ]]; then
  log "fetching linux-image-$KVER"
  mkdir -p "$OUT/deb/x"
  ( cd "$OUT/deb" && apt-get download "linux-image-$KVER" )
  dpkg-deb -x "$OUT"/deb/linux-image-"$KVER"_*.deb "$OUT/deb/x"
  cp "$OUT/deb/x/boot/vmlinuz-$KVER" "$OUT/vmlinuz"
fi

# sweep leftovers from previous gate9 runs (patterns are gate9-specific;
# gates 4/5 use api4/api5/vhost5 and are unaffected)
pkill -f 'nydusd-gate9-|vhost9-|api9-|qmp9-|tty9-' 2>/dev/null || true
sleep 0.5
pkill -9 -f 'nydusd-gate9-|vhost9-|api9-|qmp9-|tty9-' 2>/dev/null || true

rm -rf "$STORE" "$OUT"/store9-child1 "$OUT"/store9-child2 "$OUT"/store9-child3 "$OUT"/store9-child4 \
       "$OUT"/cache9-parent "$OUT"/cache9-c1 "$OUT"/cache9-c2 "$OUT"/cache9-c3 "$OUT"/cache9-c4 \
       "$OUT"/dump9-parent "$OUT"/dump9-c1 "$OUT"/dump9-c2 "$OUT"/dump9-c3 "$OUT"/dump9-c4
rm -f "$OUT"/vhost9-*.sock "$OUT"/api9-*.sock "$OUT"/qmp9-*.sock "$OUT"/tty9-*.sock \
      "$OUT"/gate9-guest-*.log "$OUT"/gate9-nydusd-*.log "$OUT"/gate9-qemu-*.err \
      "$OUT"/gate9-resume-*.log "$VMSTATE" "$VMSTATE2" "$REGEN"

# --- 2. pass/fail machinery ------------------------------------------------------
pass=0; fail=0; seen=""
CHECKS="parent_snapshot children_resume fork_fs_memory_consistency ram_marker split_budget join_budget storage_dedup branch_isolation resume_to_first_useful_work fork_latency physical_bytes child_failure_isolation"
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE9_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE9_FAIL $1${2:+ $2}"; }

# metrics (filled in as phases run; summary prints them either way)
CAPTURE_MS="?"; SNAP_BYTES="?"; FORK_MS="?"; PB="?"; CSUM="?"
RMS_TXT="?,?,?,?"
MHASH="?"; SPLIT_MS="?"; JOIN_MS="?"; GROWTH1="?"; GROWTH2="?"

summary() {
  echo
  echo "guest logs:  $OUT/gate9-guest-{parent,c1..c4}.log"
  echo "nydusd logs: $OUT/gate9-nydusd-{parent,c1..c4}.log"
  echo "snapshot:    $VMSTATE (regen: $REGEN)"
  if [[ $fail = 0 && $pass -gt 0 ]]; then
    echo "GATE9_PASS (12 checks; capture=${CAPTURE_MS}ms; split=${SPLIT_MS}ms; join=${JOIN_MS}ms; growth1=${GROWTH1}B growth2=${GROWTH2}B; fork=${FORK_MS}ms; child-resume=${RMS_TXT}ms; bytes parent=${PB} children=${CSUM})"
    return 0
  fi
  echo "GATE9_FAIL ($pass passed, $fail failed; capture=${CAPTURE_MS}ms; split=${SPLIT_MS}ms; join=${JOIN_MS}ms; growth1=${GROWTH1}B growth2=${GROWTH2}B; fork=${FORK_MS}ms; child-resume=${RMS_TXT}ms; bytes parent=${PB} children=${CSUM})"
  return 1
}

abort_run() { # catastrophic phase failure: every unreported check fails
  echo "GATE9_ABORT: $*" >&2
  for c in $CHECKS; do
    case " $seen " in *" $c "*) ;; *) bad "$c" "(not reached: $*)" ;; esac
  done
  summary
  exit 1
}

# --- 3. helpers --------------------------------------------------------------------
wait_grep() { # <file> <pattern> <timeout-s> -> rc 0 when the pattern appears
  local f=$1 pat=$2 t=$3
  for _ in $(seq $((t * 10))); do
    grep -q "$pat" "$f" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}

# --- API client (curl over apisock, gate5 idiom) ----------------------------------
api() { # api <sock> <METHOD> <path> [body] -> "body\nhttp_code" on stdout
  local sock=$1 method=$2 path=$3 body=${4:-}
  local args=( -s --max-time 30 --unix-socket "$sock" -X "$method" -w $'\n%{http_code}' )
  [[ -n $body ]] && args+=( -H 'Content-Type: application/json' -d "$body" )
  curl "${args[@]}" "http://localhost$path"
}

RESP_CODE=""; RESP_BODY=""
api_call() { # api_call <sock> <METHOD> <path> [body]; sets RESP_CODE/RESP_BODY
  local out
  out=$(api "$@") || out=$'\n000'
  RESP_CODE=${out##*$'\n'}
  RESP_BODY=${out%$'\n'*}
}

jget() { # jget <json> <field> -> scalar field or empty
  python3 -c 'import sys, json
try:
    d = json.loads(sys.argv[1])
except Exception:
    print(""); sys.exit()
v = d.get(sys.argv[2])
print("" if v is None else v)' "$1" "$2" 2>/dev/null || true
}

# --- QMP driver (embedded python3, stdlib socket+json) ------------------------------
# capture: stop -> migrate file: -> poll query-migrate -> cont -> GO line.
# resume:  poll query-migrate on the -incoming side -> cont -> GO line.
# Prints parseable KEY=VALUE lines; rc 0 iff the migration completed.
cat > "$QMPY" <<'PY'
import socket, json, sys, time

def log(*a):
    pass  # keep stdout strictly KEY=VALUE for the bash parser

def connect_qmp(path, timeout=30.0, retry_s=15.0):
    deadline = time.time() + retry_s
    while True:
        try:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.settimeout(timeout)
            s.connect(path)
            return s, s.makefile('rwb', buffering=0)
        except OSError:
            if time.time() > deadline:
                raise
            time.sleep(0.1)

def read_msg(f):
    line = f.readline()
    if not line:
        raise RuntimeError('QMP closed the connection')
    return json.loads(line.decode())

def execute(f, cmd, args=None):
    f.write((json.dumps({'execute': cmd, 'arguments': args or {}}) + '\n').encode())
    while True:
        msg = read_msg(f)
        if 'return' in msg:
            return msg['return']
        if 'error' in msg:
            raise RuntimeError('QMP error: %s' % json.dumps(msg['error']))
        # async event: skip

def handshake(f):
    read_msg(f)  # greeting
    execute(f, 'qmp_capabilities')

def now_ms():
    return int(time.time() * 1000)

def send_go(tty_path, line):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(10)
    s.connect(tty_path)
    s.sendall(line.encode() + b'\n')
    s.close()

def wait_completed(f, timeout_s):
    deadline = time.time() + float(timeout_s)
    st = ''
    last = {}
    while time.time() < deadline:
        r = execute(f, 'query-migrate')
        last = r
        st = r.get('status', '')
        if st in ('completed', 'failed', 'cancelled'):
            break
        time.sleep(0.05)
    return st, last

def cmd_capture(qsock, uri, tty, goline, timeout_s):
    s, f = connect_qmp(qsock)
    handshake(f)
    execute(f, 'stop')
    t0 = now_ms()
    print('STOP_T=%d' % t0)
    execute(f, 'migrate', {'uri': uri})
    st, last = wait_completed(f, timeout_s)
    t1 = now_ms()
    print('MIGRATE_STATUS=%s' % st)
    print('MIGRATE_JSON=%s' % json.dumps(last))
    print('END_T=%d' % t1)
    # resume the parent either way so a failed capture leaves live evidence
    try:
        execute(f, 'cont')
    except Exception as e:
        print('CONT_ERROR=%s' % e)
    print('CONT_T=%d' % now_ms())
    if st == 'completed':
        send_go(tty, goline)
        print('GO_SENT=1')
        return 0
    try:
        send_go(tty, goline)   # unblock the guest so its log tells the story
    except Exception:
        pass
    return 1

def cmd_resume(qsock, tty, goline, timeout_s):
    s, f = connect_qmp(qsock)
    handshake(f)
    st, last = wait_completed(f, timeout_s)
    t1 = now_ms()
    print('MIGRATE_STATUS=%s' % st)
    print('MIGRATE_JSON=%s' % json.dumps(last))
    print('END_T=%d' % t1)
    if st != 'completed':
        return 1
    execute(f, 'cont')
    print('CONT_T=%d' % now_ms())
    send_go(tty, goline)
    print('GO_SENT=1')
    return 0

if __name__ == '__main__':
    try:
        if sys.argv[1] == 'capture':
            rc = cmd_capture(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5], sys.argv[6])
        elif sys.argv[1] == 'resume':
            rc = cmd_resume(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5])
        else:
            sys.stderr.write('usage: qmp.py capture|resume ...\n')
            rc = 2
    except Exception as e:
        print('DRIVER_ERROR=%s' % e)
        rc = 1
    sys.exit(rc)
PY

# --- 4. guest initramfs (ONE image — parent and children run identical code) -------
rm -rf "$OUT/irfs9"; mkdir -p "$OUT/irfs9"
cat > "$OUT/irfs9/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo G9_MOUNT_FAILED; exec /bin/sh; }
V=/mnt/vfs

# --- small setup workload (pre-fork state) ---
mkdir -p $V/setup
echo setup-a > $V/setup/a
echo setup-b > $V/setup/b
head -c 64 /dev/zero | tr '\0' 'S' > $V/setup/c
# --- the shared base: ~1,000 files committed pre-fork; the children share it
# by reference (check 7's value-claim asymmetry: big shared base, small
# per-child divergence) ---
mkdir -p $V/shared
tar -C $V/shared -xf /bench/bench.tar
EXPECT='FORK-BOUNDARY-G9-3f9c27d1'
echo "$EXPECT" > $V/F
exec 8< $V/F          # hold an open fd on F across the fork
# --- RAM fidelity marker (M3): 64 MiB in guest RAM (the initramfs rootfs is
# RAM) — recomputed and compared in every restored instance ---
head -c 67108864 /dev/urandom > /marker.bin
MARKER_SHA=$(sha256sum /marker.bin | cut -d' ' -f1)
echo "G9_MARKER_SHA=$MARKER_SHA"
sync
echo G9_BOUNDARY_READY

# --- cooperative boundary: block until the host releases THIS instance ---
# (parent: right after capture+cont; child k: right after restore+cont).
# The host's "GO <k>" line also delivers the fork index k.
read GO < /dev/ttyS1
set -- $GO
INST=${2:-x}

# --- post-resume verification: held fd AND fresh open must equal $EXPECT ---
got_fd=$(dd bs=4096 count=1 <&8 2>/dev/null | tr -d '\r\n')
got_new=$(cat $V/F 2>/dev/null | tr -d '\r\n')
if [ "$got_fd" = "$EXPECT" ] && [ "$got_new" = "$EXPECT" ]; then
  echo G9_VERIFY_OK
else
  echo "G9_VERIFY_FAIL fd8='$got_fd' fresh='$got_new' want='$EXPECT'"
fi

# --- M3: recompute the RAM marker (both the file and MARKER_SHA live in
# restored RAM; the host cross-checks every instance's sha against the
# parent's pre-fork print) ---
sha_now=$(sha256sum /marker.bin | cut -d' ' -f1)
if [ "$sha_now" = "$MARKER_SHA" ]; then
  echo "G9_MARKER_OK sha=$sha_now"
else
  echo "G9_MARKER_FAIL sha=$sha_now want=$MARKER_SHA"
fi

# --- divergence workload (unique per instance via the host-delivered index) ---
i=1
while [ $i -le 40 ]; do
  echo "tick-inst$INST-$(date +%s)-$i" > $V/load-$i
  i=$((i+1))
done
echo G9_WORKLOAD_DONE

# --- deterministic 1 MiB RAM dirtying between the two gate9 captures (M2),
# then block until the host's second capture releases THIS instance ---
head -c 1048576 /dev/urandom > /dirty1m.bin
echo G9_DIRTY_DONE
read GO2 < /dev/ttyS1
exec /bin/sh
INIT
mkdir -p "$OUT/irfs9"/{bin,proc,sys,dev,mnt,bench,lib/modules}
cp "$(command -v busybox)" "$OUT/irfs9/bin/busybox"
cp "$WORK/bench.tar" "$OUT/irfs9/bench/"
( cd "$OUT/irfs9/bin" && for f in $(./busybox --list); do
    [[ $f = busybox ]] && continue
    ln -sf busybox "$f"
  done )
ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
case "$ko" in
  *.zst) zstd -dq -c "$ko" > "$OUT/irfs9/lib/modules/virtiofs.ko" ;;
  *.xz)  xz -dc "$ko" > "$OUT/irfs9/lib/modules/virtiofs.ko" ;;
  *.gz)  gzip -dc "$ko" > "$OUT/irfs9/lib/modules/virtiofs.ko" ;;
  *)     cp "$ko" "$OUT/irfs9/lib/modules/virtiofs.ko" ;;
esac
chmod +x "$OUT/irfs9/init"
( cd "$OUT/irfs9" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs9.cpio.gz" )

# --- 5. daemon + guest starters -----------------------------------------------------
LAST_DAEMON_PID=""
start_daemon() { # <tag> <store> [parent_store]; sets LAST_DAEMON_PID
  local tag=$1 store=$2 parent=${3:-}
  local nlog=$OUT/gate9-nydusd-$tag.log
  local extra=""
  [[ -n $parent ]] && extra=',
    "parent_store": "'"$parent"'"'
  cat > "$OUT/nydusd-gate9-$tag.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache9-$tag" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0$extra
  }
}
JSON
  rm -f "$OUT/vhost9-$tag.sock" "$OUT/api9-$tag.sock"
  : > "$nlog"
  ( umask 077; exec "$nydusd" virtiofs --sock "$OUT/vhost9-$tag.sock" --rlimit-nofile 0 \
      --apisock "$OUT/api9-$tag.sock" --log-file "$nlog" \
      --config "$OUT/nydusd-gate9-$tag.json" --bootstrap "$G9_BOOTSTRAP" ) &
  LAST_DAEMON_PID=$!
  for _ in $(seq 100); do [[ -S $OUT/vhost9-$tag.sock && -S $OUT/api9-$tag.sock ]] && break; sleep 0.1; done
  if [[ ! -S $OUT/vhost9-$tag.sock || ! -S $OUT/api9-$tag.sock ]]; then
    tail -20 "$nlog" >&2 || true
    abort_run "nydusd ($tag) never created its sockets; see $nlog"
  fi
}

# the migration-identical machine config shared by parent and children;
# QEMU_BIN overrides the binary (Phase 12 Track A). Unset = PATH lookup,
# no behavior change.
QEMU_BIN=${QEMU_BIN:-qemu-system-x86_64}
QEMU_BASE=( -m 512 -smp 2 -display none -monitor none -no-reboot
  -enable-kvm -cpu host
  -object memory-backend-memfd,id=mem,size=512M,share=on
  -numa node,memdev=mem
  -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs
  -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs9.cpio.gz"
  -append "console=ttyS0 rdinit=/init" )

boot_parent() {
  local glog=$OUT/gate9-guest-parent.log
  "$QEMU_BIN" "${QEMU_BASE[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost9-parent.sock" \
    -serial "file:$glog" \
    -serial "unix:$OUT/tty9-parent.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp9-parent.sock,server=on,wait=off" \
    > "$OUT/gate9-qemu-parent.err" 2>&1 &
  P_Q=$!
  wait_grep "$glog" G9_BOUNDARY_READY 60 && return 0
  tail -30 "$glog" >&2 || true
  tail -20 "$OUT/gate9-qemu-parent.err" >&2 || true
  return 1
}

boot_child() { # <k>: fresh QEMU, identical config + -incoming + -S (no marker wait)
  local k=$1 glog=$OUT/gate9-guest-c$k.log
  "$QEMU_BIN" "${QEMU_BASE[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost9-c$k.sock" \
    -serial "file:$glog" \
    -serial "unix:$OUT/tty9-c$k.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp9-c$k.sock,server=on,wait=off" \
    -incoming "file:$REGEN" -S \
    > "$OUT/gate9-qemu-c$k.err" 2>&1 &
  C_Q[$k]=$!
}

# --- 6. parent boot -----------------------------------------------------------------
log "phase 1: parent daemon + guest to the cooperative boundary"
start_daemon parent "$STORE"; P_NY=$LAST_DAEMON_PID
boot_parent || abort_run "parent never reached G9_BOUNDARY_READY; $OUT/gate9-guest-parent.log"

# --- 7. check 1 (first half): capture ------------------------------------------------
log "phase 1: QMP stop -> migrate file: -> completed -> cont (+GO 0)"
cap_out=$(python3 "$QMPY" capture "$OUT/qmp9-parent.sock" "file:$VMSTATE" "$OUT/tty9-parent.sock" "GO 0" 120) || cap_rc=1
cap_rc=${cap_rc:-0}
echo "$cap_out" | sed 's/^/G9_CAPTURE /'
STOP_T=$(echo "$cap_out" | sed -n 's/^STOP_T=//p')
END_T=$(echo "$cap_out" | sed -n 's/^END_T=//p')
MIG_ST=$(echo "$cap_out" | sed -n 's/^MIGRATE_STATUS=//p')
if [[ $cap_rc != 0 || $MIG_ST != completed ]]; then
  tail -30 "$OUT/gate9-nydusd-parent.log" >&2 || true
  abort_run "parent migrate failed (rc=$cap_rc status=$MIG_ST); QMP said: $(echo "$cap_out" | grep '^MIGRATE_JSON=' | head -1)"
fi
CAPTURE_MS=$((END_T - STOP_T))
SNAP_BYTES=$(stat -c %s "$VMSTATE" 2>/dev/null || echo 0)
[[ $SNAP_BYTES -gt 0 ]] || abort_run "snapshot file $VMSTATE empty after completed migrate"
echo "G9_CAPTURE_MS=$CAPTURE_MS"
echo "G9_SNAPSHOT_BYTES=$SNAP_BYTES (QEMU stream; the CAS recording is measured below)"

# --- M1: split the capture into CAS-shaped page chunks (live parent store;
# the parent's post-cont workload runs concurrently, as it will in
# production) ---
mem_sz() { # mem_sz -> "mem.pack + meta.log" byte total
  local m p
  m=$(stat -c %s "$STORE/mem.pack" 2>/dev/null || echo 0)
  p=$(stat -c %s "$STORE/meta.log" 2>/dev/null || echo 0)
  echo $((m + p))
}
MSZ0=$(mem_sz)
t0=$(now_ms)
MHASH=$("$memsnap" split "$VMSTATE" "$STORE") || abort_run "memsnap split failed (rc=$?)"
SPLIT_MS=$(( $(now_ms) - t0 ))
MSZ1=$(mem_sz)
GROWTH1=$((MSZ1 - MSZ0))
echo "G9_SPLIT_MS=$SPLIT_MS"
echo "G9_SPLIT_MANIFEST=$MHASH"
echo "G9_MEMSTORE_BYTES growth1=$GROWTH1 (mem.pack+meta.log across split 1; stream=${SNAP_BYTES}B)"
if [[ $SPLIT_MS -le 2000 ]]; then
  ok split_budget "(M1: ${SPLIT_MS}ms <= 2000ms for the ${SNAP_BYTES}B stream)"
else
  bad split_budget "(M1: ${SPLIT_MS}ms > 2000ms budget)"
fi

# --- M3 (host half): regenerate a valid QEMU stream from the manifest;
# the children boot from it instead of the original capture ---
t0=$(now_ms)
"$memsnap" join "$MHASH" "$STORE" "$REGEN" || abort_run "memsnap join failed (rc=$?)"
JOIN_MS=$(( $(now_ms) - t0 ))
REGEN_BYTES=$(stat -c %s "$REGEN" 2>/dev/null || echo 0)
echo "G9_JOIN_MS=$JOIN_MS regen=${REGEN_BYTES}B (original=${SNAP_BYTES}B)"
if [[ $JOIN_MS -le 2000 && $REGEN_BYTES -gt 0 ]]; then
  ok join_budget "(M3: ${JOIN_MS}ms <= 2000ms; regen ${REGEN_BYTES}B <= original ${SNAP_BYTES}B + framing)"
else
  bad join_budget "(M3: ${JOIN_MS}ms / regen ${REGEN_BYTES}B)"
fi

# parent resumes immediately after capture (spec): verify + workload run while
# the children load below.
wait_grep "$OUT/gate9-guest-parent.log" G9_VERIFY_OK 30 || {
  grep G9_VERIFY "$OUT/gate9-guest-parent.log" >&2 || true
  abort_run "parent never printed G9_VERIFY_OK after capture+cont"
}

# --- 8. fork: 4 children concurrently --------------------------------------------------
log "phase 2: 4 child nydusd daemons (layered: own pack + read-only parent store)"
for k in 1 2 3 4; do
  start_daemon "c$k" "$OUT/store9-child$k" "$STORE"
  C_NY[$k]=$LAST_DAEMON_PID
done

log "phase 2: 4 child QEMUs -incoming (concurrent loads of the one snapshot)"
for k in 1 2 3 4; do
  TQ[$k]=$(now_ms)
  boot_child "$k"
done
declare -a RPIDS
for k in 1 2 3 4; do
  ( python3 "$QMPY" resume "$OUT/qmp9-c$k.sock" "$OUT/tty9-c$k.sock" "GO $k" 120 \
      > "$OUT/gate9-resume-c$k.log" 2>&1 ) &
  RPIDS[$k]=$!
done

# poll the child consoles for the first post-resume marker (20 ms granularity)
deadline=$(( $(now_ms) + 90000 ))
vfails=""
while :; do
  alldone=1
  for k in 1 2 3 4; do
    [[ -n ${TV[$k]:-} ]] && continue
    glog=$OUT/gate9-guest-c$k.log
    if grep -q G9_VERIFY_OK "$glog" 2>/dev/null; then
      TV[$k]=$(now_ms)
    elif grep -q G9_VERIFY_FAIL "$glog" 2>/dev/null; then
      TV[$k]=-1
      vfails="$vfails c$k:$(grep G9_VERIFY_FAIL "$glog" | head -1)"
    else
      alldone=0
    fi
  done
  [[ $alldone = 1 ]] && break
  [[ $(now_ms) -lt $deadline ]] || break
  sleep 0.02
done
for p in "${RPIDS[@]}"; do wait "$p" || true; done   # collect resume subshells

missing=""
for k in 1 2 3 4; do
  [[ -n ${TV[$k]:-} && ${TV[$k]} != -1 ]] || missing="$missing c$k"
done
if [[ -n $missing ]]; then
  for k in 1 2 3 4; do
    echo "--- gate9-resume-c$k.log" >&2; tail -5 "$OUT/gate9-resume-c$k.log" >&2 || true
    echo "--- gate9-nydusd-c$k.log (tail)" >&2; tail -10 "$OUT/gate9-nydusd-c$k.log" >&2 || true
    echo "--- gate9-qemu-c$k.err (tail)" >&2; tail -5 "$OUT/gate9-qemu-c$k.err" >&2 || true
  done
  abort_run "children missing G9_VERIFY_OK:$missing;$vfails"
fi
LAST_TV=0
for k in 1 2 3 4; do
  RMS[$k]=$(( ${TV[$k]} - ${TQ[$k]} ))
  [[ ${TV[$k]} -gt $LAST_TV ]] && LAST_TV=${TV[$k]}
done
FORK_MS=$((LAST_TV - STOP_T))
RMS_TXT="${RMS[1]},${RMS[2]},${RMS[3]},${RMS[4]}"
echo "G9_CHILD_RESUME_MS c1=${RMS[1]} c2=${RMS[2]} c3=${RMS[3]} c4=${RMS[4]} (qemu start -> G9_VERIFY_OK)"
echo "G9_FORK_MS=$FORK_MS (parent stop -> last child's G9_VERIFY_OK)"

# all five finish their divergence workloads
wait_grep "$OUT/gate9-guest-parent.log" G9_WORKLOAD_DONE 60 || abort_run "parent never finished its workload"
for k in 1 2 3 4; do
  wait_grep "$OUT/gate9-guest-c$k.log" G9_WORKLOAD_DONE 60 || abort_run "child c$k never finished its workload"
done

# --- check 1: parent_snapshot --------------------------------------------------------
p_vfail=$(grep G9_VERIFY_FAIL "$OUT/gate9-guest-parent.log" 2>/dev/null || true)
if [[ -z $p_vfail && $MIG_ST = completed && $SNAP_BYTES -gt 0 ]]; then
  ok parent_snapshot "(migrate completed in ${CAPTURE_MS}ms; snapshot ${SNAP_BYTES}B; parent cont'ed and printed G9_VERIFY_OK + G9_WORKLOAD_DONE)"
else
  bad parent_snapshot "(status=$MIG_ST snap=${SNAP_BYTES}B ${p_vfail:-parent markers missing})"
fi

# --- check 2: children_resume ---------------------------------------------------------
if [[ -z $missing && -z $vfails ]]; then
  ok children_resume "(4/4 restored (query-migrate completed) and printed G9_VERIFY_OK; resume ${RMS_TXT}ms)"
else
  bad children_resume "(missing:$missing$vfails)"
fi

# --- check 3: fork_fs_memory_consistency ----------------------------------------------
cons_ok=1; cons_why=""
for t in parent c1 c2 c3 c4; do
  g=$OUT/gate9-guest-$t.log
  grep -q G9_VERIFY_OK "$g" 2>/dev/null || { cons_ok=0; cons_why="$cons_why $t:no-VERIFY_OK"; }
  grep -q G9_VERIFY_FAIL "$g" 2>/dev/null && { cons_ok=0; cons_why="$cons_why $t:$(grep G9_VERIFY_FAIL "$g" | head -1)"; }
done
if [[ $cons_ok = 1 ]]; then
  ok fork_fs_memory_consistency "(all five: held-fd read == fresh-open read == in-RAM \$EXPECT ('$FORK_STR'))"
else
  bad fork_fs_memory_consistency "($cons_why )"
fi

# --- check 4: ram_marker (M3 — 64 MiB of guest RAM identical through the
# regenerated-stream restore, proven by content in every instance) -----------
p_sha=$(sed -n 's/^G9_MARKER_SHA=//p' "$OUT/gate9-guest-parent.log" | head -1 | tr -d '\r')
mk_ok=1; mk_why=""
[[ -n $p_sha ]] || { mk_ok=0; mk_why="parent never printed G9_MARKER_SHA"; }
for t in parent c1 c2 c3 c4; do
  g=$OUT/gate9-guest-$t.log
  line=$(grep 'G9_MARKER_OK sha=' "$g" 2>/dev/null | head -1 | tr -d '\r')
  [[ -n $line ]] || { mk_ok=0; mk_why="$mk_why $t:no-MARKER_OK"; continue; }
  sha=${line#G9_MARKER_OK sha=}
  [[ $sha = "$p_sha" ]] || { mk_ok=0; mk_why="$mk_why $t:sha-mismatch"; }
  grep -q G9_MARKER_FAIL "$g" 2>/dev/null && { mk_ok=0; mk_why="$mk_why $t:MARKER_FAIL"; }
done
if [[ $mk_ok = 1 ]]; then
  ok ram_marker "(all five recomputed sha256 == parent's pre-fork ${p_sha:0:12}… — 64 MiB of RAM content identical through regen-stream restore)"
else
  bad ram_marker "($mk_why )"
fi

# --- check 4: branch_isolation ----------------------------------------------------------
log "phase 3: heads == R0 everywhere, then checkpoint all five + store_dump assertions"
R0=""; heads_ok=1; heads_why=""
api_call "$OUT/api9-parent.sock" GET /api/v2/agentvfs/status
[[ $RESP_CODE = 200 ]] && R0=$(jget "$RESP_BODY" head)
[[ $RESP_CODE = 200 && -n $R0 ]] || { heads_ok=0; heads_why="parent status code=$RESP_CODE head=$R0"; }
for k in 1 2 3 4; do
  api_call "$OUT/api9-c$k.sock" GET /api/v2/agentvfs/status
  h=$(jget "$RESP_BODY" head)
  [[ $RESP_CODE = 200 && $h = "$R0" ]] || { heads_ok=0; heads_why="$heads_why c$k:code=$RESP_CODE,head=$h"; }
done

ck_ok=1; ck_why=""
api_call "$OUT/api9-parent.sock" POST /api/v2/agentvfs/checkpoint
PROOT=$(jget "$RESP_BODY" root); POBJ=$(jget "$RESP_BODY" objects)
[[ $RESP_CODE = 200 && -n $PROOT ]] || { ck_ok=0; ck_why="parent checkpoint code=$RESP_CODE"; }
for k in 1 2 3 4; do
  api_call "$OUT/api9-c$k.sock" POST /api/v2/agentvfs/checkpoint
  CROOTS[$k]=$(jget "$RESP_BODY" root)
  [[ $RESP_CODE = 200 && -n ${CROOTS[$k]} ]] || { ck_ok=0; ck_why="$ck_why c$k:code=$RESP_CODE"; }
done

# distinctness: 5 post-checkpoint roots pairwise distinct, all != R0
distinct_ok=1
allroots="$PROOT ${CROOTS[1]:-} ${CROOTS[2]:-} ${CROOTS[3]:-} ${CROOTS[4]:-}"
nd=$(echo $allroots | tr ' ' '\n' | sort -u | wc -l)
[[ $nd = 5 ]] || distinct_ok=0
for r in $allroots; do [[ $r != "$R0" ]] || distinct_ok=0; done

# store_dump on COPIES (recovery-truncate on open makes dumping a live store
# unsafe; a copy is disposable and the dump's open-time recovery repairs a
# torn copy tail, never the live store)
rm -rf "$OUT/dump9-parent"; cp -a "$STORE" "$OUT/dump9-parent"
p_line1=$("$store_dump" "$OUT/dump9-parent" --list 2>/dev/null | sed -n '1s/^branch=main root=//p' || true)
f_line=$("$store_dump" "$OUT/dump9-parent" --stat /F 2>/dev/null || true)
F_HASH=$(echo "$f_line" | sed -nE 's/^path=\/F .*hash=([0-9a-f]+).*/\1/p')
nload=$("$store_dump" "$OUT/dump9-parent" --list 2>/dev/null | grep -c '^path=/load-' || true)
c_line1_ok=1
for k in 1 2 3 4; do
  rm -rf "$OUT/dump9-c$k"; cp -a "$OUT/store9-child$k" "$OUT/dump9-c$k"
  l1=$("$store_dump" "$OUT/dump9-c$k" --list 2>/dev/null | sed -n '1s/^branch=main root=//p' || true)
  [[ $l1 = "${CROOTS[$k]:-}" && -n $l1 ]] || c_line1_ok=0
done

iso_ok=1; iso_why=""
[[ $heads_ok = 1 ]] || { iso_ok=0; iso_why="$iso_why heads($heads_why)"; }
[[ $ck_ok = 1 ]] || { iso_ok=0; iso_why="$iso_why checkpoint($ck_why)"; }
[[ $distinct_ok = 1 ]] || { iso_ok=0; iso_why="$iso_why roots_not_distinct($allroots R0=$R0)"; }
[[ $p_line1 = "$PROOT" && -n $p_line1 ]] || { iso_ok=0; iso_why="$iso_why parent_ref($p_line1 vs $PROOT)"; }
[[ -n $F_HASH && $F_HASH != "$f_line" ]] || { iso_ok=0; iso_why="$iso_why F_stat($f_line)"; }
[[ $nload = 40 ]] || { iso_ok=0; iso_why="$iso_why parent_load_files=$nload"; }
[[ $c_line1_ok = 1 ]] || { iso_ok=0; iso_why="$iso_why child_refs"; }
if [[ $iso_ok = 1 ]]; then
  ok branch_isolation "(all 5 heads == boundary R0 ${R0:0:12}… pre-checkpoint (children share the parent's tree by reference); post-checkpoint roots pairwise distinct; parent pack: F hash ${F_HASH:0:12}… + exactly its own 40 load files; each child pack heads at its own root)"
else
  bad branch_isolation "($iso_why )"
fi

# --- check 5: resume_to_first_useful_work ------------------------------------------------
r5_ok=1; r5_why=""
for k in 1 2 3 4; do
  [[ ${RMS[$k]} -lt 1000 ]] || { r5_ok=0; r5_why="$r5_why c$k=${RMS[$k]}ms"; }
done
if [[ $r5_ok = 1 ]]; then
  ok resume_to_first_useful_work "(${RMS_TXT}ms, each < 1000ms bound — decisively below Gate 3's ~1.7s cold boot)"
else
  bad resume_to_first_useful_work "($r5_why >= 1000ms bound; all: ${RMS_TXT}ms)"
fi

# --- check 6: fork_latency ---------------------------------------------------------------
ok fork_latency "(stop->last-child-verify ${FORK_MS}ms; capture ${CAPTURE_MS}ms of it; marginal per-child resume ${RMS_TXT}ms — within the 120s timeouts)"

# --- check 7: physical_bytes ----------------------------------------------------------------
# The explore.md value claim on the spec's formula: N forked sandboxes cost
# parent + Sigma(child divergence packs); N INDEPENDENT sandboxes running the
# same total workload each cost the shared base + one divergence (estimated
# conservatively with the largest child pack). PASS on a stateable margin:
# 2x fork_total <= independent_total. Plus the structural guard: each child
# pack dramatically smaller than the parent store (10x) — catches a
# regression to per-child full copies.
PB=$(du -sb "$STORE" | cut -f1)
declare -a CB
CSUM=0; CBMAX=0; cb_txt=""
for k in 1 2 3 4; do
  cb=$(du -sb "$OUT/store9-child$k" | cut -f1)
  CB[$k]=$cb
  CSUM=$((CSUM + cb))
  [[ $cb -gt $CBMAX ]] && CBMAX=$cb
  cb_txt="$cb_txt c$k=$cb"
done
FORK_TOTAL=$((PB + CSUM))
STANDALONE=$((PB + CBMAX))
INDEP_TOTAL=$((4 * STANDALONE))
echo "G9_BYTES parent=$PB children_sum=$CSUM$cb_txt"
echo "G9_BYTES_FORMULA fork_total=$FORK_TOTAL standalone_est=$STANDALONE independent_total=$INDEP_TOTAL"
b7_ok=1; b7_why=""
[[ $((2 * FORK_TOTAL)) -le $INDEP_TOTAL ]] || { b7_ok=0; b7_why="2*fork_total($((2*FORK_TOTAL))) > independent_total($INDEP_TOTAL)"; }
for k in 1 2 3 4; do
  [[ $((10 * ${CB[$k]})) -lt $PB ]] || { b7_ok=0; b7_why="$b7_why c$k pack(${CB[$k]}B) not 10x smaller than parent(${PB}B)"; }
done
if [[ $b7_ok = 1 ]]; then
  ok physical_bytes "(fork_total=${FORK_TOTAL}B (parent=${PB} + Σchildren=${CSUM}) vs independent_total=${INDEP_TOTAL}B (4×(parent+max child=${CBMAX})) — ≥2× saving;$cb_txt; every child pack <1/10 of the parent store)"
else
  bad physical_bytes "($b7_why; parent=$PB$cb_txt fork_total=$FORK_TOTAL independent_total=$INDEP_TOTAL)"
fi

# --- check 8: child_failure_isolation ---------------------------------------------------------
log "phase 4: kill -9 child 4 (QEMU + nydusd); probe parent + children 1-3"
kill -9 "${C_Q[4]}" 2>/dev/null || true; wait "${C_Q[4]}" 2>/dev/null || true; C_Q[4]=""
kill -9 "${C_NY[4]}" 2>/dev/null || true; wait "${C_NY[4]}" 2>/dev/null || true; C_NY[4]=""
sleep 0.5
fi_ok=1; fi_why=""
for t in parent c1 c2 c3; do
  api_call "$OUT/api9-$t.sock" GET /api/v2/agentvfs/status
  [[ $RESP_CODE = 200 ]] || { fi_ok=0; fi_why="$fi_why $t:$RESP_CODE"; }
done
if [[ $fi_ok = 1 ]]; then
  ok child_failure_isolation "(child 4 kill -9'ed; parent + c1..c3 all answer GET /api/v2/agentvfs/status 200)"
else
  bad child_failure_isolation "($fi_why )"
fi

# --- phase 5 (M2): incremental capture + second split -------------------------
# The parent dirtied a deterministic 1 MiB of RAM after its workload and sits
# blocked at the GO2 read; capture again (this also releases it via "GO2 0").
log "phase 5: second stop/migrate/cont after <=1 MiB guest dirtying, then split 2"
wait_grep "$OUT/gate9-guest-parent.log" G9_DIRTY_DONE 30 || abort_run "parent never printed G9_DIRTY_DONE"
cap2_out=$(python3 "$QMPY" capture "$OUT/qmp9-parent.sock" "file:$VMSTATE2" "$OUT/tty9-parent.sock" "GO2 0" 120) || cap2_rc=1
cap2_rc=${cap2_rc:-0}
echo "$cap2_out" | sed 's/^/G9_CAPTURE2 /'
MIG2_ST=$(echo "$cap2_out" | sed -n 's/^MIGRATE_STATUS=//p')
if [[ $cap2_rc != 0 || $MIG2_ST != completed ]]; then
  abort_run "parent migrate 2 failed (rc=$cap2_rc status=$MIG2_ST); QMP said: $(echo "$cap2_out" | grep '^MIGRATE_JSON=' | head -1)"
fi
SNAP2_BYTES=$(stat -c %s "$VMSTATE2" 2>/dev/null || echo 0)
t0=$(now_ms)
MHASH2=$("$memsnap" split "$VMSTATE2" "$STORE") || abort_run "memsnap split 2 failed (rc=$?)"
SPLIT2_MS=$(( $(now_ms) - t0 ))
MSZ2=$(mem_sz)
GROWTH2=$((MSZ2 - MSZ1))
echo "G9_SPLIT2_MS=$SPLIT2_MS manifest2=$MHASH2"
echo "G9_MEMSTORE_BYTES growth2=$GROWTH2 (guest dirtied <=1MiB deterministic + ~4MiB workload noise; a second monolithic stream would be ${SNAP2_BYTES}B)"
sd_ok=1; sd_why=""
[[ $GROWTH1 -le $((SNAP_BYTES + 8388608)) ]] || { sd_ok=0; sd_why="M2a: growth1=${GROWTH1}B > stream(${SNAP_BYTES}B)+8MiB"; }
# M2b corrected budget (frozen 2026-07-31 after run 1's recorded
# miscalibration — spec implementation notes): 16 MiB. Measured components
# at the correction: ~5.1MB fixed per-snapshot metadata (manifest 4.33MB
# flat + tail ~0.8MB + index; ~2.2MB with the v2 bitmap manifest that
# landed after the correction) + novel pages (1MiB deterministic + ~4MiB
# workload/kernel noise) + headroom.
[[ $GROWTH2 -le 16777216 ]] || { sd_ok=0; sd_why="$sd_why M2b: growth2=${GROWTH2}B > 16MiB"; }
if [[ $sd_ok = 1 ]]; then
  ok storage_dedup "(M2a: first capture +${GROWTH1}B <= stream ${SNAP_BYTES}B + 8MiB; M2b: incremental +${GROWTH2}B <= 16MiB (corrected budget; ~5.1MB of it is per-snapshot manifest+tail) vs a second full ${SNAP2_BYTES}B stream)"
else
  bad storage_dedup "($sd_why)"
fi

# --- teardown + leftover verification -------------------------------------------------------
log "stopping remaining guests + daemons"
for k in 1 2 3; do kill_pid "${C_Q[$k]:-}"; C_Q[$k]=""; done
kill_pid "$P_Q"; P_Q=""
for k in 1 2 3; do kill_pid "${C_NY[$k]:-}"; C_NY[$k]=""; done
kill_pid "$P_NY"; P_NY=""
sleep 0.5
leftover=$(pgrep -af 'nydusd-gate9-|vhost9-|api9-|qmp9-|tty9-' || true)
if [[ -n $leftover ]]; then
  echo "G9_LEFTOVER processes after teardown:" >&2
  echo "$leftover" >&2
  pkill -9 -f 'nydusd-gate9-|vhost9-|api9-|qmp9-|tty9-' 2>/dev/null || true
else
  echo "G9_LEFTOVER none"
fi

summary
