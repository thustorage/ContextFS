#!/usr/bin/env bash
# spike-fc-pool-stall.sh — RED-capable repro loop for the Gate-12 warmup-9 flake
# (wip note B9): one FC pooled-skeleton checkout (T3F shape) restored but
# stalled pre-fs — guest echoed GO, never printed G9C_VERIFY_OK; serve idle in
# poll; guest vCPU 0 CPU; nydusd registered the mem-table then no lookups.
# Suspicion: a lost vring kick in the FC/vhost-user restore path (between the
# guest's kick and the backend's ring-enable / DEVICE_STATE LOAD), NOT the
# Phase-12 serve code.
#
# The loop replays gate12's T3F pooled checkout (scripts/gate12-fork-window.sh
# t3f section, extracted 1:1) against the STATIC fixtures gate12 left in
# /tmp/p0 (snapshot vmstate + parent store + blobs + rafs bootstrap + manifest,
# re-derived idempotently at startup). No parent VM, no docker fabric — the
# T3F checkout path touches neither. Nothing in /tmp/p0 is deleted; all
# outputs live under $RUN_DIR/<session>/.
#
# Usage:
#   scripts/spike/spike-fc-pool-stall.sh
#   ITER=200 JITTER=nydusd JITTER_MS=300 scripts/spike/spike-fc-pool-stall.sh
#
# Env knobs:
#   ITER=50             iterations; each = pre-spawn N_SLOTS + concurrent
#                       checkout (assign -> ok -> PUT /snapshot/load(resume)
#                       -> GO -> G9C_VERIFY_OK) + drain/respawn
#   N_SLOTS=4           pool slots per iteration (gate12 used 4)
#   STALL_BOUND_S=12    checkout->VERIFY_OK bound. Normal ~0.35 s
#                       (gate12 window budget B_T3F_CHECKOUT_MS=1000).
#   JITTER=none         timing-window widening. 'nydusd': SIGSTOP each slot's
#                       nydusd for JITTER_MS the instant its log shows
#                       "mem-table VMAs registered" — i.e. inside the natural
#                       ~0.4 ms SET_MEM_TABLE -> ... -> artificial-kick window.
#                       'serve': same trigger on the serve's "firecracker
#                       handshake" line (the uffd side of the same window).
#   JITTER_MS=300       stop duration for JITTER modes
#   STRACE=0            1 = wrap each slot's serve + nydusd in strace
#                       (strace-{serve,nydusd}-pK.log per iteration, preserved
#                       on RED): the uffd/vhost-user syscall traffic that
#                       decides "event queued but never read" vs "read but
#                       never answered". Slower; expect a shifted repro rate.
#   GRACE_S=3           after a stall verdict, keep watching this long to tell
#                       "lost forever" apart from "merely slow"
#   STOP_ON_RED=0       1 = stop the loop at the first RED iteration
#   KEEP_GREEN=0        1 = keep green iteration dirs too (disk)
#   MAX_RED_KEEP=10     cap on preserved RED iteration dirs
#   RUN_DIR=/tmp/flake-fc
#   P0=/tmp/p0          fixture root (d12f-snap.vmstate, d12f-store-parent,
#                       blobs, boot-workbench.rafs, d12f-snap.mem)
#   FC_BIN/NYDUSD_BIN/MEMSNAP_BIN/STORE_DUMP_BIN — binary overrides (pin a
#                       known-good build while target/debug is rebuilt)
#   MANIFEST=<hash>     skip re-derivation (default: re-derive from the
#                       fixtures via store_dump + memsnap split --firecracker,
#                       exactly as gate12 does — idempotent CAS writes)
#
# Verdicts:
#   SPIKE_RED iter=N slot=K why=...   per stall; logs preserved under
#                                     $RUN_DIR/<session>/red-iter-N/
#   SPIKE_GREEN_ALL / SPIKE_RED_SUMMARY at the end with tallies and the CSV.
set -u

