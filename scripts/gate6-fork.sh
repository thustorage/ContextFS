#!/usr/bin/env bash
# Gate 6 N-way sandbox fork (spec: docs/superpowers/specs/2026-07-30-agentvfs-phase6-sandbox-fork-design.md,
# section "Gate 6 — N-way fork of a running sandbox") at system scale: fork a
# RUNNING sandbox — memory and filesystem together — into N=4 children that
# resume from the parent's exact memory image and share its filesystem by
# reference, diverging copy-on-write into per-child pack overlays.
#
#   Topology: parent nydusd on $OUT/store6 (recreated per run, branch main).
#   At the guest's cooperative boundary the host QMP-stops the parent,
#   migrate-to-file captures RAM + the nydusd device-state blob (flush_all ->
#   commit -> save_state, one snapshot stream), then conts the parent — the
#   parent keeps running. Each child k = a fresh nydusd (own pack
#   $OUT/store6-child$k, "parent_store": $OUT/store6 opened READ-ONLY) + a
#   fresh QEMU with identical machine config + `-incoming file:`; during the
#   stream load nydusd LOADs the blob (restore_state: child-local ref naming
#   the parent's boundary root — branching by reference — and the inode and
#   handle tables, generations verbatim).
#
#   Boundary mechanism (recorded design choice): the guest echoes
#   G6_BOUNDARY_READY after sync, then blocks in `read` on a SECOND serial
#   port (ttyS1). The host unblocks each instance only AFTER its cont, with
#   one "GO <k>\n" line. This is the spec's cooperative boundary made
#   deterministic: a `sleep`-based idle would (a) race the host stop (guest
#   verifying pre-freeze = lost child markers) and (b) carry its leftover
#   into every post-resume measurement, defeating check 5. The GO line also
#   delivers the per-instance fork index k, which the divergence workload
#   embeds in its file contents: busybox 1.36 `date` has no %N (measured:
#   prints the literal), and urandom/boot_id are RAM-resident — identical
#   across fork children — so the host-supplied index is the unique
#   discriminator. Parent gets "GO 0".
#
#   Checks (GATE6_PASS/GATE6_FAIL each + summary):
#     1 parent_snapshot          migrate completed, snapshot non-empty,
#                                parent conts and finishes verify+workload
#     2 children_resume          all 4 restore (query-migrate completed) and
#                                print G6_VERIFY_OK
#     3 fork_fs_memory_consistency  G6_VERIFY_OK in ALL FIVE logs: held-fd
#                                read == fresh-open read == in-RAM $EXPECT
#     4 branch_isolation         pre-checkpoint: all 5 daemon heads == R0
#                                (children share the parent's boundary tree
#                                by reference); post-checkpoint: 5 roots
#                                pairwise distinct; store_dump on store
#                                COPIES: parent carries /F + exactly its own
#                                40 load files, each child pack heads at its
#                                own root (store_dump caveat: a child pack's
#                                tree objects resolve through the parent
#                                layer, so only its first ref line is
#                                host-readable — the assertions are built on
#                                that line + the status API + the parent's
#                                full dump)
#     5 resume_to_first_useful_work  per-child QEMU-start -> G6_VERIFY_OK,
#                                PASS if each < 1000 ms (Gate 3 cold boot
#                                ~= 1.7 s)
#     6 fork_latency             parent-stop -> last child's G6_VERIFY_OK,
#                                printed for Gate 7 (PASS = within timeouts)
#     7 physical_bytes           the explore.md value claim on the spec's
#                                formula: fork_total = du(parent) + Sigma
#                                du(child packs) vs independent_total =
#                                N x (du(parent) + max child pack) (N
#                                independent sandboxes running the same
#                                total workload: the shared base + one
#                                divergence each). PASS on a stateable
#                                margin: 2 x fork_total <= independent_total
#                                (>=2x saving; Gate 7 refines it). Also
#                                asserts each child pack is dramatically
#                                smaller than the parent store (10x child <
#                                parent) — catches a regression to per-child
#                                full copies.
#     8 child_failure_isolation  kill -9 child 4 (QEMU+nydusd); parent and
#                                children 1-3 still answer GET status 200
#
#   Workload asymmetry (the value claim's shape): the pre-fork shared base
#   is bench.tar (~1,000 files with hardlinks/symlinks/fifo, extracted into
#   /mnt/vfs/shared and committed before the boundary); each instance's
#   post-fork divergence is only 40 small files (~22 KB/pack incl. per-node
#   attrs blocks). N forked sandboxes must therefore cost far fewer physical
#   bytes than N independent ones — measured in check 7.
#
#   Honest accounting (spec, "The memory half"): the snapshot file is a full
#   copy of guest RAM and every child restores private pages — no stock-QEMU
#   COW memory fork exists; N children = N full RAM copies. The dedup claim
#   is on the filesystem half (check 7).
#
# Idempotent: store6* and cache6-* are recreated per run; gate6-suffixed
# processes from previous runs are swept at start; the EXIT trap kills
# everything this run started. Logs: $OUT/gate6-guest-{parent,c1..c4}.log,
# $OUT/gate6-nydusd-{parent,c1..c4}.log, $OUT/gate6-qemu-*.err,
# $OUT/gate6-resume-c*.log, snapshot $OUT/parent.vmstate.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
WORK=$OUT/workbench
KVER=$(uname -r)
STORE=$OUT/store6
VMSTATE=$OUT/parent.vmstate
QMPY=$OUT/gate6-qmp.py
# Bootstrap image is env-overridable (Gate 7 arm E runs this gate against the
# 10x bulk-padded variant); default is byte-identical to previous behavior.
G6_BOOTSTRAP=${G6_BOOTSTRAP:-$OUT/boot-workbench.rafs}
NCHILD=4
FORK_STR='FORK-BOUNDARY-G6-3f9c27d1'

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
log "building vendored nydusd + store_dump"
cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml"
cargo build --bin store_dump --manifest-path "$ROOT/Cargo.toml"
nydusd=$ROOT/target/debug/nydusd
store_dump=$ROOT/target/debug/store_dump
"$ROOT/scripts/build-workbench-fixture.sh"

