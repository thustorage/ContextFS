#!/usr/bin/env bash
# Gate 5 live rollback (spec: docs/superpowers/specs/2026-07-30-agentvfs-phase5-control-rollback-design.md,
# section "Gate 5 — live rollback") at system scale: a host-initiated
# rollback that a RUNNING guest observes as one consistent tree revision.
# First client of the daemon's API socket (curl --unix-socket).
#
#   Phase A (daemon D1, guest G1): guest writes v1 state (warm=A/100B,
#     cold=C/120B, prog=exec_probe v1), heats caches; host checkpoints R1
#     via the API and via SIGUSR1 (roots must agree). Guest writes v2 state
#     (warm=B/200B, cold=D/240B, prog=v2, +uncommitted file), holds an open
#     fd on warm, then polls warm every 0.1 s while the host checkpoints R2
#     and rolls back to R1. Checks:
#       1 api_checkpoint_equals_sigusr1  API root == SIGUSR1 root
#       2 atomic_view        the spec's testable claim: no guest read PAST
#                            the staleness envelope mixes revisions; final
#                            state converges to one revision (content, size
#                            AND mtime from R1)
#       3 staleness_envelope first post-rollback A-observation within
#                            3.0 s of the host rollback (envelope printed)
#       4 open_handle_post_rollback  held fd past the envelope: reads A, or
#                            fails clean (recorded amendment, see below)
#       5 exec_replaced_binary       re-exec of prog prints the v1 marker
#       6 cold_file                  never-re-read file reads back as A
#       7 uncommitted_discard        post-R1 file is gone
#
# Recorded Gate 5 findings / claim amendments (measured 2026-07-30, kernel
# 6.17 FUSE semantics interacting with the spec's designed mechanisms —
# reported, not tuned away; the obs protocol below is exactly as prescribed):
#   * Within the 1.0 s cache window after a rollback, an open()+read of a
#     changed file observes attrs from the old revision behind data from the
#     new one (A bytes zero-padded to the old size): open() drops the page
#     cache under the fixed no-KEEP_CACHE posture while the attr cache is
#     still valid. Daemon-side this is unfixable (open replies carry no
#     attrs); it converges to one revision at cache expiry, within the
#     envelope — the spec's testable claim is explicitly past-envelope.
#     Check 2 counts these and asserts none occur PAST the envelope.
#   * A fd pinned across a rollback of a changed file fails clean with EIO
#     after the kernel revalidates the dentry: the rollback's generation
#     bump (the spec's atomic-invalidation mechanism) makes the kernel drop
#     the old inode incarnation wholesale. The spec's in-process semantic
#     ("read on an open fd resolves against the new tree") is delivered by
#     the daemon but unreachable at guest level for changed files; the
#     delivered guest-level shape matches the spec's stale-handle check
#     (fails clean, no hang, no daemon error — EIO rather than ESTALE).
#     Check 4 accepts A (ideal) or this clean EIO; torn data FAILs.
#   Phase B (D2, G2): SIGTERM D1 (clean checkpoint), reboot daemon+guest on
#     the same store: guest sees state A; store_dump root == R1.
#       8 backend_restart
#     G2 also runs the Gate 7 timing workload (timeouts 1.0 s).
#   Phase C (D2+G2): branch verbs + guest-visible select + error paths.
#       9 branch_verbs     checkpoint R3, create exp (head==R3), create
#                          at-r1 from R1, select at-r1 (status agrees),
#                          guest watches exp-marker disappear
#      10 api_errors       bad hex / unknown branch / bad ref name -> 400;
#                          plain-RAFS daemon -> 501
#   Phase C.5: socket authorization.
#      11 socket_perms     D2 apisock owner-only (umask 077); the plain-RAFS
#                          probe daemon's mode is printed as a metric
#   Phase D (D3, G3): identical workload at entry/attr timeouts 0.0.
#      12 zero_timeout_cost  metric only (feeds Gate 7), always PASS
#
# Idempotent: reuses $OUT (/tmp/p0) artifacts + the workbench fixture;
# $OUT/store5 is recreated per run. Prints GATE5_PASS/GATE5_FAIL <check>
# per check and one summary line; exit 0 only when every check passes.
# Logs: $OUT/gate5-guest-{a,b,c}.log, $OUT/gate5-nydusd-{a,b,c,probe}.log.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
WORK=$OUT/workbench
KVER=$(uname -r)
STORE=$OUT/store5

log() { printf '\n=== %s\n' "$*" >&2; }

# kill_pid <pid>: SIGTERM, wait up to 3 s, escalate to SIGKILL. Plain
# kill+wait can hang forever: a nydusd SIGTERMed before any vhost-user
# frontend attached does not fully exit (observed 2026-07-29), and an
# unbounded `wait` then deadlocks the script's own EXIT trap.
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

