#!/usr/bin/env bash
# Gate 9b UFFD-served memory restore (spec: docs/superpowers/specs/
# 2026-08-01-agentvfs-phase9b-runtime-cow-design.md) at system scale:
# the Phase 6/9a fork flow, but the children restore LAZILY. Each child
# boots from a PAGE-LESS stream (memsnap join --light: prefix + ramblock
# geometry + device tail, no page records) with -incoming file: -S, and a
# per-child `memsnap serve` process — the child QEMU's PARENT (fork+exec,
# so Yama ptrace_scope=1 permits it) — injects a uffd MISSING registration
# into the child's own pc.ram VMA (CRIU-style syscall injection), then
# serves every guest page fault straight from the 9a CAS image
# (UFFDIO_COPY / UFFDIO_ZEROPAGE). No background streaming, no QEMU or
# daemon changes: a child materializes only the pages it touches.
#
#   Topology: gate9a's, reduced to two children — parent nydusd on
#   $OUT/store9b (recreated per run, branch main); QMP stop -> migrate
#   file: -> cont at the cooperative boundary (ttyS1 GO-line protocol);
#   `memsnap split` records the capture CAS-shaped; children = fresh
#   nydusd (own pack + read-only parent store) + fresh QEMU with the
#   identical machine config (incl. -kernel — machine-init pages are
#   clawed back by the serve's mincore pass, spec verified facts).
#   Per child: memsnap serve spawns QEMU, waits for the page-less load
#   (query-migrate completed), injects + clawbacks, writes a ready file
#   (B1); the gate then QMP conts (B2) and sends the GO line.
#   c1 runs gate9a's heavy path (G9_VERIFY_OK + 64 MiB marker sha256 +
#   workload + 32 MiB dirty); c2 runs the light path (GO_LIGHT: verify +
#   1 MiB marker-prefix sha256 + tiny workload).
#
#   Environment prerequisite (spec verified facts): the injected
#   USERFAULTFD_IOC_NEW needs /dev/userfaultfd access (or CAP_SYS_PTRACE
#   or vm.unprivileged_userfaultfd=1). The gate probes and aborts loud
#   with instructions.
#
#   Checks (GATE9B_PASS/GATE9B_FAIL each + summary):
#     1 parent_snapshot            as gate9a (capture completed, snapshot
#                                  non-empty, parent verify+workload)
#     2 uffd_prereq                probe outcome
#     3 children_start             B1: spawn -> ready <= 4000 ms per child
#     4 heavy_child_resume         B2 c1: cont -> G9_VERIFY_OK <= 5000 ms;
#                                  64 MiB marker sha256 == parent (16,384
#                                  pages through the fault path)
#     5 light_child_resume         B2 c2: cont -> G9B_LIGHT_OK <= 3000 ms
#     6 fork_fs_memory_consistency as gate6/gate9a (parent + c1 + c2)
#     7 transfer_economy           B3: bytes served to c2 <= 32 MiB (vs
#                                  ~170 MB full image); c1 >= 64 MiB
#                                  (marker flowed)
#     8 ram_economy                B4: c2 pc.ram VMA Rss <= 64 MiB; c1
#                                  >= 64 MiB and <= 256 MiB
#     9 isolation                  B5: c2 1 MiB marker-prefix sha256 ==
#                                  parent's pre-fork value after c1's
#                                  32 MiB dirty; mem.pack byte-identical;
#                                  memsnap join still succeeds
#    10 parent_unaffected          parent post-capture verify + marker +
#                                  workload
#    11 serve_failure_loud         kill -9 c2's serve -> c2's next cold
#                                  fault stalls the guest; no fabricated
#                                  content (no G9B_LATE_DONE)
#    12 leftover_processes         none after teardown
#
# Idempotent: store9b* and cache9b-* are recreated per run; gate9b-suffixed
# processes (and `memsnap serve` on this store) are swept at start; the
# EXIT trap kills everything this run started. Logs:
# $OUT/gate9b-guest-{parent,c1,c2}.log, $OUT/gate9b-nydusd-*.log,
# $OUT/gate9b-serve-c*.log, $OUT/gate9b-resume-c*.log,
# snapshot $OUT/parent9b.vmstate, page-less stream $OUT/light9b.vmstate.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
WORK=$OUT/workbench
KVER=$(uname -r)
STORE=$OUT/store9b
VMSTATE=$OUT/parent9b.vmstate
LIGHT=$OUT/light9b.vmstate
QMPY=$OUT/gate9b-qmp.py
G9_BOOTSTRAP=${G9_BOOTSTRAP:-$OUT/boot-workbench.rafs}
FORK_STR='FORK-BOUNDARY-G9-3f9c27d1'