if [[ ! -f $OUT/vmlinuz ]]; then
  log "fetching linux-image-$KVER"
  mkdir -p "$OUT/deb/x"
  ( cd "$OUT/deb" && apt-get download "linux-image-$KVER" )
  dpkg-deb -x "$OUT"/deb/linux-image-"$KVER"_*.deb "$OUT/deb/x"
  cp "$OUT/deb/x/boot/vmlinuz-$KVER" "$OUT/vmlinuz"
fi

# sweep leftovers from previous gate6 runs (patterns are gate6-specific;
# gates 4/5 use api4/api5/vhost5 and are unaffected)
pkill -f 'nydusd-gate6-|vhost6-|api6-|qmp6-|tty6-' 2>/dev/null || true
sleep 0.5
pkill -9 -f 'nydusd-gate6-|vhost6-|api6-|qmp6-|tty6-' 2>/dev/null || true

rm -rf "$STORE" "$OUT"/store6-child1 "$OUT"/store6-child2 "$OUT"/store6-child3 "$OUT"/store6-child4 \
       "$OUT"/cache6-parent "$OUT"/cache6-c1 "$OUT"/cache6-c2 "$OUT"/cache6-c3 "$OUT"/cache6-c4 \
       "$OUT"/dump6-parent "$OUT"/dump6-c1 "$OUT"/dump6-c2 "$OUT"/dump6-c3 "$OUT"/dump6-c4
rm -f "$OUT"/vhost6-*.sock "$OUT"/api6-*.sock "$OUT"/qmp6-*.sock "$OUT"/tty6-*.sock \
      "$OUT"/gate6-guest-*.log "$OUT"/gate6-nydusd-*.log "$OUT"/gate6-qemu-*.err \
      "$OUT"/gate6-resume-*.log "$VMSTATE"

# --- 2. pass/fail machinery ------------------------------------------------------
pass=0; fail=0; seen=""
CHECKS="parent_snapshot children_resume fork_fs_memory_consistency branch_isolation resume_to_first_useful_work fork_latency physical_bytes child_failure_isolation"
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE6_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE6_FAIL $1${2:+ $2}"; }

# metrics (filled in as phases run; summary prints them either way)
CAPTURE_MS="?"; SNAP_BYTES="?"; FORK_MS="?"; PB="?"; CSUM="?"
RMS_TXT="?,?,?,?"