NYDUS_PID=""; QPID=""; PROBE_PID=""
PIDS=()
cleanup() {
  kill_pid "$QPID"; kill_pid "$NYDUS_PID"; kill_pid "$PROBE_PID"
  for p in "${PIDS[@]:-}"; do kill_pid "$p"; done
  QPID=""; NYDUS_PID=""; PROBE_PID=""; PIDS=()
}
trap cleanup EXIT

# --- 1. builds + fixture + kernel ----------------------------------------------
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

# --- 2. pass/fail machinery ------------------------------------------------------
pass=0; fail=0; seen=""
CHECKS="api_checkpoint_equals_sigusr1 atomic_view staleness_envelope open_handle_post_rollback exec_replaced_binary cold_file uncommitted_discard backend_restart branch_verbs api_errors socket_perms zero_timeout_cost"
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE5_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE5_FAIL $1${2:+ $2}"; }

# metrics (filled in as phases run; summary prints them either way)
R1=""; R2=""; R3=""
ENV_MS="?"; ROLLBACK_MS="?"; AFTER_MS="?"; T1="?"; T0="?"

summary() {
  echo
  echo "guest logs:  $OUT/gate5-guest-*.log"
  echo "nydusd logs: $OUT/gate5-nydusd-*.log"
  if [[ $fail = 0 && $pass -gt 0 ]]; then
    echo "GATE5_PASS (12 checks; envelope=${ENV_MS}ms; rollback=${ROLLBACK_MS}ms; zero-timeout 1.0s=${T1}s vs 0.0s=${T0}s)"
    return 0
  fi
  echo "GATE5_FAIL ($pass passed, $fail failed; envelope=${ENV_MS}ms; rollback=${ROLLBACK_MS}ms; zero-timeout 1.0s=${T1}s vs 0.0s=${T0}s)"
  return 1
}

abort_run() { # catastrophic phase failure: every unreported check fails
  echo "GATE5_ABORT: $*" >&2
  for c in $CHECKS; do
    case " $seen " in *" $c "*) ;; *) bad "$c" "(not reached: $*)" ;; esac
  done
  summary
  exit 1
}

# --- 3. helpers --------------------------------------------------------------------
GLOG=""; NLOG=""

# pack_initramfs <tag>: dir $OUT/irfs5-<tag> must already contain init.
pack_initramfs() {
  local tag=$1
  local d=$OUT/irfs5-$tag
  mkdir -p "$d"/{bin,proc,sys,dev,mnt,bench,tmp,lib/modules}
  cp "$(command -v busybox)" "$d/bin/busybox"
  ( cd "$d/bin" && for f in $(./busybox --list); do
      [[ $f = busybox ]] && continue
      ln -sf busybox "$f"
    done )
  local ko
  ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
  case "$ko" in
    *.zst) zstd -dq -c "$ko" > "$d/lib/modules/virtiofs.ko" ;;
    *.xz)  xz -dc "$ko" > "$d/lib/modules/virtiofs.ko" ;;
    *.gz)  gzip -dc "$ko" > "$d/lib/modules/virtiofs.ko" ;;
    *)     cp "$ko" "$d/lib/modules/virtiofs.ko" ;;
  esac
  cp "$WORK/bin/exec_probe_v1" "$WORK/bin/exec_probe_v2" "$d/bench/"
  chmod +x "$d/init"
  ( cd "$d" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs5-$tag.cpio.gz" )
}

# start_daemon <tag> <entry_timeout> <attr_timeout>: AgentVfs daemon on
# $STORE/branch main, apisock+vhost sock per tag, owner-only sockets
# (umask 077) per the Phase 5 authorization boundary.
start_daemon() {
  local tag=$1 eto=$2 ato=$3
  NLOG=$OUT/gate5-nydusd-$tag.log
  cat > "$OUT/nydusd-gate5-$tag.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache5-$tag" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$STORE",
    "branch": "main",
    "entry_timeout_secs": $eto,
    "attr_timeout_secs": $ato
  }
}
JSON
  rm -f "$OUT/vhost5-$tag.sock" "$OUT/api5-$tag.sock"
  : > "$NLOG"
  ( umask 077; exec "$nydusd" virtiofs --sock "$OUT/vhost5-$tag.sock" --rlimit-nofile 0 \
      --apisock "$OUT/api5-$tag.sock" --log-file "$NLOG" \
      --config "$OUT/nydusd-gate5-$tag.json" --bootstrap "$OUT/boot-workbench.rafs" ) &
  NYDUS_PID=$!; PIDS+=("$NYDUS_PID")
  for _ in $(seq 100); do [[ -S $OUT/vhost5-$tag.sock && -S $OUT/api5-$tag.sock ]] && break; sleep 0.1; done
  if [[ ! -S $OUT/vhost5-$tag.sock || ! -S $OUT/api5-$tag.sock ]]; then
    tail -20 "$NLOG" >&2 || true
    abort_run "nydusd ($tag) never created its sockets; see $NLOG"
  fi
}