log() { printf '\n=== %s\n' "$*" >&2; }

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
declare -a C_NY C_Q C_SRV TQ TV
cleanup() {
  for p in "${C_Q[@]:-}"; do kill_pid "$p"; done
  for p in "${C_SRV[@]:-}"; do kill_pid "$p"; done
  kill_pid "$P_Q"
  for p in "${C_NY[@]:-}"; do kill_pid "$p"; done
  kill_pid "$P_NY"
  P_NY=""; P_Q=""; C_NY=(); C_Q=(); C_SRV=()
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

# sweep leftovers from previous gate9b runs
pkill -f 'nydusd-gate9b-|vhost9b-|api9b-|qmp9b-|tty9b-' 2>/dev/null || true
pkill -f 'memsnap serve .*store9b' 2>/dev/null || true
sleep 0.5
pkill -9 -f 'nydusd-gate9b-|vhost9b-|api9b-|qmp9b-|tty9b-' 2>/dev/null || true
pkill -9 -f 'memsnap serve .*store9b' 2>/dev/null || true

rm -rf "$STORE" "$OUT"/store9b-child1 "$OUT"/store9b-child2 \
       "$OUT"/cache9b-parent "$OUT"/cache9b-c1 "$OUT"/cache9b-c2
rm -f "$OUT"/vhost9b-*.sock "$OUT"/api9b-*.sock "$OUT"/qmp9b-*.sock "$OUT"/tty9b-*.sock \
      "$OUT"/gate9b-guest-*.log "$OUT"/gate9b-nydusd-*.log \
      "$OUT"/gate9b-resume-*.log "$OUT"/gate9b-serve-*.log \
      "$OUT"/nydusd-gate9b-*.json "$OUT"/ready9b-* "$VMSTATE" "$LIGHT" \
      "$OUT"/regen9b-check.vmstate

# --- 2. pass/fail machinery ------------------------------------------------------
pass=0; fail=0; seen=""
CHECKS="parent_snapshot uffd_prereq children_start heavy_child_resume light_child_resume fork_fs_memory_consistency transfer_economy ram_economy isolation parent_unaffected serve_failure_loud leftover_processes"
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE9B_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE9B_FAIL $1${2:+ $2}"; }

CAPTURE_MS="?"; SNAP_BYTES="?"; SPLIT_MS="?"
B1_TXT="?,?"; B2_C1="?"; B2_C2="?"; SRV1_BYTES="?"; SRV2_BYTES="?"; RSS1="?"; RSS2="?"

summary() {
  echo
  echo "guest logs:  $OUT/gate9b-guest-{parent,c1,c2}.log"
  echo "nydusd logs: $OUT/gate9b-nydusd-{parent,c1,c2}.log"
  echo "serve logs:  $OUT/gate9b-serve-c{1,2}.log"
  echo "snapshot:    $VMSTATE (light: $LIGHT)"
  if [[ $fail = 0 && $pass -gt 0 ]]; then
    echo "GATE9B_PASS (12 checks; capture=${CAPTURE_MS}ms; split=${SPLIT_MS}ms; B1=${B1_TXT}ms; B2 c1=${B2_C1}ms c2=${B2_C2}ms; served c1=${SRV1_BYTES}B c2=${SRV2_BYTES}B; pc.ram-rss c1=${RSS1}B c2=${RSS2}B)"
    return 0
  fi
  echo "GATE9B_FAIL ($pass passed, $fail failed; capture=${CAPTURE_MS}ms; split=${SPLIT_MS}ms; B1=${B1_TXT}ms; B2 c1=${B2_C1}ms c2=${B2_C2}ms; served c1=${SRV1_BYTES}B c2=${SRV2_BYTES}B; pc.ram-rss c1=${RSS1}B c2=${RSS2}B)"
  return 1
}

abort_run() { # catastrophic phase failure: every unreported check fails
  echo "GATE9B_ABORT: $*" >&2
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
cat > "$QMPY" <<'PY'
import socket, json, sys, time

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

def handshake(f):
    read_msg(f)
    execute(f, 'qmp_capabilities')

def now_ms():
    return int(time.time() * 1000)

def send_go(tty_path, line):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(10)
    s.connect(tty_path)
    s.sendall(line.encode() + b'\n')
    s.close()

def cmd_capture(qsock, uri, tty, goline, timeout_s):
    s, f = connect_qmp(qsock)
    handshake(f)
    execute(f, 'stop')
    t0 = now_ms()
    print('STOP_T=%d' % t0)
    execute(f, 'migrate', {'uri': uri})
    deadline = time.time() + float(timeout_s)
    st = ''
    while time.time() < deadline:
        st = execute(f, 'query-migrate').get('status', '')
        if st in ('completed', 'failed', 'cancelled'):
            break
        time.sleep(0.05)
    print('MIGRATE_STATUS=%s' % st)
    print('END_T=%d' % now_ms())
    try:
        execute(f, 'cont')
    except Exception as e:
        print('CONT_ERROR=%s' % e)
    if st == 'completed':
        send_go(tty, goline)
        print('GO_SENT=1')
        return 0
    try:
        send_go(tty, goline)
    except Exception:
        pass
    return 1

def cmd_cont_go(qsock, tty, goline):
    s, f = connect_qmp(qsock)
    handshake(f)
    execute(f, 'cont')
    print('CONT_T=%d' % now_ms())
    send_go(tty, goline)
    print('GO_SENT=1')
    return 0

if __name__ == '__main__':
    try:
        if sys.argv[1] == 'capture':
            rc = cmd_capture(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5], sys.argv[6])
        elif sys.argv[1] == 'cont_go':
            rc = cmd_cont_go(sys.argv[2], sys.argv[3], sys.argv[4])
        else:
            sys.stderr.write('usage: qmp.py capture|cont_go ...\n')
            rc = 2
    except Exception as e:
        print('DRIVER_ERROR=%s' % e)
        rc = 1
    sys.exit(rc)
PY

# --- 4. guest initramfs (ONE image — parent and children run identical code) -------
rm -rf "$OUT/irfs9b"; mkdir -p "$OUT/irfs9b"
cat > "$OUT/irfs9b/init" <<'INIT'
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
mkdir -p $V/shared
tar -C $V/shared -xf /bench/bench.tar
EXPECT='FORK-BOUNDARY-G9-3f9c27d1'
echo "$EXPECT" > $V/F
exec 8< $V/F
# --- RAM fidelity marker: 64 MiB in guest RAM; the full sha proves the heavy
# child's fault path (16,384 served pages); the 1 MiB prefix sha is the light
# child's small-touch proof and the isolation oracle ---
head -c 67108864 /dev/urandom > /marker.bin
MARKER_SHA=$(sha256sum /marker.bin | cut -d' ' -f1)
PREFIX_SHA=$(head -c 1048576 /marker.bin | sha256sum | cut -d' ' -f1)
echo "G9_MARKER_SHA=$MARKER_SHA"
echo "G9B_PREFIX_SHA=$PREFIX_SHA"
sync
echo G9_BOUNDARY_READY

read GO < /dev/ttyS1
echo "G9B_GOT_LINE=[$GO]"
set -- $GO
MODE=$1
INST=${2:-x}

# --- post-resume verification (both paths) ---
got_fd=$(dd bs=4096 count=1 <&8 2>/dev/null | tr -d '\r\n')
got_new=$(cat $V/F 2>/dev/null | tr -d '\r\n')
if [ "$got_fd" = "$EXPECT" ] && [ "$got_new" = "$EXPECT" ]; then
  echo G9_VERIFY_OK
else
  echo "G9_VERIFY_FAIL fd8='$got_fd' fresh='$got_new' want='$EXPECT'"
fi

if [ "$MODE" = "GOL" ]; then
  # light path (GOL): touch only the marker's first 1 MiB + a tiny workload
  psha=$(head -c 1048576 /marker.bin | sha256sum | cut -d' ' -f1)
  if [ "$psha" = "$PREFIX_SHA" ]; then
    echo "G9B_LIGHT_OK sha=$psha"
  else
    echo "G9B_LIGHT_FAIL sha=$psha want=$PREFIX_SHA"
  fi
  i=1
  while [ $i -le 5 ]; do
    echo "lite-inst$INST-$i" > $V/lite-$i
    i=$((i+1))
  done
  echo G9_WORKLOAD_DONE
  read GO2 < /dev/ttyS1
  # released only in the serve-failure arm: touches brand-new pages
  head -c 4194304 /dev/urandom > /late.bin
  echo G9B_LATE_DONE
  exec /bin/sh
fi

# --- heavy path (parent + c1): full marker recompute + workload + dirty ---
sha_now=$(sha256sum /marker.bin | cut -d' ' -f1)
if [ "$sha_now" = "$MARKER_SHA" ]; then
  echo "G9_MARKER_OK sha=$sha_now"
else
  echo "G9_MARKER_FAIL sha=$sha_now want=$MARKER_SHA"
fi
i=1
while [ $i -le 40 ]; do
  echo "tick-inst$INST-$(date +%s)-$i" > $V/load-$i
  i=$((i+1))
done
echo G9_WORKLOAD_DONE
head -c 33554432 /dev/urandom > /dirty32m.bin
echo G9B_DIRTY_DONE
read GO2 < /dev/ttyS1
exec /bin/sh
INIT
mkdir -p "$OUT/irfs9b"/{bin,proc,sys,dev,mnt,bench,lib/modules}
cp "$(command -v busybox)" "$OUT/irfs9b/bin/busybox"
cp "$WORK/bench.tar" "$OUT/irfs9b/bench/"
( cd "$OUT/irfs9b/bin" && for f in $(./busybox --list); do
    [[ $f = busybox ]] && continue
    ln -sf busybox "$f"
  done )
ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
case "$ko" in
  *.zst) zstd -dq -c "$ko" > "$OUT/irfs9b/lib/modules/virtiofs.ko" ;;
  *.xz)  xz -dc "$ko" > "$OUT/irfs9b/lib/modules/virtiofs.ko" ;;
  *.gz)  gzip -dc "$ko" > "$OUT/irfs9b/lib/modules/virtiofs.ko" ;;
  *)     cp "$ko" "$OUT/irfs9b/lib/modules/virtiofs.ko" ;;