P0=${P0:-/tmp/p0}
RUN_DIR=${RUN_DIR:-/tmp/flake-fc}
ITER=${ITER:-50}
N_SLOTS=${N_SLOTS:-4}
STALL_BOUND_S=${STALL_BOUND_S:-12}
JITTER=${JITTER:-none}
JITTER_MS=${JITTER_MS:-300}
GRACE_S=${GRACE_S:-3}
STOP_ON_RED=${STOP_ON_RED:-0}
KEEP_GREEN=${KEEP_GREEN:-0}
MAX_RED_KEEP=${MAX_RED_KEEP:-10}
STRACE=${STRACE:-0}

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
# binary overrides allow pinning known-good builds (e.g. while another agent
# rebuilds target/debug underneath a long spike session)
FC=${FC_BIN:-$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker}
NYDUSD=${NYDUSD_BIN:-$ROOT/target/debug/nydusd}
MEMSNAP=${MEMSNAP_BIN:-$ROOT/target/debug/memsnap}
STORE_DUMP=${STORE_DUMP_BIN:-$ROOT/target/debug/store_dump}

SNAP_VMSTATE=$P0/d12f-snap.vmstate
SNAP_MEM=$P0/d12f-snap.mem
STORE_PARENT=$P0/d12f-store-parent
BLOBS=$P0/blobs
BOOTSTRAP=$P0/boot-workbench.rafs

die() { echo "SPIKE_FATAL: $*" >&2; exit 2; }

# --- startup sanity -------------------------------------------------------------
for b in "$FC" "$NYDUSD" "$MEMSNAP" "$STORE_DUMP"; do [[ -x $b ]] || die "missing binary $b"; done
for f in "$SNAP_VMSTATE" "$SNAP_MEM" "$BOOTSTRAP"; do [[ -s $f ]] || die "missing fixture $f"; done
[[ -d $STORE_PARENT && -d $BLOBS ]] || die "missing fixture dirs under $P0"
[[ -w /dev/kvm && -r /dev/kvm ]] || die "/dev/kvm not accessible"
[[ $N_SLOTS -ge 1 && $N_SLOTS -le 16 ]] || die "N_SLOTS out of range"
case $JITTER in none|nydusd|serve) ;; *) die "unknown JITTER=$JITTER";; esac

mkdir -p "$RUN_DIR"
SESSION=$(date +%Y%m%d-%H%M%S)-$$
SES=$RUN_DIR/$SESSION
mkdir -p "$SES" || die "cannot create $SES"
if ! mkdir "$RUN_DIR/.lock" 2>/dev/null; then
  die "another spike session holds $RUN_DIR/.lock"
fi

now_ms() { date +%s%3N; }
JITTER_S=$(awk "BEGIN{printf \"%.3f\", $JITTER_MS/1000}")

PIDS=()
FCFDS=()
cleanup_all() {
  local p fd
  for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill -9 "$p" 2>/dev/null; done
  for fd in "${FCFDS[@]:-}"; do [[ -n $fd ]] && eval "exec $fd>&-" 2>/dev/null; done
  # match the computed session dir only: an inline VAR=$RUN_DIR/... on the
  # caller's own cmdline must never match this pkill (it killed wrappers)
  pkill -9 -f "$SES/" 2>/dev/null
  rmdir "$RUN_DIR/.lock" 2>/dev/null
}
trap cleanup_all EXIT INT TERM

# --- manifest (re-derive from the current fixtures, gate12's exact recipe) ------
if [[ -z ${MANIFEST:-} ]]; then
  T3F_ROOT=$("$STORE_DUMP" "$STORE_PARENT" --list | sed -n '1s/^branch=main root=//p')
  [[ -n $T3F_ROOT ]] || die "no fs root in $STORE_PARENT"
  echo "SPIKE: deriving manifest via memsnap split --firecracker (idempotent)"
  MANIFEST=$("$MEMSNAP" split --firecracker \
    --mem-file "$SNAP_MEM" --vmstate "$SNAP_VMSTATE" \
    --store "$STORE_PARENT" --fs-root "$T3F_ROOT") \
    || die "memsnap split --firecracker failed"
fi
echo "SPIKE: session=$SESSION manifest=$MANIFEST iter=$ITER slots=$N_SLOTS bound=${STALL_BOUND_S}s jitter=$JITTER/$JITTER_MS"

# --- helpers lifted from gate12's t3f section -----------------------------------
write_fc_cfg() { # <dest> <store> <cache>
  cat > "$1" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$BLOBS" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$3" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$2",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0,
    "parent_store": "$STORE_PARENT"
  }
}
JSON
}

wait_sock() { # <path> <tries>
  local i
  for i in $(seq "$2"); do [[ -S $1 ]] && return 0; sleep 0.1; done
  return 1
}