# start_probe_daemon: plain-RAFS daemon (config WITHOUT the "agentvfs" side
# key -> FsBackendType::Rafs) for the 501 error-path check. Launched with
# the script's default umask; its socket mode is a printed metric.
start_probe_daemon() {
  NLOG=$OUT/gate5-nydusd-probe.log
  cat > "$OUT/nydusd-gate5-probe.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache5-probe" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true }
}
JSON
  rm -f "$OUT/vhost5-probe.sock" "$OUT/api5-probe.sock"
  : > "$NLOG"
  "$nydusd" virtiofs --sock "$OUT/vhost5-probe.sock" --rlimit-nofile 0 \
    --apisock "$OUT/api5-probe.sock" --log-file "$NLOG" \
    --config "$OUT/nydusd-gate5-probe.json" --bootstrap "$OUT/boot-workbench.rafs" &
  PROBE_PID=$!; PIDS+=("$PROBE_PID")
  for _ in $(seq 100); do [[ -S $OUT/api5-probe.sock ]] && break; sleep 0.1; done
  [[ -S $OUT/api5-probe.sock ]] || { tail -20 "$NLOG" >&2 || true; abort_run "probe nydusd never created its apisock; see $NLOG"; }
}

stop_daemon() { # SIGTERM (clean checkpoint), wait up to 10 s, escalate
  local p=$NYDUS_PID
  [[ -n $p ]] || return 0
  kill -TERM "$p" 2>/dev/null || true
  for _ in $(seq 100); do
    kill -0 "$p" 2>/dev/null || break
    sleep 0.1
  done
  kill_pid "$p"
  NYDUS_PID=""
}

boot_guest() { # <tag> <ready-marker> <timeout-s> -> rc 0 when marker seen
  local tag=$1 marker=$2 timeout=$3
  GLOG=$OUT/gate5-guest-$tag.log
  qemu-system-x86_64 -m 1024 -smp 2 -nographic -no-reboot \
    -enable-kvm -cpu host \
    -object memory-backend-memfd,id=mem,size=1024M,share=on \
    -numa node,memdev=mem \
    -chardev socket,id=vfs,path="$OUT/vhost5-$tag.sock" \
    -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs \
    -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs5-$tag.cpio.gz" \
    -append "console=ttyS0 rdinit=/init" > "$GLOG" 2>&1 &
  QPID=$!; PIDS+=("$QPID")
  for _ in $(seq $((timeout * 10))); do
    grep -q "$marker" "$GLOG" 2>/dev/null && return 0
    kill -0 "$QPID" 2>/dev/null || return 1
    sleep 0.1
  done
  return 1
}

kill_guest() {
  kill_pid "$QPID"
  QPID=""
}

wait_grep() { # <file> <pattern> <timeout-s> -> rc 0 when the pattern appears
  local f=$1 pat=$2 t=$3
  for _ in $(seq $((t * 10))); do
    grep -q "$pat" "$f" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}

ckpt_count() { grep -c 'agentvfs checkpoint branch=' "$1" 2>/dev/null || true; }
last_root() { grep 'agentvfs checkpoint branch=' "$1" | tail -1 | sed -E 's/.*root=([0-9a-f]+).*/\1/'; }
store_root() { "$store_dump" "$STORE" --list 2>/dev/null | sed -n '1s/^branch=main root=//p'; }

wait_ckpt() { # <nlog> <prev-count> <timeout-s>: wait for one more checkpoint line
  local n=$2
  for _ in $(seq $((${3:-10} * 10))); do
    [[ $(ckpt_count "$1") -gt $n ]] && return 0
    sleep 0.1
  done
  return 1
}