summary() {
  echo
  echo "guest logs:  $OUT/gate6-guest-{parent,c1..c4}.log"
  echo "nydusd logs: $OUT/gate6-nydusd-{parent,c1..c4}.log"
  echo "snapshot:    $VMSTATE"
  if [[ $fail = 0 && $pass -gt 0 ]]; then
    echo "GATE6_PASS (8 checks; capture=${CAPTURE_MS}ms; fork=${FORK_MS}ms; child-resume=${RMS_TXT}ms; bytes parent=${PB} children=${CSUM})"
    return 0
  fi
  echo "GATE6_FAIL ($pass passed, $fail failed; capture=${CAPTURE_MS}ms; fork=${FORK_MS}ms; child-resume=${RMS_TXT}ms; bytes parent=${PB} children=${CSUM})"
  return 1
}

abort_run() { # catastrophic phase failure: every unreported check fails
  echo "GATE6_ABORT: $*" >&2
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
rm -rf "$OUT/irfs6"; mkdir -p "$OUT/irfs6"
cat > "$OUT/irfs6/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo G6_MOUNT_FAILED; exec /bin/sh; }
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
EXPECT='FORK-BOUNDARY-G6-3f9c27d1'
echo "$EXPECT" > $V/F
exec 8< $V/F          # hold an open fd on F across the fork
sync
echo G6_BOUNDARY_READY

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
  echo G6_VERIFY_OK
else
  echo "G6_VERIFY_FAIL fd8='$got_fd' fresh='$got_new' want='$EXPECT'"
fi

# --- divergence workload (unique per instance via the host-delivered index) ---
i=1
while [ $i -le 40 ]; do
  echo "tick-inst$INST-$(date +%s)-$i" > $V/load-$i
  i=$((i+1))
done
echo G6_WORKLOAD_DONE
exec /bin/sh
INIT
mkdir -p "$OUT/irfs6"/{bin,proc,sys,dev,mnt,bench,lib/modules}
cp "$(command -v busybox)" "$OUT/irfs6/bin/busybox"
cp "$WORK/bench.tar" "$OUT/irfs6/bench/"
( cd "$OUT/irfs6/bin" && for f in $(./busybox --list); do
    [[ $f = busybox ]] && continue
    ln -sf busybox "$f"
  done )
ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
case "$ko" in
  *.zst) zstd -dq -c "$ko" > "$OUT/irfs6/lib/modules/virtiofs.ko" ;;
  *.xz)  xz -dc "$ko" > "$OUT/irfs6/lib/modules/virtiofs.ko" ;;
  *.gz)  gzip -dc "$ko" > "$OUT/irfs6/lib/modules/virtiofs.ko" ;;
  *)     cp "$ko" "$OUT/irfs6/lib/modules/virtiofs.ko" ;;
esac
chmod +x "$OUT/irfs6/init"
( cd "$OUT/irfs6" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs6.cpio.gz" )

# --- 5. daemon + guest starters -----------------------------------------------------
LAST_DAEMON_PID=""
start_daemon() { # <tag> <store> [parent_store]; sets LAST_DAEMON_PID
  local tag=$1 store=$2 parent=${3:-}
  local nlog=$OUT/gate6-nydusd-$tag.log
  local extra=""
  [[ -n $parent ]] && extra=',
    "parent_store": "'"$parent"'"'
  cat > "$OUT/nydusd-gate6-$tag.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache6-$tag" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0$extra
  }
}
JSON
  rm -f "$OUT/vhost6-$tag.sock" "$OUT/api6-$tag.sock"
  : > "$nlog"
  ( umask 077; exec "$nydusd" virtiofs --sock "$OUT/vhost6-$tag.sock" --rlimit-nofile 0 \
      --apisock "$OUT/api6-$tag.sock" --log-file "$nlog" \
      --config "$OUT/nydusd-gate6-$tag.json" --bootstrap "$G6_BOOTSTRAP" ) &
  LAST_DAEMON_PID=$!
  for _ in $(seq 100); do [[ -S $OUT/vhost6-$tag.sock && -S $OUT/api6-$tag.sock ]] && break; sleep 0.1; done
  if [[ ! -S $OUT/vhost6-$tag.sock || ! -S $OUT/api6-$tag.sock ]]; then
    tail -20 "$nlog" >&2 || true
    abort_run "nydusd ($tag) never created its sockets; see $nlog"
  fi
}

# the migration-identical machine config shared by parent and children
QEMU_BASE=( -m 512 -smp 2 -display none -monitor none -no-reboot
  -enable-kvm -cpu host
  -object memory-backend-memfd,id=mem,size=512M,share=on
  -numa node,memdev=mem
  -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs
  -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs6.cpio.gz"
  -append "console=ttyS0 rdinit=/init" )