esac
chmod +x "$OUT/irfs9b/init"
( cd "$OUT/irfs9b" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs9b.cpio.gz" )

# --- 5. daemon + guest starters -----------------------------------------------------
LAST_DAEMON_PID=""
start_daemon() { # <tag> <store> [parent_store]; sets LAST_DAEMON_PID
  local tag=$1 store=$2 parent=${3:-}
  local nlog=$OUT/gate9b-nydusd-$tag.log
  local extra=""
  [[ -n $parent ]] && extra=',
    "parent_store": "'"$parent"'"'
  cat > "$OUT/nydusd-gate9b-$tag.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache9b-$tag" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0$extra
  }
}
JSON
  rm -f "$OUT/vhost9b-$tag.sock" "$OUT/api9b-$tag.sock"
  : > "$nlog"
  ( umask 077; exec "$nydusd" virtiofs --sock "$OUT/vhost9b-$tag.sock" --rlimit-nofile 0 \
      --apisock "$OUT/api9b-$tag.sock" --log-file "$nlog" \
      --config "$OUT/nydusd-gate9b-$tag.json" --bootstrap "$G9_BOOTSTRAP" ) &
  LAST_DAEMON_PID=$!
  for _ in $(seq 100); do [[ -S $OUT/vhost9b-$tag.sock && -S $OUT/api9b-$tag.sock ]] && break; sleep 0.1; done
  if [[ ! -S $OUT/vhost9b-$tag.sock || ! -S $OUT/api9b-$tag.sock ]]; then
    tail -20 "$nlog" >&2 || true
    abort_run "nydusd ($tag) never created its sockets; see $nlog"
  fi
}