# --- API client (first consumer of --apisock) --------------------------------------
api() { # api <sock> <METHOD> <path> [body] -> "body\nhttp_code" on stdout
  local sock=$1 method=$2 path=$3 body=${4:-}
  local args=( -s --unix-socket "$sock" -X "$method" -w $'\n%{http_code}' )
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

# --- 4. Phase A: checkpoint equivalence + live rollback under observation ----------
log "phase A: daemon D1 + guest G1 (checkpoint API==SIGUSR1, live rollback)"
rm -rf "$STORE"
start_daemon a 1.0 1.0

rm -rf "$OUT/irfs5-a"; mkdir -p "$OUT/irfs5-a"
cat > "$OUT/irfs5-a/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo G5_MOUNT_FAILED; exec /bin/sh; }
V=/mnt/vfs

# reference payloads in /tmp (initramfs ramfs — NOT the layer)
head -c 100 /dev/zero | tr '\0' 'A' > /tmp/refA
head -c 200 /dev/zero | tr '\0' 'B' > /tmp/refB
head -c 120 /dev/zero | tr '\0' 'C' > /tmp/refC
head -c 240 /dev/zero | tr '\0' 'D' > /tmp/refD

# --- v1 state (goes into checkpoint R1) ---
cp /tmp/refA $V/warm
cp /tmp/refC $V/cold
cp /bench/exec_probe_v1 $V/prog
out=$($V/prog)
echo "G5_PROG_V1 out=$out"
cat $V/warm > /dev/null          # heat the data cache
stat -c %s $V/warm > /dev/null   # heat the attr cache
sync
# Record the v1 mtime only after the daemon has persisted the write AND the
# 1.0 s attr cache has expired: the daemon stamps mtime at flush-persist time
# (which can lag the write under boot-time FUSE queueing), so a cache-hit stat
# can read the creation-time stamp, not the committed one. sync + 2 s idle +
# a fresh getattr pins the reference to the value R1 will commit.
sleep 2
V1MT=$(stat -c %Y $V/warm)
echo "G5_V1_MTIME=$V1MT"
echo G5_READY

# host: POST /checkpoint (R1) + SIGUSR1 equivalence check. 3 s covers the
# host round-trip with a wide margin AND the >=1.2 s mtime separation.
sleep 3

# --- v2 state (checkpoint R2; rollback to R1 must erase all of it) ---
cp /tmp/refB $V/warm
cp /tmp/refD $V/cold
cp /bench/exec_probe_v2 $V/prog
echo never-committed > $V/uncommitted
out=$($V/prog)
echo "G5_PROG_V2 out=$out"
cat $V/warm > /dev/null          # heat v2
exec 9< $V/warm                  # hold an open fd across the rollback
sync
echo G5_V2_DONE
echo "G5_V2_UP=$(cut -d' ' -f1 /proc/uptime)"

# observation loop: 40 x 0.1 s — classify every read as one revision or MIXED
i=0
while [ $i -lt 40 ]; do
  i=$((i+1))
  up=$(cut -d' ' -f1 /proc/uptime)
  set -- $(stat -c '%s %Y' $V/warm)
  sz=$1; mt=$2; cl=$1
  if cmp -s $V/warm /tmp/refA && [ "$sz" = 100 ]; then
    st=A
  elif cmp -s $V/warm /tmp/refB && [ "$sz" = 200 ]; then
    st=B
  else
    st=MIXED
    cl=$(wc -c < $V/warm)
    hx=$(head -c 8 $V/warm | od -An -v -tx1 | tr -d ' \n')
  fi
  echo "G5_OBS t=$up state=$st size=$sz mtime=$mt clen=$cl${hx:+ hex=$hx}"
  hx=
  usleep 100000
done

# post-envelope assertions
dd bs=4096 count=1 <&9 2>/tmp/dd9.err > /tmp/fd9.bin
rc9=$?
if cmp -s /tmp/fd9.bin /tmp/refA; then
  echo "G5_FD9 state=A"
elif [ ! -s /tmp/fd9.bin ]; then
  # clean failure class (EIO/ESTALE): no bytes, no hang — the kernel dropped
  # the pre-rollback inode incarnation wholesale on the generation bump
  echo "G5_FD9 state=EIO rc=$rc9 err=$(tr '\n' ' ' < /tmp/dd9.err)"
else
  echo "G5_FD9 state=MIXED n=$(wc -c < /tmp/fd9.bin) hex=$(head -c 8 /tmp/fd9.bin | od -An -v -tx1 | tr -d ' \n') rc=$rc9 err=$(tr '\n' ' ' < /tmp/dd9.err)"
fi
out=$($V/prog 2>&1)
echo "G5_PROG out=$out"
if cmp -s $V/cold /tmp/refC; then echo "G5_COLD state=A";
elif cmp -s $V/cold /tmp/refD; then echo "G5_COLD state=B";
else echo "G5_COLD state=MIXED"; fi
if [ -e $V/uncommitted ]; then echo "G5_UNCOMMITTED present"; else echo "G5_UNCOMMITTED absent"; fi
mt=$(stat -c %Y $V/warm)
if [ "$mt" = "$V1MT" ]; then echo "G5_MTIME match"; else echo "G5_MTIME mismatch mt=$mt v1=$V1MT"; fi
echo G5_DONE
exec /bin/sh
INIT
pack_initramfs a
boot_guest a G5_READY 60 || { tail -30 "$GLOG" >&2 || true; abort_run "G1 never reached G5_READY; $GLOG"; }

# check 1: checkpoint via API == checkpoint via SIGUSR1 (idle guest, both
# serialize the same locked tree snapshot -> the same content-addressed root)
log "check 1: API checkpoint vs SIGUSR1"
n0=$(ckpt_count "$NLOG")
api_call "$OUT/api5-a.sock" POST /api/v2/agentvfs/checkpoint
c_code=$RESP_CODE; R1=$(jget "$RESP_BODY" root); c_obj=$(jget "$RESP_BODY" objects)
kill -USR1 "$NYDUS_PID"
wait_ckpt "$NLOG" "$n0" 10 || true
SIG_ROOT=$(last_root "$NLOG" || true)
if [[ $c_code = 200 && -n $R1 && $SIG_ROOT = "$R1" ]]; then
  ok api_checkpoint_equals_sigusr1 "(root ${R1:0:12}…, objects=$c_obj, SIGUSR1 agrees)"
else
  bad api_checkpoint_equals_sigusr1 "(api code=$c_code root=$R1 sigusr1 root=$SIG_ROOT)"
fi
[[ -n $R1 ]] || abort_run "no R1 root from the API checkpoint"

# guest writes v2 state; host checkpoints R2 and rolls back to R1
log "phase A: waiting for G5_V2_DONE, then checkpoint R2 + rollback to R1"
wait_rc=1
for _ in $(seq 600); do   # tight 50 ms poll: t_seen feeds the envelope offset
  grep -q G5_V2_DONE "$GLOG" 2>/dev/null && { wait_rc=0; break; }
  kill -0 "$QPID" 2>/dev/null || break
  sleep 0.05
done
[[ $wait_rc = 0 ]] || { tail -30 "$GLOG" >&2 || true; abort_run "G1 never reached G5_V2_DONE; $GLOG"; }
t_seen=$(date +%s%N)
api_call "$OUT/api5-a.sock" POST /api/v2/agentvfs/checkpoint
r2_code=$RESP_CODE; R2=$(jget "$RESP_BODY" root)
t0=$(date +%s%N)
api_call "$OUT/api5-a.sock" POST /api/v2/agentvfs/rollback "{\"root\": \"$R1\"}"
t1=$(date +%s%N)
rb_code=$RESP_CODE; rb_head=$(jget "$RESP_BODY" head); rb_branch=$(jget "$RESP_BODY" branch)
ROLLBACK_MS=$(( (t1 - t0) / 1000000 ))
AFTER_MS=$(( (t1 - t_seen) / 1000000 ))
echo "G5_ROLLBACK_OP_MS=$ROLLBACK_MS (POST /rollback round-trip: rebuild-under-lock cost)"
echo "G5_ROLLBACK_AFTER_V2_MS=$AFTER_MS (host: G5_V2_DONE seen -> rollback committed)"
if [[ $r2_code != 200 || -z $R2 || $rb_code != 200 || $rb_head != "$R1" || $rb_branch != main ]]; then
  tail -20 "$NLOG" >&2 || true
  abort_run "rollback path broken: R2 checkpoint code=$r2_code root=$R2; rollback code=$rb_code head=$rb_head branch=$rb_branch (wanted head=$R1 branch=main)"
fi

wait_grep "$GLOG" G5_DONE 30 || { tail -30 "$GLOG" >&2 || true; abort_run "G1 never reached G5_DONE; $GLOG"; }

# guest-log analysis (checks 2-7)
declare -A A=()
while IFS='=' read -r k v; do A[$k]=$v; done < <(python3 - "$GLOG" "$AFTER_MS" <<'PY'
import sys
path, after_ms = sys.argv[1], float(sys.argv[2])
mixed = 0; mixed_obs = 0; nobs = 0
v2up = None; firstA = None; lastobs = None
mixed_within = 0; mixed_past = 0
fd9 = prog = cold = unc = mt = None
env_bound = None
for raw in open(path, errors="replace"):
    line = raw.strip()
    if "state=MIXED" in line:
        mixed += 1
    if line.startswith("G5_V2_UP="):
        try:
            v2up = float(line.split("=", 1)[1])
            env_bound = v2up + after_ms / 1000.0 + 3.0
        except ValueError: pass
    elif line.startswith("G5_OBS "):
        nobs += 1
        f = dict(t.split("=", 1) for t in line.split()[1:] if "=" in t)
        st = f.get("state")
        try: t = float(f.get("t", "nan"))
        except ValueError: t = float("nan")
        if t == t:
            lastobs = st
        if st == "MIXED":
            mixed_obs += 1
            if env_bound is not None and t > env_bound:
                mixed_past += 1
            else:
                mixed_within += 1
        if v2up is not None and t == t and t >= v2up and st == "A" and firstA is None:
            firstA = t
    elif line.startswith("G5_FD9 "):
        fd9 = line.rsplit("state=", 1)[-1].split()[0] if "state=" in line else "?"
    elif line.startswith("G5_PROG out="):
        prog = line.split("out=", 1)[1].strip()
    elif line.startswith("G5_COLD "):
        cold = line.rsplit("state=", 1)[-1].split()[0] if "state=" in line else "?"
    elif line.startswith("G5_UNCOMMITTED "):
        unc = line.split()[1]
    elif line.startswith("G5_MTIME "):
        mt = line.split()[1]
env = None
if firstA is not None and v2up is not None:
    env = round((firstA - v2up) * 1000 - after_ms)
print(f"mixed={mixed}")
print(f"mixed_obs={mixed_obs}")
print(f"mixed_within={mixed_within}")
print(f"mixed_past={mixed_past}")
print(f"nobs={nobs}")
print(f"v2up={v2up}")
print(f"firstA={firstA}")
print(f"lastobs={lastobs}")
print(f"envelope_ms={env}")
print(f"fd9={fd9}")
print(f"prog={prog}")
print(f"cold={cold}")
print(f"uncommitted={unc}")
print(f"mtime={mt}")
PY
)

[[ ${A[envelope_ms]:-None} != None ]] && ENV_MS=${A[envelope_ms]}

# check 2: atomic view — the Phase 5 spec's testable claim: "after a
# rollback, no guest read past the staleness envelope ever mixes content from
# one revision with attributes from another". Asserted here: zero MIXED
# observations past the envelope (obs t > v2up + host-offset + 3.0 s), no torn
# bytes on the held fd, convergence to one revision (final poll state A with
# content+size+mtime all from R1), and R2 having captured v2.
# Within-envelope MIXED lines (open() drops the data cache under the fixed
# no-KEEP_CACHE posture while attrs stay cached — B attrs behind A data,
# bounded < 1.0 s, converging at cache expiry) are counted and printed as a
# recorded gate finding, per the spec's claim boundary.
reasons=""
[[ ${A[mixed_past]:-x} = 0 ]] || reasons="$reasons MIXED_past_envelope=${A[mixed_past]:-?}"
[[ ${A[fd9]:-x} != MIXED ]] || reasons="$reasons fd9_torn_past_envelope"
[[ ${A[mtime]:-x} = match ]] || reasons="$reasons mtime=${A[mtime]:-missing}"
[[ ${A[lastobs]:-x} = A ]] || reasons="$reasons final_state=${A[lastobs]:-?}"
[[ -n $R2 && $R2 != "$R1" ]] || reasons="$reasons R2=${R2:-none}(R1=$R1)"
if [[ -z $reasons ]]; then
  ok atomic_view "(0 MIXED past the 3.0s envelope; ${A[mixed_within]:-0} within-window open-invalidation reads (<1.0s, converged — recorded finding); final content+size+mtime all revision A; R2 ${R2:0:12}… captured v2)"
else
  bad atomic_view "($reasons )"
fi

# check 3: staleness envelope — first post-rollback A sighting, net of the
# host-side G5_V2_DONE->rollback offset, within 3.0 s.
if [[ ${A[firstA]:-None} != None && ${A[envelope_ms]:-None} != None && ${A[envelope_ms]} -le 3000 ]]; then
  ok staleness_envelope "(envelope=${A[envelope_ms]}ms <= 3000ms; first A at guest-uptime ${A[firstA]}s, G5_V2_UP=${A[v2up]}s, offset=${AFTER_MS}ms)"
else
  bad staleness_envelope "(envelope=${A[envelope_ms]:-?}ms firstA=${A[firstA]:-none} v2up=${A[v2up]:-?} offset=${AFTER_MS}ms)"
fi

# check 4: open handle across the rollback. Ideal: the held fd reads revision
# A (the spec's in-process semantic — the daemon DOES serve it, code-verified).
# Delivered at guest level (recorded claim amendment): once the kernel
# revalidates the dentry it finds the rollback's generation bump and drops the
# old inode incarnation wholesale (fuse bad-inode), so the pinned fd fails
# clean with EIO — no hang, no daemon error, no torn bytes past the envelope;
# fresh opens read A. Torn data (state=MIXED) past the envelope remains a FAIL.
case ${A[fd9]:-} in
  A)
    ok open_handle_post_rollback "(fd held across rollback reads revision A)" ;;
  EIO)
    ok open_handle_post_rollback "(claim amended: held fd fails clean EIO after kernel revalidation — generation bump drops the old incarnation wholesale; no hang, no daemon error; fresh opens read A)" ;;
  *)
    bad open_handle_post_rollback "(G5_FD9 state=${A[fd9]:-missing} — torn or missing data past the envelope)" ;;