boot_parent() {
  local glog=$OUT/gate6-guest-parent.log
  qemu-system-x86_64 "${QEMU_BASE[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost6-parent.sock" \
    -serial "file:$glog" \
    -serial "unix:$OUT/tty6-parent.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp6-parent.sock,server=on,wait=off" \
    > "$OUT/gate6-qemu-parent.err" 2>&1 &
  P_Q=$!
  wait_grep "$glog" G6_BOUNDARY_READY 60 && return 0
  tail -30 "$glog" >&2 || true
  tail -20 "$OUT/gate6-qemu-parent.err" >&2 || true
  return 1
}

boot_child() { # <k>: fresh QEMU, identical config + -incoming + -S (no marker wait)
  local k=$1 glog=$OUT/gate6-guest-c$k.log
  qemu-system-x86_64 "${QEMU_BASE[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost6-c$k.sock" \
    -serial "file:$glog" \
    -serial "unix:$OUT/tty6-c$k.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp6-c$k.sock,server=on,wait=off" \
    -incoming "file:$VMSTATE" -S \
    > "$OUT/gate6-qemu-c$k.err" 2>&1 &
  C_Q[$k]=$!
}

# --- 6. parent boot -----------------------------------------------------------------
log "phase 1: parent daemon + guest to the cooperative boundary"
start_daemon parent "$STORE"; P_NY=$LAST_DAEMON_PID
boot_parent || abort_run "parent never reached G6_BOUNDARY_READY; $OUT/gate6-guest-parent.log"

# --- 7. check 1 (first half): capture ------------------------------------------------
log "phase 1: QMP stop -> migrate file: -> completed -> cont (+GO 0)"
cap_out=$(python3 "$QMPY" capture "$OUT/qmp6-parent.sock" "file:$VMSTATE" "$OUT/tty6-parent.sock" "GO 0" 120) || cap_rc=1
cap_rc=${cap_rc:-0}
echo "$cap_out" | sed 's/^/G6_CAPTURE /'
STOP_T=$(echo "$cap_out" | sed -n 's/^STOP_T=//p')
END_T=$(echo "$cap_out" | sed -n 's/^END_T=//p')
MIG_ST=$(echo "$cap_out" | sed -n 's/^MIGRATE_STATUS=//p')
if [[ $cap_rc != 0 || $MIG_ST != completed ]]; then
  tail -30 "$OUT/gate6-nydusd-parent.log" >&2 || true
  abort_run "parent migrate failed (rc=$cap_rc status=$MIG_ST); QMP said: $(echo "$cap_out" | grep '^MIGRATE_JSON=' | head -1)"
fi
CAPTURE_MS=$((END_T - STOP_T))
SNAP_BYTES=$(stat -c %s "$VMSTATE" 2>/dev/null || echo 0)
[[ $SNAP_BYTES -gt 0 ]] || abort_run "snapshot file $VMSTATE empty after completed migrate"
echo "G6_CAPTURE_MS=$CAPTURE_MS"
echo "G6_SNAPSHOT_BYTES=$SNAP_BYTES (full guest-RAM copy + device-state blob — no COW memory fork on stock QEMU)"

# parent resumes immediately after capture (spec): verify + workload run while
# the children load below.
wait_grep "$OUT/gate6-guest-parent.log" G6_VERIFY_OK 30 || {
  grep G6_VERIFY "$OUT/gate6-guest-parent.log" >&2 || true
  abort_run "parent never printed G6_VERIFY_OK after capture+cont"
}

# --- 8. fork: 4 children concurrently --------------------------------------------------
log "phase 2: 4 child nydusd daemons (layered: own pack + read-only parent store)"
for k in 1 2 3 4; do
  start_daemon "c$k" "$OUT/store6-child$k" "$STORE"
  C_NY[$k]=$LAST_DAEMON_PID
done

log "phase 2: 4 child QEMUs -incoming (concurrent loads of the one snapshot)"
for k in 1 2 3 4; do
  TQ[$k]=$(now_ms)
  boot_child "$k"
done
declare -a RPIDS
for k in 1 2 3 4; do
  ( python3 "$QMPY" resume "$OUT/qmp6-c$k.sock" "$OUT/tty6-c$k.sock" "GO $k" 120 \
      > "$OUT/gate6-resume-c$k.log" 2>&1 ) &
  RPIDS[$k]=$!