start_slot() { # <iter_dir> <k> — phase 1: serve + nydusd (see start_slot_fc)
  local d=$1 k=$2 slot=$1/p$2
  mkdir -p "$slot" "$d/store-p$k" "$d/cache-p$k"
  # serve, deferred manifest (gate12's ASSIGN shape)
  : > "$d/serve-p$k.log"
  if [[ $STRACE = 1 ]]; then
    strace -f -tt -yy -s 96 -o "$d/strace-serve-p$k.log" \
      -e trace=poll,ppoll,read,write,ioctl,recvmsg,sendmsg,accept,accept4,connect,close,dup,dup2,dup3 \
      "$MEMSNAP" serve --firecracker --assign-sock "$slot/assign.sock" \
      --store "$STORE_PARENT" --sock "$slot/serve.sock" \
      --backend-sock "$slot/serve-backend.sock" \
      < /dev/null > "$d/serve-p$k.log" 2>&1 &
  else
    "$MEMSNAP" serve --firecracker --assign-sock "$slot/assign.sock" \
      --store "$STORE_PARENT" --sock "$slot/serve.sock" \
      --backend-sock "$slot/serve-backend.sock" \
      < /dev/null > "$d/serve-p$k.log" 2>&1 &
  fi
  SRV_PID[$k]=$!; PIDS+=("${SRV_PID[$k]}")
  # nydusd with cooperative uffd registration (AGENTVFS_MEMSERVE_SOCK)
  write_fc_cfg "$d/nydusd-p$k.json" "$d/store-p$k" "$d/cache-p$k"
  rm -f "$slot/vhost.sock" "$d/api-ny-p$k.sock"; : > "$d/nydusd-p$k.log"
  if [[ $STRACE = 1 ]]; then
    AGENTVFS_MEMSERVE_SOCK="$slot/serve-backend.sock" \
      strace -f -tt -yy -s 96 -o "$d/strace-nydusd-p$k.log" \
      -e trace=poll,ppoll,epoll_wait,epoll_pwait,read,write,ioctl,recvmsg,sendmsg,accept,accept4,connect,close,dup,dup2,dup3,mmap,munmap,madvise \
      "$NYDUSD" virtiofs --sock "$slot/vhost.sock" --rlimit-nofile 0 \
      --apisock "$d/api-ny-p$k.sock" --log-file "$d/nydusd-p$k.log" \
      --config "$d/nydusd-p$k.json" --bootstrap "$BOOTSTRAP" \
      < /dev/null > /dev/null 2> "$d/nydusd-p$k.err" &
  else
    AGENTVFS_MEMSERVE_SOCK="$slot/serve-backend.sock" \
      "$NYDUSD" virtiofs --sock "$slot/vhost.sock" --rlimit-nofile 0 \
      --apisock "$d/api-ny-p$k.sock" --log-file "$d/nydusd-p$k.log" \
      --config "$d/nydusd-p$k.json" --bootstrap "$BOOTSTRAP" \
      < /dev/null > /dev/null 2> "$d/nydusd-p$k.err" &
  fi
  NY_PID[$k]=$!; PIDS+=("${NY_PID[$k]}")
  wait_sock "$slot/assign.sock" 100 && wait_sock "$slot/serve.sock" 100 \
    && wait_sock "$slot/serve-backend.sock" 100 && wait_sock "$slot/vhost.sock" 100
}

start_slot_fc() { # <iter_dir> <k> — phase 2: fifo + firecracker.
  # Split from phase 1 so the serve/nydusd children never inherit the fifo
  # fds (bash dynamic fds are not CLOEXEC — the leak confused fd audits).
  local d=$1 k=$2 slot=$1/p$2
  rm -f "$slot/fc-api.sock" "$slot/fifo"; mkfifo "$slot/fifo"
  : > "$d/guest-p$k.log" "$d/fc-p$k.err"
  exec {fcfd}<>"$slot/fifo"
  FCFDS+=("$fcfd")
  ( cd "$slot" && exec "$FC" --api-sock "$slot/fc-api.sock" --id "flk9-$$-p$k" ) \
    <&"$fcfd" > "$d/guest-p$k.log" 2> "$d/fc-p$k.err" &
  FC_PID[$k]=$!; PIDS+=("${FC_PID[$k]}")
  wait_sock "$slot/fc-api.sock" 100
}