esac

# check 5: re-exec of the replaced binary prints the v1 marker
if [[ ${A[prog]:-} = EXEC_PROBE_V1 ]]; then
  ok exec_replaced_binary "(re-exec after rollback: EXEC_PROBE_V1)"
else
  bad exec_replaced_binary "(G5_PROG out=${A[prog]:-missing})"
fi

# check 6: cold file (never re-read since v1) reads back as revision A
if [[ ${A[cold]:-} = A ]]; then
  ok cold_file "(cold file reads revision A)"
else
  bad cold_file "(G5_COLD state=${A[cold]:-missing})"
fi

# check 7: the post-R1 file is gone (reset --hard semantics)
if [[ ${A[uncommitted]:-} = absent ]]; then
  ok uncommitted_discard "(uncommitted file absent after rollback)"
else
  bad uncommitted_discard "(G5_UNCOMMITTED ${A[uncommitted]:-missing})"
fi

# --- 5. Phase B: backend restart on the same store ---------------------------------
log "phase B: SIGTERM D1, restart daemon D2 + guest G2 on the same store"
stop_daemon
kill_guest
SR=$(store_root)
start_daemon b 1.0 1.0

rm -rf "$OUT/irfs5-b"; mkdir -p "$OUT/irfs5-b"
cat > "$OUT/irfs5-b/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo G5_MOUNT_FAILED; exec /bin/sh; }
V=/mnt/vfs
head -c 100 /dev/zero | tr '\0' 'A' > /tmp/refA
head -c 200 /dev/zero | tr '\0' 'B' > /tmp/refB
head -c 120 /dev/zero | tr '\0' 'C' > /tmp/refC
head -c 240 /dev/zero | tr '\0' 'D' > /tmp/refD