# QEMU_BIN overrides the binary (Phase 12 Track A). Unset = PATH lookup,
# no behavior change.
QEMU_BIN=${QEMU_BIN:-qemu-system-x86_64}
QEMU_BASE=( -m 512 -smp 2 -display none -monitor none -no-reboot
  -enable-kvm -cpu host
  -object memory-backend-memfd,id=mem,size=512M,share=on
  -numa node,memdev=mem
  -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs
  -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs9b.cpio.gz"
  -append "console=ttyS0 rdinit=/init" )

boot_parent() {
  local glog=$OUT/gate9b-guest-parent.log
  "$QEMU_BIN" "${QEMU_BASE[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost9b-parent.sock" \
    -serial "file:$glog" \
    -serial "unix:$OUT/tty9b-parent.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp9b-parent.sock,server=on,wait=off" \
    > "$OUT/gate9b-qemu-parent.err" 2>&1 &
  P_Q=$!
  wait_grep "$glog" G9_BOUNDARY_READY 60 && return 0
  tail -30 "$glog" >&2 || true
  tail -20 "$OUT/gate9b-qemu-parent.err" >&2 || true
  return 1
}

# start a lazy child THROUGH memsnap serve (the serve is QEMU's parent, so
# it may ptrace it): the serve spawns QEMU with the page-less stream,
# injects the uffd registration, clawbacks, and drops a ready file.
start_lazy_child() { # <k>
  local k=$1
  local slog=$OUT/gate9b-serve-c$k.log
  : > "$slog"
  rm -f "$OUT/ready9b-c$k"
  TQ[$k]=$(now_ms)
  "$memsnap" serve mem "$MHASH" "$STORE" \
    --qmp "$OUT/qmp9b-c$k.sock" --ready "$OUT/ready9b-c$k" --stream "$LIGHT" -- \
    "$QEMU_BIN" "${QEMU_BASE[@]}" \
      -chardev socket,id=vfs,path="$OUT/vhost9b-c$k.sock" \
      -serial "file:$OUT/gate9b-guest-c$k.log" \
      -serial "unix:$OUT/tty9b-c$k.sock,server=on,wait=off" \
      -qmp "unix:$OUT/qmp9b-c$k.sock,server=on,wait=off" \
      -incoming defer -S \
    >> "$slog" 2>&1 &
  C_SRV[$k]=$!
  local t_ready=""
  for _ in $(seq 400); do
    [[ -f $OUT/ready9b-c$k ]] && { t_ready=$(now_ms); break; }
    kill -0 "${C_SRV[$k]}" 2>/dev/null || {
      cat "$slog" >&2
      abort_run "memsnap serve c$k died before ready; see $slog"
    }
    sleep 0.1
  done
  [[ -n $t_ready ]] || abort_run "c$k: no ready file after 40s (see $slog)"
  B1_MS=$((t_ready - TQ[$k]))
  C_Q[$k]=$(pgrep -P "${C_SRV[$k]}" | head -1)
  echo "G9B_CHILD_START c$k=${B1_MS}ms (spawn -> ready; qemu pid ${C_Q[$k]})"
  eval "B1_$k=\$B1_MS"
}