done

# poll the child consoles for the first post-resume marker (20 ms granularity)
deadline=$(( $(now_ms) + 90000 ))
vfails=""
while :; do
  alldone=1
  for k in 1 2 3 4; do
    [[ -n ${TV[$k]:-} ]] && continue
    glog=$OUT/gate6-guest-c$k.log
    if grep -q G6_VERIFY_OK "$glog" 2>/dev/null; then
      TV[$k]=$(now_ms)
    elif grep -q G6_VERIFY_FAIL "$glog" 2>/dev/null; then
      TV[$k]=-1
      vfails="$vfails c$k:$(grep G6_VERIFY_FAIL "$glog" | head -1)"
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
    echo "--- gate6-resume-c$k.log" >&2; tail -5 "$OUT/gate6-resume-c$k.log" >&2 || true
    echo "--- gate6-nydusd-c$k.log (tail)" >&2; tail -10 "$OUT/gate6-nydusd-c$k.log" >&2 || true
    echo "--- gate6-qemu-c$k.err (tail)" >&2; tail -5 "$OUT/gate6-qemu-c$k.err" >&2 || true
  done
  abort_run "children missing G6_VERIFY_OK:$missing;$vfails"
fi
LAST_TV=0
for k in 1 2 3 4; do
  RMS[$k]=$(( ${TV[$k]} - ${TQ[$k]} ))
  [[ ${TV[$k]} -gt $LAST_TV ]] && LAST_TV=${TV[$k]}
done
FORK_MS=$((LAST_TV - STOP_T))
RMS_TXT="${RMS[1]},${RMS[2]},${RMS[3]},${RMS[4]}"
echo "G6_CHILD_RESUME_MS c1=${RMS[1]} c2=${RMS[2]} c3=${RMS[3]} c4=${RMS[4]} (qemu start -> G6_VERIFY_OK)"
echo "G6_FORK_MS=$FORK_MS (parent stop -> last child's G6_VERIFY_OK)"

# all five finish their divergence workloads
wait_grep "$OUT/gate6-guest-parent.log" G6_WORKLOAD_DONE 60 || abort_run "parent never finished its workload"
for k in 1 2 3 4; do
  wait_grep "$OUT/gate6-guest-c$k.log" G6_WORKLOAD_DONE 60 || abort_run "child c$k never finished its workload"
done

# --- check 1: parent_snapshot --------------------------------------------------------
p_vfail=$(grep G6_VERIFY_FAIL "$OUT/gate6-guest-parent.log" 2>/dev/null || true)
if [[ -z $p_vfail && $MIG_ST = completed && $SNAP_BYTES -gt 0 ]]; then
  ok parent_snapshot "(migrate completed in ${CAPTURE_MS}ms; snapshot ${SNAP_BYTES}B; parent cont'ed and printed G6_VERIFY_OK + G6_WORKLOAD_DONE)"
else
  bad parent_snapshot "(status=$MIG_ST snap=${SNAP_BYTES}B ${p_vfail:-parent markers missing})"
fi

# --- check 2: children_resume ---------------------------------------------------------
if [[ -z $missing && -z $vfails ]]; then
  ok children_resume "(4/4 restored (query-migrate completed) and printed G6_VERIFY_OK; resume ${RMS_TXT}ms)"
else
  bad children_resume "(missing:$missing$vfails)"
fi

# --- check 3: fork_fs_memory_consistency ----------------------------------------------
cons_ok=1; cons_why=""
for t in parent c1 c2 c3 c4; do
  g=$OUT/gate6-guest-$t.log
  grep -q G6_VERIFY_OK "$g" 2>/dev/null || { cons_ok=0; cons_why="$cons_why $t:no-VERIFY_OK"; }
  grep -q G6_VERIFY_FAIL "$g" 2>/dev/null && { cons_ok=0; cons_why="$cons_why $t:$(grep G6_VERIFY_FAIL "$g" | head -1)"; }
done
if [[ $cons_ok = 1 ]]; then
  ok fork_fs_memory_consistency "(all five: held-fd read == fresh-open read == in-RAM \$EXPECT ('$FORK_STR'))"
else
  bad fork_fs_memory_consistency "($cons_why )"
fi