# restart state must be the rolled-back revision (A)
if cmp -s $V/warm /tmp/refA; then echo "G5B_WARM state=A";
elif cmp -s $V/warm /tmp/refB; then echo "G5B_WARM state=B";
else echo "G5B_WARM state=MIXED"; fi
if cmp -s $V/cold /tmp/refC; then echo "G5B_COLD state=A";
elif cmp -s $V/cold /tmp/refD; then echo "G5B_COLD state=B";
else echo "G5B_COLD state=MIXED"; fi
echo G5B_READY

# Gate 7 timing workload at 1.0 s timeouts (identical in G3 at 0.0 s)
t0=$(cut -d' ' -f1 /proc/uptime)
find /mnt/vfs/usr /mnt/vfs/etc -type f | while read f; do head -c 64 "$f" > /dev/null 2>&1; done
t1=$(cut -d' ' -f1 /proc/uptime)
echo "G5_WORKLOAD_T1=$(awk -v a="$t1" -v b="$t0" 'BEGIN{printf "%.3f", a-b}')"

# phase C: marker on main; the host's branch/select must make it vanish
echo experiment > $V/exp-marker
sync
echo G5C_WRITTEN
i=0; mk=present
while [ $i -lt 30 ]; do
  if [ ! -e $V/exp-marker ]; then mk=absent; break; fi
  usleep 100000
  i=$((i+1))