# pc_ram_rss <pid> -> bytes: Rss of the child's main-RAM memfd VMA(s)
# (named after the backend TYPE — /memfd:memory-backend-memfd — and
# identified by size, 512 MiB)
pc_ram_rss() {
  python3 - "$1" <<'PYEOF'
import sys
total = 0
cur = False
try:
    for line in open(f'/proc/{sys.argv[1]}/smaps'):
        head = line.split()[0]
        if '-' in head and all(c in '0123456789abcdef-' for c in head):
            a, b = head.split('-')
            cur = (int(b, 16) - int(a, 16) == 536870912) and 'memfd' in line
        elif line.startswith('Rss:') and cur:
            total += int(line.split()[1])
except FileNotFoundError:
    pass
print(total * 1024)
PYEOF
}

# served_bytes <k> -> last served-bytes counter from the serve log
served_bytes() {
  grep -oE 'bytes=[0-9]+' "$OUT/gate9b-serve-c$1.log" 2>/dev/null | tail -1 | cut -d= -f2 || true
}

# --- 6. parent boot -----------------------------------------------------------------
log "phase 1: parent daemon + guest to the cooperative boundary"
start_daemon parent "$STORE"; P_NY=$LAST_DAEMON_PID
boot_parent || abort_run "parent never reached G9_BOUNDARY_READY; $OUT/gate9b-guest-parent.log"

# --- uffd environment prerequisite (before any child is booted) ---------------------
log "phase 1: uffd prerequisite probe"
uffd_probe() {
  [[ -r /dev/userfaultfd && -w /dev/userfaultfd ]] || return 1
  python3 - <<'PYEOF'
import os, fcntl, sys
try:
    fd = os.open('/dev/userfaultfd', os.O_RDWR | os.O_CLOEXEC)
    uffd = fcntl.ioctl(fd, 0xAA00, 0)  # USERFAULTFD_IOC_NEW
    os.close(uffd)
    os.close(fd)
except OSError:
    sys.exit(1)
PYEOF
}
if uffd_probe; then
  ok uffd_prereq "(/dev/userfaultfd accessible — injected USERFAULTFD_IOC_NEW will succeed)"
else
  bad uffd_prereq "(/dev/userfaultfd not accessible; run: sudo chmod 0666 /dev/userfaultfd — or set vm.unprivileged_userfaultfd=1)"
  abort_run "uffd prerequisite missing"
fi

# --- capture ------------------------------------------------------------------------
log "phase 1: QMP stop -> migrate file: -> completed -> cont (+GO 0)"
cap_out=$(python3 "$QMPY" capture "$OUT/qmp9b-parent.sock" "file:$VMSTATE" "$OUT/tty9b-parent.sock" "GO 0" 120) || cap_rc=1
cap_rc=${cap_rc:-0}
echo "$cap_out" | sed 's/^/G9B_CAPTURE /'
MIG_ST=$(echo "$cap_out" | sed -n 's/^MIGRATE_STATUS=//p')
if [[ $cap_rc != 0 || $MIG_ST != completed ]]; then
  tail -30 "$OUT/gate9b-nydusd-parent.log" >&2 || true
  abort_run "parent migrate failed (rc=$cap_rc status=$MIG_ST)"
fi
CAPTURE_MS=$(( $(echo "$cap_out" | sed -n 's/^END_T=//p') - $(echo "$cap_out" | sed -n 's/^STOP_T=//p') ))
SNAP_BYTES=$(stat -c %s "$VMSTATE" 2>/dev/null || echo 0)
[[ $SNAP_BYTES -gt 0 ]] || abort_run "snapshot file $VMSTATE empty after completed migrate"
echo "G9B_CAPTURE_MS=$CAPTURE_MS"
echo "G9B_SNAPSHOT_BYTES=$SNAP_BYTES"

# --- split + page-less stream --------------------------------------------------------
mem_pack_sz() { stat -c %s "$STORE/mem.pack" 2>/dev/null || echo 0; }
t0=$(now_ms)
MHASH=$("$memsnap" split "$VMSTATE" "$STORE") || abort_run "memsnap split failed (rc=$?)"
SPLIT_MS=$(( $(now_ms) - t0 ))
MPACK_PRE=$(mem_pack_sz)
echo "G9B_SPLIT_MS=$SPLIT_MS"
echo "G9B_SPLIT_MANIFEST=$MHASH"
"$memsnap" join --light mem "$MHASH" "$STORE" "$LIGHT" || abort_run "memsnap join --light failed (rc=$?)"
LIGHT_BYTES=$(stat -c %s "$LIGHT" 2>/dev/null || echo 0)
echo "G9B_LIGHT_STREAM_BYTES=$LIGHT_BYTES (page-less; original=${SNAP_BYTES}B)"