fc_call() { # <sock> <method> <path> [body]
  local sock=$1 method=$2 path=$3 body=${4:-} out
  local args=( -sS --max-time 30 --unix-socket "$sock" -X "$method"
               -H 'Content-Type: application/json' )
  [[ -n $body ]] && args+=( --data-raw "$body" )
  out=$(curl "${args[@]}" -w $'\n%{http_code}' "http://localhost$path" 2>&1) || out=$'\n000'
  FC_CODE=${out##*$'\n'}
  FC_BODY=${out%$'\n'*}
}

checkout() { # <iter_dir> <k>  — gate12's fc_checkout, verbatim shape
  local d=$1 k=$2 slot=$1/p$2
  python3 - "$slot/assign.sock" "{\"manifest\":\"$MANIFEST\"}" \
    > "$d/assign-p$k.out" 2>&1 <<'PYEOF'
import socket, sys, time
path, line = sys.argv[1], sys.argv[2]
t0 = int(time.time() * 1000)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(30)
s.connect(path)
s.sendall(line.encode() + b'\n')
f = s.makefile('rb')
reply = f.readline().decode().strip()
t_ok = int(time.time() * 1000)
print('ASSIGN_T0=%d' % t0)
print('OK_T=%d' % t_ok)
print('REPLY=%s' % reply)
PYEOF
  grep -q '"ok":true' "$d/assign-p$k.out" || { echo "LOAD_CODE=assign-failed" >> "$d/assign-p$k.out"; return 1; }
  fc_call "$slot/fc-api.sock" PUT /snapshot/load "{
    \"snapshot_path\": \"$SNAP_VMSTATE\",
    \"mem_backend\": { \"backend_path\": \"$slot/serve.sock\", \"backend_type\": \"Uffd\" },
    \"resume_vm\": true
  }"
  echo "LOAD_CODE=$FC_CODE" >> "$d/assign-p$k.out"
  echo "LOAD_T=$(now_ms)" >> "$d/assign-p$k.out"
  [[ $FC_CODE = 2* ]] || return 1
  echo "GO $k" > "$slot/fifo"
  echo "GO_T=$(now_ms)" >> "$d/assign-p$k.out"
  return 0
}

jitter_watch() { # <iter_dir> <k> — widen the intra-handshake window (see header)
  local d=$1 k=$2 pid trigger i
  if [[ $JITTER = nydusd ]]; then pid=${NY_PID[$k]}; trigger='mem-table VMAs registered'
  else pid=${SRV_PID[$k]}; trigger='firecracker handshake'; fi
  for i in $(seq 600); do   # up to ~3 s
    if grep -q "$trigger" "$d/nydusd-p$k.log" "$d/serve-p$k.log" 2>/dev/null; then
      if kill -STOP "$pid" 2>/dev/null; then
        sleep "$JITTER_S"; kill -CONT "$pid" 2>/dev/null
        echo "k=$k pid=$pid stopped=${JITTER_MS}ms at=$(now_ms)" >> "$d/jitter.log"
      fi
      return 0
    fi
    grep -q G9C_VERIFY_OK "$d/guest-p$k.log" 2>/dev/null && return 0
    kill -0 "$pid" 2>/dev/null || return 0
    sleep 0.005
  done
}