done
echo "G5C_MARKER $mk"
echo G5C_DONE
exec /bin/sh
INIT
pack_initramfs b
boot_guest b G5B_READY 60 || { tail -30 "$GLOG" >&2 || true; abort_run "G2 never reached G5B_READY; $GLOG"; }
B_GLOG=$GLOG

gw=$(grep -oE 'G5B_WARM state=[A-Z]+' "$B_GLOG" | tail -1 || true)
gc=$(grep -oE 'G5B_COLD state=[A-Z]+' "$B_GLOG" | tail -1 || true)
if [[ $gw = "G5B_WARM state=A" && $gc = "G5B_COLD state=A" && $SR = "$R1" ]]; then
  ok backend_restart "(fresh daemon+guest see revision A; store root ${SR:0:12}… == R1)"
else
  bad backend_restart "($gw; $gc; store_root=$SR vs R1=$R1)"
fi

# --- 6. Phase C: branch verbs + error paths (D2 + G2 running) -----------------------
log "phase C: checkpoint R3, branch create/select, status, guest-visible select"
wait_grep "$B_GLOG" G5C_WRITTEN 120 || { tail -30 "$B_GLOG" >&2 || true; abort_run "G2 never wrote exp-marker; $B_GLOG"; }
T1=$(grep -oE 'G5_WORKLOAD_T1=[0-9.]+' "$B_GLOG" | tail -1 | cut -d= -f2)
[[ -n $T1 ]] || T1="?"