wait_grep "$OUT/gate9b-guest-parent.log" G9_WORKLOAD_DONE 60 || abort_run "parent never finished its workload"

# --- 7. fork: two lazy children -------------------------------------------------------
log "phase 2: two child nydusd daemons (layered: own pack + read-only parent store)"
for k in 1 2; do
  start_daemon "c$k" "$OUT/store9b-child$k" "$STORE"
  C_NY[$k]=$LAST_DAEMON_PID
done

log "phase 2: child 1 (heavy) — spawn+inject, then cont+GO"
start_lazy_child 1
python3 "$QMPY" cont_go "$OUT/qmp9b-c1.sock" "$OUT/tty9b-c1.sock" "GO 1" \
  > "$OUT/gate9b-resume-c1.log" 2>&1 || {
  cat "$OUT/gate9b-resume-c1.log" >&2
  abort_run "cont_go c1 failed"
}
CONT_1=$(sed -n 's/^CONT_T=//p' "$OUT/gate9b-resume-c1.log" | tail -1)
wait_grep "$OUT/gate9b-guest-c1.log" G9_VERIFY_OK 30 || {
  tail -30 "$OUT/gate9b-guest-c1.log" >&2 || true
  echo "--- serve log" >&2; tail -10 "$OUT/gate9b-serve-c1.log" >&2 || true
  abort_run "c1 never printed G9_VERIFY_OK"
}
TV[1]=$(now_ms)
B2_C1=$(( ${TV[1]} - CONT_1 ))
echo "G9B_HEAVY_RESUME_MS c1=$B2_C1 (cont -> G9_VERIFY_OK)"
wait_grep "$OUT/gate9b-guest-c1.log" G9_MARKER_OK 60 || abort_run "c1 never recomputed the marker"
wait_grep "$OUT/gate9b-guest-c1.log" G9_WORKLOAD_DONE 60 || abort_run "c1 never finished its workload"
wait_grep "$OUT/gate9b-guest-c1.log" G9B_DIRTY_DONE 60 || abort_run "c1 never dirtied 32 MiB"

log "phase 2: child 2 (light) — spawn+inject, then cont+GO"
start_lazy_child 2
python3 "$QMPY" cont_go "$OUT/qmp9b-c2.sock" "$OUT/tty9b-c2.sock" "GOL 2" \
  > "$OUT/gate9b-resume-c2.log" 2>&1 || {
  cat "$OUT/gate9b-resume-c2.log" >&2
  abort_run "cont_go c2 failed"
}
CONT_2=$(sed -n 's/^CONT_T=//p' "$OUT/gate9b-resume-c2.log" | tail -1)
wait_grep "$OUT/gate9b-guest-c2.log" G9B_LIGHT_OK 30 || {
  tail -30 "$OUT/gate9b-guest-c2.log" >&2 || true
  echo "--- serve log" >&2; tail -10 "$OUT/gate9b-serve-c2.log" >&2 || true
  abort_run "c2 never printed G9B_LIGHT_OK"
}
TV[2]=$(now_ms)
B2_C2=$(( ${TV[2]} - CONT_2 ))
echo "G9B_LIGHT_RESUME_MS c2=$B2_C2 (cont -> G9B_LIGHT_OK)"
wait_grep "$OUT/gate9b-guest-c2.log" G9_WORKLOAD_DONE 60 || abort_run "c2 never finished its workload"

B1_TXT="${B1_1},${B1_2}"

# --- quiesce, then measure -----------------------------------------------------------
sleep 1   # let post-workload faults settle so counters/RSS are at quiesce

# --- check 1: parent_snapshot ---------------------------------------------------------
p_vfail=$(grep G9_VERIFY_FAIL "$OUT/gate9b-guest-parent.log" 2>/dev/null || true)
if [[ -z $p_vfail && $MIG_ST = completed && $SNAP_BYTES -gt 0 ]]; then
  ok parent_snapshot "(migrate completed in ${CAPTURE_MS}ms; snapshot ${SNAP_BYTES}B; parent cont'ed and verified)"
else
  bad parent_snapshot "(status=$MIG_ST snap=${SNAP_BYTES}B ${p_vfail:-parent markers missing})"
fi

# --- check 3: children_start (B1) -------------------------------------------------------
if [[ ${B1_1:-99999} -le 4000 && ${B1_2:-99999} -le 4000 ]]; then
  ok children_start "(B1: c1=${B1_1}ms c2=${B1_2}ms, each <= 4000ms spawn -> injected-ready)"
else
  bad children_start "(B1: c1=${B1_1}ms c2=${B1_2}ms > 4000ms budget)"
fi