# --- check 4: branch_isolation ----------------------------------------------------------
log "phase 3: heads == R0 everywhere, then checkpoint all five + store_dump assertions"
R0=""; heads_ok=1; heads_why=""
api_call "$OUT/api6-parent.sock" GET /api/v2/agentvfs/status
[[ $RESP_CODE = 200 ]] && R0=$(jget "$RESP_BODY" head)
[[ $RESP_CODE = 200 && -n $R0 ]] || { heads_ok=0; heads_why="parent status code=$RESP_CODE head=$R0"; }
for k in 1 2 3 4; do
  api_call "$OUT/api6-c$k.sock" GET /api/v2/agentvfs/status
  h=$(jget "$RESP_BODY" head)
  [[ $RESP_CODE = 200 && $h = "$R0" ]] || { heads_ok=0; heads_why="$heads_why c$k:code=$RESP_CODE,head=$h"; }
done

ck_ok=1; ck_why=""
api_call "$OUT/api6-parent.sock" POST /api/v2/agentvfs/checkpoint
PROOT=$(jget "$RESP_BODY" root); POBJ=$(jget "$RESP_BODY" objects)
[[ $RESP_CODE = 200 && -n $PROOT ]] || { ck_ok=0; ck_why="parent checkpoint code=$RESP_CODE"; }
for k in 1 2 3 4; do
  api_call "$OUT/api6-c$k.sock" POST /api/v2/agentvfs/checkpoint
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
rm -rf "$OUT/dump6-parent"; cp -a "$STORE" "$OUT/dump6-parent"
p_line1=$("$store_dump" "$OUT/dump6-parent" --list 2>/dev/null | sed -n '1s/^branch=main root=//p' || true)
f_line=$("$store_dump" "$OUT/dump6-parent" --stat /F 2>/dev/null || true)
F_HASH=$(echo "$f_line" | sed -nE 's/^path=\/F .*hash=([0-9a-f]+).*/\1/p')
nload=$("$store_dump" "$OUT/dump6-parent" --list 2>/dev/null | grep -c '^path=/load-' || true)
c_line1_ok=1
for k in 1 2 3 4; do
  rm -rf "$OUT/dump6-c$k"; cp -a "$OUT/store6-child$k" "$OUT/dump6-c$k"
  l1=$("$store_dump" "$OUT/dump6-c$k" --list 2>/dev/null | sed -n '1s/^branch=main root=//p' || true)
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
  cb=$(du -sb "$OUT/store6-child$k" | cut -f1)
  CB[$k]=$cb
  CSUM=$((CSUM + cb))
  [[ $cb -gt $CBMAX ]] && CBMAX=$cb
  cb_txt="$cb_txt c$k=$cb"
done
FORK_TOTAL=$((PB + CSUM))
STANDALONE=$((PB + CBMAX))
INDEP_TOTAL=$((4 * STANDALONE))
echo "G6_BYTES parent=$PB children_sum=$CSUM$cb_txt"
echo "G6_BYTES_FORMULA fork_total=$FORK_TOTAL standalone_est=$STANDALONE independent_total=$INDEP_TOTAL"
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
  api_call "$OUT/api6-$t.sock" GET /api/v2/agentvfs/status
  [[ $RESP_CODE = 200 ]] || { fi_ok=0; fi_why="$fi_why $t:$RESP_CODE"; }
done
if [[ $fi_ok = 1 ]]; then
  ok child_failure_isolation "(child 4 kill -9'ed; parent + c1..c3 all answer GET /api/v2/agentvfs/status 200)"
else
  bad child_failure_isolation "($fi_why )"
fi

# --- teardown + leftover verification -------------------------------------------------------
log "stopping remaining guests + daemons"
for k in 1 2 3; do kill_pid "${C_Q[$k]:-}"; C_Q[$k]=""; done
kill_pid "$P_Q"; P_Q=""
for k in 1 2 3; do kill_pid "${C_NY[$k]:-}"; C_NY[$k]=""; done
kill_pid "$P_NY"; P_NY=""
sleep 0.5
leftover=$(pgrep -af 'nydusd-gate6-|vhost6-|api6-|qmp6-|tty6-' || true)
if [[ -n $leftover ]]; then
  echo "G6_LEFTOVER processes after teardown:" >&2
  echo "$leftover" >&2
  pkill -9 -f 'nydusd-gate6-|vhost6-|api6-|qmp6-|tty6-' 2>/dev/null || true
else
  echo "G6_LEFTOVER none"
fi

summary