vcpu_dump() { # <fc_pid> <dest>
  local pid=$1 t
  {
    echo "== ps -L =="; ps -L -p "$pid" -o pid,tid,comm,state,time,wchan:32 2>&1
    for t in /proc/"$pid"/task/*; do
      [[ -r $t/wchan ]] && echo "thread $(basename "$t") comm=$(cat "$t/comm" 2>/dev/null) wchan=$(cat "$t/wchan" 2>/dev/null) state=$(awk '{print $3}' "$t/stat" 2>/dev/null) utime+stime=$(awk '{print $14+$15}' "$t/stat" 2>/dev/null)"
    done
  } > "$2" 2>&1
}

# --- main loop -------------------------------------------------------------------
CSV=$SES/spikes.csv
echo "iter,slot,assign_ok_ms,load_ms,go_ms,verify_ms,result,jitter" > "$CSV"
GREEN=0; RED=0; SETUP_FAIL=0; RED_KEPT=0
declare -a SRV_PID NY_PID FC_PID

for it in $(seq 1 "$ITER"); do
  ITER_DIR=$SES/iter-$(printf %03d "$it")
  mkdir -p "$ITER_DIR"
  SRV_PID=(); NY_PID=(); FC_PID=()
  setup_ok=1
  for k in $(seq 1 "$N_SLOTS"); do
    start_slot "$ITER_DIR" "$k" || { setup_ok=0; break; }
  done
  if [[ $setup_ok = 1 ]]; then
    for k in $(seq 1 "$N_SLOTS"); do
      start_slot_fc "$ITER_DIR" "$k" || { setup_ok=0; break; }
    done
  fi
  if [[ $setup_ok != 1 ]]; then
    SETUP_FAIL=$((SETUP_FAIL+1))
    echo "SPIKE_SETUP_FAIL iter=$it (sockets never appeared; logs in $ITER_DIR)" | tee -a "$SES/summary.log"
  else
    if [[ $JITTER != none ]]; then
      for k in $(seq 1 "$N_SLOTS"); do jitter_watch "$ITER_DIR" "$k" & PIDS+=("$!"); done
    fi
    cpids=(); co_rc=0
    for k in $(seq 1 "$N_SLOTS"); do checkout "$ITER_DIR" "$k" & cpids+=("$!"); done
    for p in "${cpids[@]}"; do wait "$p" || co_rc=1; done

    # bounded verify wait: per-slot deadline = its ASSIGN_T0 + STALL_BOUND_S
    deadline=$(( $(now_ms) + STALL_BOUND_S * 1000 ))
    while :; do
      alldone=1
      for k in $(seq 1 "$N_SLOTS"); do
        [[ -e $ITER_DIR/tv-$k ]] && continue
        if grep -q G9C_VERIFY_OK "$ITER_DIR/guest-p$k.log" 2>/dev/null; then
          now_ms > "$ITER_DIR/tv-$k"
        elif grep -q G9C_VERIFY_FAIL "$ITER_DIR/guest-p$k.log" 2>/dev/null; then
          echo -1 > "$ITER_DIR/tv-$k"
        else
          alldone=0
        fi
      done
      [[ $alldone = 1 ]] && break
      [[ $(now_ms) -ge $deadline ]] && break
      sleep 0.02
    done

    # classify
    iter_red=0
    for k in $(seq 1 "$N_SLOTS"); do
      a0=$(sed -n 's/^ASSIGN_T0=//p' "$ITER_DIR/assign-p$k.out" 2>/dev/null)
      okt=$(sed -n 's/^OK_T=//p' "$ITER_DIR/assign-p$k.out" 2>/dev/null)
      lt=$(sed -n 's/^LOAD_T=//p' "$ITER_DIR/assign-p$k.out" 2>/dev/null)
      gt=$(sed -n 's/^GO_T=//p' "$ITER_DIR/assign-p$k.out" 2>/dev/null)
      tv=""; [[ -e $ITER_DIR/tv-$k ]] && tv=$(cat "$ITER_DIR/tv-$k")
      res=green
      [[ -z $tv ]] && res=STALL
      [[ $tv = -1 ]] && res=VERIFY_FAIL
      [[ $co_rc != 0 && -z $lt ]] && res=ASSIGN_LOAD_FAIL
      [[ $res != green ]] && iter_red=1
      echo "$it,$k,$(( ${okt:-0} - ${a0:-0} )),$(( ${lt:-0} - ${okt:-0} )),$(( ${gt:-0} - ${lt:-0} )),${tv:+$(( tv - ${a0:-0} ))},$res,$JITTER" >> "$CSV"
    done

    if [[ $iter_red = 1 ]]; then
      RED=$((RED+1))
      # grace: lost-kick stalls never recover; a slow one would
      sleep "$GRACE_S"
      late=""
      for k in $(seq 1 "$N_SLOTS"); do
        [[ ! -e $ITER_DIR/tv-$k ]] && grep -q G9C_VERIFY_OK "$ITER_DIR/guest-p$k.log" 2>/dev/null && late="$late p$k-late"
      done
      if [[ $RED_KEPT -lt $MAX_RED_KEEP ]]; then
        RED_KEPT=$((RED_KEPT+1))
        red=$SES/red-iter-$(printf %03d "$it")
        mkdir -p "$red"
        cp "$ITER_DIR"/guest-p*.log "$ITER_DIR"/fc-p*.err "$ITER_DIR"/serve-p*.log \
           "$ITER_DIR"/nydusd-p*.log "$ITER_DIR"/nydusd-p*.err "$ITER_DIR"/nydusd-p*.json \
           "$ITER_DIR"/assign-p*.out "$ITER_DIR"/jitter.log "$ITER_DIR"/strace-*.log "$red"/ 2>/dev/null
        for k in $(seq 1 "$N_SLOTS"); do
          [[ -n ${FC_PID[$k]:-} ]] && vcpu_dump "${FC_PID[$k]}" "$red/vcpu-p$k.txt"
          [[ -n ${NY_PID[$k]:-} ]] && vcpu_dump "${NY_PID[$k]}" "$red/nythreads-p$k.txt"
          [[ -n ${SRV_PID[$k]:-} ]] && vcpu_dump "${SRV_PID[$k]}" "$red/srvthreads-p$k.txt"
          fc_call "$ITER_DIR/p$k/fc-api.sock" GET /vm
          echo "HTTP $FC_CODE $FC_BODY" > "$red/vmstate-p$k.txt" 2>&1
        done
        {
          echo "RED iter=$it at $(date -Is); late-recovery:$([ -n "$late" ] && echo "$late" || echo none)"
          for k in $(seq 1 "$N_SLOTS"); do
            g=$ITER_DIR/guest-p$k.log
            echo "--- p$k: kick=$(grep -c 'Artificially kick devices' "$g" 2>/dev/null) notify=$(grep -c 'notifying queues' "$g" 2>/dev/null) resume=$(grep -c 'VcpuEvent::Resume' "$g" 2>/dev/null) go_echo=$(grep -c "^GO $k" "$g" 2>/dev/null) verify=$(grep -c G9C_VERIFY_OK "$g" 2>/dev/null)"
            echo "    nydusd: memreg=$(grep -c 'mem-table VMAs registered' "$ITER_DIR/nydusd-p$k.log" 2>/dev/null) lookups=$(grep -ci 'lookup' "$ITER_DIR/nydusd-p$k.log" 2>/dev/null)"
            echo "    serve: $(tr '\n' '|' < "$ITER_DIR/serve-p$k.log" 2>/dev/null)"
            echo "    assign: $(tr '\n' ' ' < "$ITER_DIR/assign-p$k.out" 2>/dev/null)"
          done
        } > "$red/RED-SUMMARY.txt"
        echo "SPIKE_RED iter=$it slots_stalled=$(for k in $(seq 1 "$N_SLOTS"); do [[ ! -e $ITER_DIR/tv-$k || $(cat "$ITER_DIR/tv-$k") = -1 ]] && printf "p%s " "$k"; done) late='$late' evidence=$red" | tee -a "$SES/summary.log"
      else
        echo "SPIKE_RED iter=$it (evidence cap reached, dir not kept)$late" | tee -a "$SES/summary.log"
      fi
      [[ $STOP_ON_RED = 1 ]] && { echo "SPIKE: STOP_ON_RED, leaving processes up under $ITER_DIR"; trap - EXIT INT TERM; exit 1; }
    else
      GREEN=$((GREEN+1))
    fi
  fi

  # drain (B8: nydusd exits when its vhost session drops; kill anyway)
  for p in "${SRV_PID[@]:-}" "${NY_PID[@]:-}" "${FC_PID[@]:-}"; do
    [[ -n $p ]] && kill "$p" 2>/dev/null
  done
  sleep 0.3
  for p in "${SRV_PID[@]:-}" "${NY_PID[@]:-}" "${FC_PID[@]:-}"; do
    [[ -n $p ]] && kill -9 "$p" 2>/dev/null
  done
  if [[ $KEEP_GREEN != 1 && $iter_red != 1 ]]; then rm -rf "$ITER_DIR"; fi
  [[ $(( it % 10 )) = 0 ]] && echo "SPIKE_PROGRESS iter=$it green=$GREEN red=$RED setup_fail=$SETUP_FAIL"
done

echo "SPIKE_DONE session=$SESSION iter=$ITER green=$GREEN red=$RED setup_fail=$SETUP_FAIL csv=$CSV" | tee -a "$SES/summary.log"
if [[ $RED = 0 && $SETUP_FAIL = 0 ]]; then
  echo "SPIKE_GREEN_ALL ($ITER clean iterations, no stall)"
  exit 0
else
  echo "SPIKE_RED_SUMMARY (red=$RED/$ITER; see $SES/red-iter-*/RED-SUMMARY.txt)"
  exit 1
fi