# --- check 4: heavy_child_resume (B2 c1 + marker fidelity through the fault path) -------
p_sha=$(sed -n 's/^G9_MARKER_SHA=//p' "$OUT/gate9b-guest-parent.log" | head -1 | tr -d '\r')
c1_sha=$(grep 'G9_MARKER_OK sha=' "$OUT/gate9b-guest-c1.log" 2>/dev/null | head -1 | tr -d '\r')
c1_sha=${c1_sha#G9_MARKER_OK sha=}
b4_ok=1; b4_why=""
[[ ${B2_C1:-99999} -le 5000 ]] || { b4_ok=0; b4_why="B2 c1=${B2_C1}ms > 5000ms"; }
[[ -n $p_sha && $c1_sha = "$p_sha" ]] || { b4_ok=0; b4_why="$b4_why marker sha mismatch (parent=${p_sha:0:12}… c1=${c1_sha:0:12}…)"; }
grep -q G9_MARKER_FAIL "$OUT/gate9b-guest-c1.log" 2>/dev/null && { b4_ok=0; b4_why="$b4_why G9_MARKER_FAIL"; }
if [[ $b4_ok = 1 ]]; then
  ok heavy_child_resume "(B2: cont -> G9_VERIFY_OK ${B2_C1}ms <= 5000ms; c1's 64 MiB marker sha256 == parent's pre-fork ${p_sha:0:12}… — 16,384 pages served on demand through the injected uffd)"
else
  bad heavy_child_resume "($b4_why)"
fi

# --- check 5: light_child_resume (B2 c2) -------------------------------------------------
if [[ ${B2_C2:-99999} -le 3000 ]]; then
  ok light_child_resume "(B2: cont -> G9B_LIGHT_OK ${B2_C2}ms <= 3000ms)"
else
  bad light_child_resume "(B2: cont -> G9B_LIGHT_OK ${B2_C2}ms > 3000ms)"
fi

# --- check 6: fork_fs_memory_consistency ------------------------------------------------
cons_ok=1; cons_why=""
for t in parent c1 c2; do
  g=$OUT/gate9b-guest-$t.log
  grep -q G9_VERIFY_OK "$g" 2>/dev/null || { cons_ok=0; cons_why="$cons_why $t:no-VERIFY_OK"; }
  grep -q G9_VERIFY_FAIL "$g" 2>/dev/null && { cons_ok=0; cons_why="$cons_why $t:VERIFY_FAIL"; }
done
if [[ $cons_ok = 1 ]]; then
  ok fork_fs_memory_consistency "(parent + c1 + c2: held-fd == fresh-open == in-RAM \$EXPECT ('$FORK_STR') — FS layer unaffected by lazy RAM)"
else
  bad fork_fs_memory_consistency "($cons_why )"
fi

# --- check 7: transfer_economy (B3) ------------------------------------------------------
SRV1_BYTES=$(served_bytes 1); SRV1_BYTES=${SRV1_BYTES:-0}
SRV2_BYTES=$(served_bytes 2); SRV2_BYTES=${SRV2_BYTES:-0}
te_ok=1; te_why=""
[[ $SRV2_BYTES -le 33554432 && $SRV2_BYTES -gt 0 ]] || { te_ok=0; te_why="c2 served ${SRV2_BYTES}B (want 0 < x <= 32MiB)"; }
[[ $SRV1_BYTES -ge 64000000 && $SRV1_BYTES -le 314572800 ]] || { te_ok=0; te_why="$te_why c1 served ${SRV1_BYTES}B (want 64MiB <= x <= 300MiB)"; }
if [[ $te_ok = 1 ]]; then
  ok transfer_economy "(B3: c2 materialized ${SRV2_BYTES}B of the ~170 MB image (light touch, on demand only); c1 ${SRV1_BYTES}B >= the 64 MiB marker it provably read)"
else
  bad transfer_economy "($te_why)"
fi

# --- check 8: ram_economy (B4) ------------------------------------------------------------
RSS1=$(pc_ram_rss "${C_Q[1]}"); RSS2=$(pc_ram_rss "${C_Q[2]}")
re_ok=1; re_why=""
[[ $RSS2 -le 67108864 && $RSS2 -gt 0 ]] || { re_ok=0; re_why="c2 pc.ram Rss ${RSS2}B (want 0 < x <= 64MiB)"; }
[[ $RSS1 -ge 67108864 && $RSS1 -le 268435456 ]] || { re_ok=0; re_why="$re_why c1 pc.ram Rss ${RSS1}B (want 64MiB <= x <= 256MiB)"; }
if [[ $re_ok = 1 ]]; then
  ok ram_economy "(B4: c2's pc.ram holds ${RSS2}B (its touched set only — a full materialization is >= ~150 MB); c1 holds ${RSS1}B (marker + working set, never the full 512 MiB))"
else
  bad ram_economy "($re_why)"
fi

# --- check 9: isolation (B5) ----------------------------------------------------------------
p_psha=$(sed -n 's/^G9B_PREFIX_SHA=//p' "$OUT/gate9b-guest-parent.log" | head -1 | tr -d '\r')
c2_psha=$(grep 'G9B_LIGHT_OK sha=' "$OUT/gate9b-guest-c2.log" 2>/dev/null | head -1 | tr -d '\r')
c2_psha=${c2_psha#G9B_LIGHT_OK sha=}
iso_ok=1; iso_why=""
[[ -n $p_psha && $c2_psha = "$p_psha" ]] || { iso_ok=0; iso_why="c2 prefix sha mismatch (parent=${p_psha:0:12}… c2=${c2_psha:0:12}…) after c1's 32 MiB dirty"; }
MPACK_POST=$(mem_pack_sz)
[[ $MPACK_POST = "$MPACK_PRE" ]] || { iso_ok=0; iso_why="$iso_why mem.pack grew across serving ($MPACK_PRE -> $MPACK_POST)"; }
"$memsnap" join "$MHASH" "$STORE" "$OUT/regen9b-check.vmstate" 2>/dev/null || { iso_ok=0; iso_why="$iso_why memsnap join failed post-serve"; }
rm -f "$OUT/regen9b-check.vmstate"
if [[ $iso_ok = 1 ]]; then
  ok isolation "(B5: c1's 32 MiB dirty is private — c2's 1 MiB marker-prefix sha256 == parent's ${p_psha:0:12}…; store untouched by serving (mem.pack ${MPACK_PRE}B); manifest+chunks intact (join succeeds))"
else
  bad isolation "($iso_why)"
fi

# --- check 10: parent_unaffected --------------------------------------------------------------
pu_ok=1
grep -q G9_VERIFY_OK "$OUT/gate9b-guest-parent.log" 2>/dev/null || pu_ok=0
grep -q 'G9_MARKER_OK' "$OUT/gate9b-guest-parent.log" 2>/dev/null || pu_ok=0
grep -q G9_WORKLOAD_DONE "$OUT/gate9b-guest-parent.log" 2>/dev/null || pu_ok=0
if [[ $pu_ok = 1 ]]; then
  ok parent_unaffected "(parent verified, recomputed its marker, and finished its workload while children faulted pages from the same store)"
else
  bad parent_unaffected "(parent markers incomplete)"
fi

# --- check 11: serve_failure_loud -------------------------------------------------------------
log "phase 3: kill -9 c2's memsnap serve; c2's next cold fault must stall, never fabricate"
kill -9 "${C_SRV[2]}" 2>/dev/null || true
wait "${C_SRV[2]}" 2>/dev/null || true
C_SRV[2]=""
# release c2's GO2: its next brand-new-page touch must stall (serve is dead)
python3 - "$OUT/tty9b-c2.sock" <<'PYEOF' || true
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(10)
s.connect(sys.argv[1])
s.sendall(b'GO2 2\n')
s.close()
PYEOF
sleep 3
late=$(grep -c G9B_LATE_DONE "$OUT/gate9b-guest-c2.log" 2>/dev/null || true)
qemu_alive=0
[[ -n ${C_Q[2]:-} ]] && kill -0 "${C_Q[2]}" 2>/dev/null && qemu_alive=1
sf_ok=1; sf_why=""
[[ $late = 0 ]] || { sf_ok=0; sf_why="G9B_LATE_DONE printed with a dead serve (fabricated pages?!)"; }
[[ $qemu_alive = 1 ]] || { sf_ok=0; sf_why="$sf_why c2 QEMU died instead of stalling"; }
if [[ $sf_ok = 1 ]]; then
  ok serve_failure_loud "(serve kill -9 -> c2's next cold fault blocks its vCPU on the dead uffd queue — an operational stall, never fabricated page content)"
else
  bad serve_failure_loud "($sf_why)"
fi

# --- teardown + leftover verification -----------------------------------------------------------
log "stopping guests, daemons, and serve processes"
for k in 1 2; do
  kill_pid "${C_Q[$k]:-}"; C_Q[$k]=""
  kill_pid "${C_SRV[$k]:-}"; C_SRV[$k]=""
  kill_pid "${C_NY[$k]:-}"; C_NY[$k]=""
done
kill_pid "$P_Q"; P_Q=""
kill_pid "$P_NY"; P_NY=""
sleep 0.5
leftover=$(pgrep -af 'nydusd-gate9b-|vhost9b-|api9b-|qmp9b-|tty9b-|memsnap serve .*store9b' || true)
if [[ -n $leftover ]]; then
  echo "G9B_LEFTOVER processes after teardown:" >&2
  echo "$leftover" >&2
  pkill -9 -f 'nydusd-gate9b-|vhost9b-|api9b-|qmp9b-|tty9b-|memsnap serve .*store9b' 2>/dev/null || true
  bad leftover_processes "($leftover)"
else
  echo "G9B_LEFTOVER none"
  ok leftover_processes "(none)"
fi

summary