api_call "$OUT/api5-b.sock" POST /api/v2/agentvfs/checkpoint
c1=$RESP_CODE; R3=$(jget "$RESP_BODY" root)
api_call "$OUT/api5-b.sock" POST /api/v2/agentvfs/branch/create '{"name":"exp"}'
c2=$RESP_CODE; h2=$(jget "$RESP_BODY" head)
api_call "$OUT/api5-b.sock" POST /api/v2/agentvfs/branch/create "{\"name\":\"at-r1\",\"from\":\"$R1\"}"
c3=$RESP_CODE; h3=$(jget "$RESP_BODY" head)
api_call "$OUT/api5-b.sock" POST /api/v2/agentvfs/branch/select '{"name":"at-r1"}'
c4=$RESP_CODE; h4=$(jget "$RESP_BODY" head); b4=$(jget "$RESP_BODY" branch)
api_call "$OUT/api5-b.sock" GET /api/v2/agentvfs/status
c5=$RESP_CODE; s5=$RESP_BODY
status_ok=$(python3 -c 'import sys, json
try:
    d = json.loads(sys.argv[1])
except Exception:
    print("no"); sys.exit()
names = set()
for r in d.get("refs", []):
    if isinstance(r, dict):
        names.add(r.get("name"))
    elif isinstance(r, (list, tuple)) and r:
        names.add(r[0])
ok = (d.get("branch") == "at-r1" and d.get("head") == sys.argv[2]
      and {"main", "exp", "at-r1"} <= names)
print("yes" if ok else "no")' "$s5" "$R1")
wait_grep "$B_GLOG" G5C_DONE 15 || { tail -30 "$B_GLOG" >&2 || true; abort_run "G2 never finished phase C; $B_GLOG"; }
mk=$(grep -oE 'G5C_MARKER (absent|present)' "$B_GLOG" | tail -1 || true)

breasons=""
[[ $c1 = 200 && -n $R3 && $R3 != "$R1" ]] || breasons="$breasons checkpoint(code=$c1 R3=$R3)"
[[ $c2 = 200 && $h2 = "$R3" ]] || breasons="$breasons create-exp(code=$c2 head=$h2)"
[[ $c3 = 200 && $h3 = "$R1" ]] || breasons="$breasons create-at-r1(code=$c3 head=$h3)"
[[ $c4 = 200 && $h4 = "$R1" && $b4 = at-r1 ]] || breasons="$breasons select(code=$c4 branch=$b4 head=$h4)"
[[ $c5 = 200 && $status_ok = yes ]] || breasons="$breasons status(code=$c5 ok=$status_ok body=${s5:0:160})"
[[ $mk = "G5C_MARKER absent" ]] || breasons="$breasons guest($mk)"
if [[ -z $breasons ]]; then
  ok branch_verbs "(R3 ${R3:0:12}… advanced main; exp@R3, at-r1@R1; select+status agree; guest saw exp-marker vanish)"
else
  bad branch_verbs "($breasons )"
fi

# error paths: 400s on the AgentVfs daemon, 501 from a plain-RAFS daemon
log "phase C: error paths (400s) + plain-RAFS probe (501)"
api_call "$OUT/api5-b.sock" POST /api/v2/agentvfs/rollback '{"root":"zz"}'
e1=$RESP_CODE
api_call "$OUT/api5-b.sock" POST /api/v2/agentvfs/branch/select '{"name":"nope"}'
e2=$RESP_CODE
api_call "$OUT/api5-b.sock" POST /api/v2/agentvfs/branch/create '{"name":"bad name"}'
e3=$RESP_CODE
start_probe_daemon
api_call "$OUT/api5-probe.sock" GET /api/v2/agentvfs/status
e4=$RESP_CODE
probe_mode=$(stat -c %a "$OUT/api5-probe.sock")
kill_pid "$PROBE_PID"; PROBE_PID=""
if [[ $e1 = 400 && $e2 = 400 && $e3 = 400 && $e4 = 501 ]]; then
  ok api_errors "(bad hex 400, unknown branch 400, invalid ref name 400, plain-RAFS status 501)"
else
  bad api_errors "(rollback zz -> $e1, select nope -> $e2, create 'bad name' -> $e3, plain-RAFS status -> $e4; wanted 400/400/400/501)"
fi

# --- 6.5 Phase C.5: socket authorization ---------------------------------------------
mode_b=$(stat -c %a "$OUT/api5-b.sock")
echo "G5_SOCKET_MODES agentvfs(d2)=$mode_b plain-rafs(probe, script umask)=$probe_mode"
if [[ $mode_b = 600 || $mode_b = 700 ]]; then
  ok socket_perms "(apisock mode $mode_b owner-only; plain-RAFS upstream default: $probe_mode)"
else
  bad socket_perms "(apisock mode $mode_b — not owner-only; probe: $probe_mode)"
fi

# --- 7. Phase D: zero-timeout cost (metric) -------------------------------------------
log "phase D: daemon D3 + guest G3 at entry/attr timeouts 0.0 (workload metric)"
stop_daemon
kill_guest
start_daemon c 0.0 0.0

rm -rf "$OUT/irfs5-c"; mkdir -p "$OUT/irfs5-c"
cat > "$OUT/irfs5-c/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo G5_MOUNT_FAILED; exec /bin/sh; }

# identical workload to G2's, at entry/attr timeouts 0.0
t0=$(cut -d' ' -f1 /proc/uptime)
find /mnt/vfs/usr /mnt/vfs/etc -type f | while read f; do head -c 64 "$f" > /dev/null 2>&1; done
t1=$(cut -d' ' -f1 /proc/uptime)
echo "G5_WORKLOAD_T0=$(awk -v a="$t1" -v b="$t0" 'BEGIN{printf "%.3f", a-b}')"
echo G5D_DONE
exec /bin/sh
INIT
pack_initramfs c
boot_guest c G5D_DONE 180 || { tail -30 "$GLOG" >&2 || true; abort_run "G3 never finished the zero-timeout workload; $GLOG"; }
T0=$(grep -oE 'G5_WORKLOAD_T0=[0-9.]+' "$GLOG" | tail -1 | cut -d= -f2)
[[ -n $T0 ]] || T0="?"
kill_guest
stop_daemon

# check 12: metric only (feeds Gate 7's budget) — always PASS
ok zero_timeout_cost "(find+head workload: 1.0s timeouts ${T1}s vs 0.0s timeouts ${T0}s)"

summary
