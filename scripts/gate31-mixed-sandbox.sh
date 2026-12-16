#!/usr/bin/env bash
# Gate 31: the real mixed sandbox cell — the M1 evidence the process gate
# (scripts/gate31-repository-process.sh) explicitly does NOT cover. One
# minimal end-to-end scenario over REAL infrastructure, no performance
# matrix, no memsnap, no runtime transfer:
#
#   integration    a resident `agentvfs-repo serve` authority over an
#                  integration store; a host DIRECTORY workspace commits the
#                  base (C0) and a host modification (C1), then — only after
#                  the sandbox below has cut its history — a second host
#                  modification (C2). C2 is the parent advancement that
#                  guarantees the final merge is a real two-parent Merge, not
#                  a fast-forward (the plan kind is asserted, never assumed).
#   sandbox cut    a SECOND temporary authority over an independent child
#                  store fetches the integration closure READ-ONLY into
#                  remotes/integration/main and creates the child's branch
#                  main at that commit, then shuts down — the only writer of
#                  the child store before the sandbox daemon starts (never
#                  two writers on one store).
#   sandbox cell   the vendored nydusd in its REAL virtiofs (vhost-user)
#                  mode plus in-tree Firecracker/KVM boot a cold VM whose
#                  root view is the RAFS base + the child store's branch.
#                  The guest reads the fetched host files, writes its own
#                  files, and the host commits them through the nydusd API
#                  checkpoint (POST /api/v2/agentvfs/checkpoint). A GO line
#                  over the serial console lets the guest re-read the
#                  committed state before it reboots; the daemon exits clean
#                  on SIGTERM (shutdown checkpoint).
#   integrate      the integration authority fetches the sandbox commit CG
#                  from the (now writer-less) child store READ-ONLY into
#                  remotes/sandbox/child-main and merges it into main: the
#                  plan must be kind=merge with base=C1, ours=C2, theirs=CG;
#                  the merge commit M must carry exactly the parents
#                  [C2, CG]; ancestry of CG must be [C1]; the log must show
#                  M, C2, C1, C0, CG.
#   verify host    the merged tree is verified on the host two ways that do
#                  not cross the cross-uid materialization boundary (the
#                  guest's files are owned 0:0, and materializing them into a
#                  uid-1000 directory fails BY DESIGN — the materializer
#                  refuses to write entries whose ownership it cannot
#                  reproduce): (a) `show` entry-level lineage — every merged
#                  path references its source commit's exact blob, ownership
#                  preserved; (b) the host lineage (C2, all entries the
#                  run's own uid) materializes into a fresh host directory
#                  and byte-compares.
#   verify VM      a THIRD store fetches M from the integration store, its
#                  branch main starts at M, and a fresh nydusd+Firecracker
#                  VM reads the complete merged tree in-guest: every host
#                  and guest file byte-identical.
#
# Every store is written by exactly one live writer at every moment
# (authority -> daemon -> authority); fetches open their source READ-ONLY
# and layered, never taking a source writer lock.
#
# Environment contract: this gate REQUIRES real KVM (/dev/kvm rw), the
# /tmp/p0 fixture (vmlinuz, boot.rafs, irfs2, blobs) and the real virtiofs
# vhost-user path. Anything missing prints GATE31_MIXED_SKIP (exit 2) — a
# fusedev-only stand-in is never accepted as a pass. A source build failure
# is a FAIL, not a SKIP.
#
# Cleanup: daemons/VMMs/authorities are killed by tracked pid; a sweep
# matches /proc cmdline ONLY against this run's $OUT path (never a global
# pkill). There are no host mounts to unwind (vhost-user; the guest's
# virtiofs mount dies with its VM). $OUT (/tmp/gate31-mixed-sandbox) is
# recreated per run and its logs are kept.
#
# Prints GATE31_MIXED_PASS/GATE31_MIXED_FAIL per check plus a summary line;
# exit 0 only when every check passes, 2 on skip.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/gate31-mixed-sandbox}
P0=${P0:-/tmp/p0}
TARGET_ROOT=${CARGO_TARGET_DIR:-$ROOT/target}
NYDUSD=$TARGET_ROOT/debug/nydusd
REPO_BIN=$TARGET_ROOT/debug/agentvfs-repo
FC_DIR=$ROOT/thirdparty/firecracker
if [[ -n ${FC_BIN:-} ]]; then
  FC=$FC_BIN
elif [[ -n ${CARGO_TARGET_DIR:-} ]]; then
  FC=$TARGET_ROOT/debug/firecracker
else
  FC=$FC_DIR/build/cargo_target/debug/firecracker
fi

log() { printf '\n=== %s\n' "$*" >&2; }

# --- pass/fail machinery -------------------------------------------------------
pass=0; fail=0; seen=""
CHECKS="build_current int_authority_up int_base_commit int_host_edit1_commit
child_fetch_closure child_main_created child_daemon_serves_fetched_head
vm_child_boot guest_reads_base_and_host_edits guest_writes_own_files
api_checkpoint_child child_daemon_head_is_cg guest_post_checkpoint_reread
child_daemon_clean_shutdown int_parent_advancement int_fetch_child_commit
child_commit_ancestry merge_plan_is_real_merge merge_commit_two_parents
history_complete merged_entry_hashes host_lineage_materialization final_fetch_merge_commit
final_main_at_merge final_daemon_serves_merge vm_final_boot
guest_reads_merged_tree no_stray_processes"
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE31_MIXED_PASS $1${2:+ — $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE31_MIXED_FAIL $1${2:+ — $2}"; }

C0=""; C1=""; C2=""; CG=""; M=""
summary() {
  echo
  echo "artifacts: $OUT (authorities' serve logs, nydusd logs, fc logs,"
  echo "            guest-*.log serial transcripts, per-op *.json replies, stores)"
  if [[ $fail = 0 && $pass -gt 0 ]]; then
    echo "GATE31_MIXED_PASS ($pass checks; C0=${C0:0:8} C1=${C1:0:8} C2=${C2:0:8} CG=${CG:0:8} M=${M:0:8})"
    return 0
  fi
  echo "GATE31_MIXED_FAIL ($pass passed, $fail failed)"
  return 1
}

die_run() { # catastrophic phase failure: every unreported check fails
  echo "GATE31_MIXED_ABORT: $*" >&2
  for c in $CHECKS; do
    case " $seen " in *" $c "*) ;; *) bad "$c" "(not reached: $*)" ;; esac
  done
  summary
  exit 1
}

skip_run() { # environment constraint (missing KVM / fixture / tools)
  echo "GATE31_MIXED_SKIP $*"
  exit 2
}

# --- environment preconditions (before any OUT side effect) --------------------
[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] \
  || skip_run "reason=/dev/kvm-missing-or-not-rw (the mixed cell needs a real VM)"
for f in "$P0/vmlinuz" "$P0/boot.rafs" "$P0/irfs2/bin/busybox" \
         "$P0/irfs2/lib/modules/virtiofs.ko" "$P0/rootfs/p0probe"; do
  [[ -e $f ]] || skip_run "reason=missing-fixture $f"
done
[[ -n $(ls -A "$P0/blobs" 2>/dev/null) ]] || skip_run "reason=missing-fixture $P0/blobs is empty"
for t in curl python3 cpio gzip; do
  command -v "$t" >/dev/null || skip_run "reason=$t-not-installed"
done

# --- OUT + sweep + output tee ---------------------------------------------------
rm -rf "$OUT"
mkdir -p "$OUT/expect" "$OUT/inst/child" "$OUT/inst/final" "$OUT/int/root"
exec > >(tee -a "$OUT/run.log") 2>&1

kill_pid() { # <pid>: SIGTERM, wait up to 10 s, escalate to SIGKILL (gate5 idiom)
  local p=$1
  [[ -n $p ]] || return 0
  kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; return 0; }
  kill "$p" 2>/dev/null || true
  for _ in $(seq 100); do
    kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; return 0; }
    sleep 0.1
  done
  kill -9 "$p" 2>/dev/null || true
  wait "$p" 2>/dev/null || true
}

sweep_mixed() { # SIGKILL only processes whose cmdline carries THIS run's $OUT
  local p cmd
  for p in /proc/[0-9]*; do
    cmd=$(tr '\0' ' ' <"$p/cmdline" 2>/dev/null || true)
    case "$cmd" in
      "$OUT"*|*" $OUT/"*|*" $OUT")
        case "$cmd" in
          *nydusd*|*firecracker*|*agentvfs-repo*)
            kill -9 "${p#/proc/}" 2>/dev/null || true ;;
        esac ;;
    esac
  done
}

PIDS=()
cleanup() {
  local p
  for p in "${PIDS[@]:-}"; do kill_pid "$p"; done
  PIDS=()
  sweep_mixed
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# sweep leftovers from a previous run (same $OUT scope only)
sweep_mixed
sleep 0.3

# --- builds (current) -------------------------------------------------------------
log "build_current: vendored nydusd + agentvfs-repo (+ firecracker when missing)"
NY_REBUILT=no; REPO_REBUILT=no
if [[ ! -x $NYDUSD ]] || [[ -n $(find "$ROOT/src/vendor/nydus" "$ROOT/src/agentvfs" \
    -name '*.rs' -newer "$NYDUSD" -print -quit 2>/dev/null || true) ]]; then
  cargo build -p nydusd >"$OUT/build-nydusd.log" 2>&1 || { bad build_current "(cargo build -p nydusd failed — $OUT/build-nydusd.log)"
                                                             die_run "nydusd build failed"; }
  NY_REBUILT=yes
fi
if [[ ! -x $REPO_BIN ]] || [[ -n $(find "$ROOT/src/agentvfs" \
    -name '*.rs' -newer "$REPO_BIN" -print -quit 2>/dev/null || true) ]]; then
  cargo build -p agentvfs --bin agentvfs-repo >"$OUT/build-agentvfs-repo.log" 2>&1 \
    || { bad build_current "(cargo build -p agentvfs --bin agentvfs-repo failed)"
         die_run "agentvfs-repo build failed"; }
  REPO_REBUILT=yes
fi
if [[ ! -x $FC ]]; then
  if [[ -n ${FC_BIN:-} ]]; then
    bad build_current "(FC_BIN is not executable: $FC)"
    die_run "missing firecracker binary"
  fi
  if [[ ! -e $FC_DIR/build/seccomp-shim/libseccomp.so ]]; then
    mkdir -p "$FC_DIR/build/seccomp-shim"
    ln -sf /lib/x86_64-linux-gnu/libseccomp.so.2 "$FC_DIR/build/seccomp-shim/libseccomp.so"
  fi
  ( cd "$FC_DIR" && LIBRARY_PATH="$FC_DIR/build/seccomp-shim${LIBRARY_PATH:+:$LIBRARY_PATH}" \
      cargo build ) >"$OUT/build-firecracker.log" 2>&1 \
    || { bad build_current "(firecracker build failed — $OUT/build-firecracker.log)"
         die_run "firecracker build failed"; }
fi
if [[ -x $NYDUSD && -x $REPO_BIN && -x $FC ]]; then
  ok build_current "(nydusd${NY_REBUILT:+ rebuilt}${REPO_REBUILT:+; agentvfs-repo rebuilt}; firecracker present)"
else
  bad build_current "(missing binaries after build)"
  die_run "binary build failed"
fi

# --- small helpers -----------------------------------------------------------------
wait_grep() { # <file> <pattern> <timeout-s>
  local f=$1 pat=$2 t=$3
  for _ in $(seq $((t * 10))); do
    grep -q "$pat" "$f" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}

# api_call <sock> <METHOD> <path> [body]; sets RESP_CODE/RESP_BODY (gate9d idiom)
RESP_CODE=""; RESP_BODY=""
api_call() {
  local out args=( -s --max-time 60 --unix-socket "$1" -X "$2" -w $'\n%{http_code}' )
  [[ -n ${4:-} ]] && args+=( -H 'Content-Type: application/json' -d "$4" )
  out=$(curl "${args[@]}" "http://localhost$3") || out=$'\n000'
  RESP_CODE=${out##*$'\n'}
  RESP_BODY=${out%$'\n'*}
}

# repo <sock> <evidence-tag> <op-args...>: one client OS process; keeps the
# full line-JSON reply in $OUT/<tag>.json and sets R_RAW / R_RC.
R_RAW=""; R_RC=0
repo() {
  local sock=$1 tag=$2; shift 2
  R_RAW=$("$REPO_BIN" --socket "$sock" "$@" 2>"$OUT/$tag.stderr") && R_RC=0 || R_RC=$?
  printf '%s\n' "$R_RAW" >"$OUT/$tag.json"
}
# rjq <python-expr over r (the parsed result)>: prints the expression's value
rjq() {
  python3 -c 'import sys, json
d = json.loads(sys.argv[1])
r = d.get("result")
out = eval(sys.argv[2], {"r": r, "d": d, "json": json})
if isinstance(out, (list, dict)):
    print(json.dumps(out))
elif out is None:
    print("")
else:
    print(out)' "$R_RAW" "$1"
}
repo_must() { # repo + require ok:true + exit 0 (else abort the run)
  repo "$@"
  if [[ $R_RC -ne 0 ]]; then
    die_run "agentvfs-repo op '${*:3}' failed (rc=$R_RC): $R_RAW"
  fi
}

# start_authority <tag> <store> <sock>: resident sidecar; waits for ping;
# sets LAST_AUTH_PID.
start_authority() {
  local tag=$1 store=$2 sock=$3
  rm -f "$sock"
  "$REPO_BIN" serve --store "$store" --socket "$sock" \
    >"$OUT/serve-$tag.out" 2>"$OUT/serve-$tag.err" &
  LAST_AUTH_PID=$!
  PIDS+=("$LAST_AUTH_PID")
  local i
  for i in $(seq 200); do
    [[ -S $sock ]] || { sleep 0.1; continue; }
    repo "$sock" "ping-$tag" ping
    [[ $R_RC -eq 0 ]] && return 0
    sleep 0.1
  done
  tail -5 "$OUT/serve-$tag.err" "$OUT/serve-$tag.out" >&2 || true
  die_run "authority $tag never became ready on $sock"
}

# shutdown_authority <tag> <sock> <pid>: graceful shutdown op, then require the
# process to exit on its own (the writer lock must be released).
shutdown_authority() {
  local tag=$1 sock=$2 pid=$3
  repo "$sock" "shutdown-$tag" shutdown
  [[ $R_RC -eq 0 ]] || die_run "authority $tag refused shutdown: $R_RAW"
  local i
  for i in $(seq 100); do
    kill -0 "$pid" 2>/dev/null || { wait "$pid" 2>/dev/null || true; return 0; }
    sleep 0.1
  done
  die_run "authority $tag ignored shutdown"
}

forget_pid() { # drop a tracked pid from PIDS once it has been reaped
  PIDS=("${PIDS[@]/$1}")
}

write_cfg() { # <dest> <store> <cache>: AgentVfs config (gate9d shape)
  local dest=$1 store=$2 cache=$3
  cat > "$dest" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$P0/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$cache" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0
  }
}
JSON
}

# start_virtiofs <tag> <cfg> <bootstrap>: vendored nydusd in vhost-user mode;
# sets LAST_NY_PID (never returns on failure).
start_virtiofs() {
  local tag=$1 cfg=$2 boot=$3
  local d="$OUT/$tag"
  rm -f "$d/vhost.sock" "$d/api.sock"
  : > "$d/nydusd.log"
  "$NYDUSD" virtiofs --sock "$d/vhost.sock" --rlimit-nofile 0 \
    --apisock "$d/api.sock" --log-file "$d/nydusd.log" \
    --config "$cfg" --bootstrap "$boot" \
    </dev/null >/dev/null 2>"$d/stderr.log" &
  LAST_NY_PID=$!
  PIDS+=("$LAST_NY_PID")
  local i
  for i in $(seq 100); do
    [[ -S $d/vhost.sock && -S $d/api.sock ]] && return 0
    sleep 0.1
  done
  tail -10 "$d/stderr.log" "$d/nydusd.log" >&2 || true
  die_run "nydusd-$tag never created its sockets"
}

# term_daemon <pid>: SIGTERM (graceful shutdown checkpoint), wait, escalate.
# Echoes exited|forced (global TERM_SHAPE).
TERM_SHAPE=""
term_daemon() {
  local p=$1 i
  kill -TERM "$p" 2>/dev/null || { TERM_SHAPE=exited; return 0; }
  for i in $(seq 100); do
    kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; TERM_SHAPE=exited; return 0; }
    sleep 0.1
  done
  kill_pid "$p"
  TERM_SHAPE=forced
}

last_ckpt_root() { # <nydusd-log>: last checkpoint line's tree root (empty if none)
  grep -aoE 'root=[0-9a-f]{64}' "$1" 2>/dev/null | tail -1 | cut -d= -f2
}

# FC mechanics (gate9c idioms)
FC_CODE=""; FC_BODY=""
fc_call() { # <sock> <METHOD> <path> [body]
  local out args=( -sS --max-time 60 --unix-socket "$1" -X "$2"
                   -H 'Content-Type: application/json' )
  [[ -n ${4:-} ]] && args+=( --data-raw "$4" )
  out=$(curl "${args[@]}" -w $'\n%{http_code}' "http://localhost$3" 2>&1) || out=$'\n000'
  FC_CODE=${out##*$'\n'}
  FC_BODY=${out%$'\n'*}
}
fc_must() {
  fc_call "$@"
  if [[ $FC_CODE != 2* ]]; then
    die_run "fc api $2 $3 -> HTTP $FC_CODE: $FC_BODY"
  fi
}
# start_fc <tag> <initramfs>: boots the VM holding its serial-stdin fifo on
# fd 9; sets LAST_FC_PID / LAST_FC_GLOG / LAST_FC_FIFO.
start_fc() {
  local tag=$1 initrd=$2
  local d="$OUT/inst/$tag"
  local sock="$OUT/fc-$tag.sock" glog="$OUT/guest-$tag.log" fclog="$OUT/fc-$tag.log"
  local fifo="$d/fifo"
  rm -f "$sock" "$fifo"
  : > "$glog" "$fclog"
  mkfifo "$fifo"
  exec 9<>"$fifo"
  ( cd "$d" && exec "$FC" --api-sock "$sock" --id "gate31-mixed-$$-$tag" ) \
    <&9 > "$glog" 2> "$fclog" &
  LAST_FC_PID=$!
  PIDS+=("$LAST_FC_PID")
  local i
  for i in $(seq 100); do [[ -S $sock ]] && break; sleep 0.1; done
  if [[ ! -S $sock ]]; then
    tail -10 "$fclog" >&2 || true
    die_run "firecracker-$tag never created $sock"
  fi
  fc_must "$sock" PUT /machine-config '{"vcpu_count": 1, "mem_size_mib": 512}'
  fc_must "$sock" PUT /boot-source "{
    \"kernel_image_path\": \"$P0/vmlinuz\",
    \"initrd_path\": \"$initrd\",
    \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
  }"
  fc_must "$sock" PUT /fs/agentvfs "{
    \"fs_id\": \"agentvfs\",
    \"socket\": \"$OUT/$tag/vhost.sock\",
    \"tag\": \"agentvfs\"
  }"
  fc_must "$sock" PUT /actions '{"action_type": "InstanceStart"}'
  LAST_FC_GLOG=$glog
  LAST_FC_FIFO=$fifo
}
wait_fc_exit() { # <pid> <timeout-s>: rc 0 when the VMM exited (guest reboot -f)
  local p=$1 t=$2
  for _ in $(seq $((t * 10))); do
    kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; return 0; }
    sleep 0.1
  done
  return 1
}
# teardown_cell <daemon-pid> <daemon-tag> <fc-pid>: guest exit (or kill), fifo
# closed, daemon SIGTERM'd (TERM_SHAPE records exited|forced).
teardown_cell() {
  local ny=$1 fc=$2
  if wait_fc_exit "$fc" 15; then
    forget_pid "$fc"
  else
    kill_pid "$fc"
    forget_pid "$fc"
  fi
  exec 9<&- 2>/dev/null || true
  term_daemon "$ny"
  forget_pid "$ny"
}

# the shared expectations (single source for host + guest + checks)
BASE_V1="GATE31-MIXED-BASE-v1"
README_V0="GATE31-MIXED-README-v0"
HOST1_V="GATE31-MIXED-HOST-EDIT-1"
HOST2_V="GATE31-MIXED-HOST-EDIT-2"
GNOTE_V="GATE31-MIXED-GUEST-NOTE"
GNEST_V="GATE31-MIXED-GUEST-NESTED"
printf '%s\n' "$BASE_V1"   >"$OUT/expect/base.txt"
printf '%s\n' "$README_V0" >"$OUT/expect/readme.md"
printf '%s\n' "$HOST1_V"   >"$OUT/expect/host-edit-1.txt"
printf '%s\n' "$HOST2_V"   >"$OUT/expect/host-edit-2.txt"
printf '%s\n' "$GNOTE_V"   >"$OUT/expect/guest-note.txt"
printf '%s\n' "$GNEST_V"   >"$OUT/expect/guest-nested.txt"

prep_irfs() { # <tag> — fresh copy of the fixture's irfs2; the caller then
  # writes $OUT/irfs-<tag>/init over the fixture's own init
  local tag=$1
  rm -rf "$OUT/irfs-$tag"
  cp -a "$P0/irfs2" "$OUT/irfs-$tag"
  mkdir -p "$OUT/irfs-$tag/tmp"
}
pack_initramfs() { # <tag> — packs $OUT/irfs-<tag> to $OUT/initramfs-<tag>.cpio.gz
  local tag=$1
  chmod +x "$OUT/irfs-$tag/init"
  ( cd "$OUT/irfs-$tag" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs-$tag.cpio.gz" )
}

# =================================================================================
# Phase 1 — integration authority: host-directory base + host modification
# =================================================================================
log "Phase 1: integration authority (host dir commits C0, C1)"
start_authority int "$OUT/int/store" "$OUT/int/sock"
INT_SOCK=$OUT/int/sock
INT_PID=$LAST_AUTH_PID
ok int_authority_up "(serve ready, ping ok, pid=$INT_PID; logs serve-int.{out,err})"

repo_must "$INT_SOCK" ws-create-int workspace-create \
  --workspace int-main --branch main --root "$OUT/int/root"
printf '%s\n' "GATE31-MIXED-BASE-v0" >"$OUT/int/root/base.txt"
printf '%s\n' "$README_V0"          >"$OUT/int/root/readme.md"
repo_must "$INT_SOCK" commit-int-c0 commit \
  --workspace int-main --agent host-integration --task mixed-base-seed \
  --turn 1 --tool-call gate31-mixed-sandbox
C0=$(rjq 'r["commit"]')
[[ ${#C0} = 64 ]] || die_run "C0 commit id missing: $R_RAW"
ok int_base_commit "(host-dir workspace seed committed: C0=${C0:0:8}… (base.txt v0 + readme.md harvested from $OUT/int/root))"

printf '%s\n' "$BASE_V1" >"$OUT/int/root/base.txt"
printf '%s\n' "$HOST1_V" >"$OUT/int/root/host-edit-1.txt"
repo_must "$INT_SOCK" commit-int-c1 commit \
  --workspace int-main --agent host-integration --task mixed-host-edit-1 \
  --turn 2 --tool-call gate31-mixed-sandbox
C1=$(rjq 'r["commit"]')
[[ ${#C1} = 64 && $C1 != "$C0" ]] || die_run "C1 commit id bad: $R_RAW"
repo_must "$INT_SOCK" ckpt-int-1 checkpoint
ok int_host_edit1_commit "(host modification harvested+committed: C1=${C1:0:8}… (base.txt -> v1, +host-edit-1.txt); checkpoint fsynced so the cut fetch below reads durable bytes)"

# =================================================================================
# Phase 2 — child store: temporary authority fetches the closure, creates child main
# =================================================================================
log "Phase 2: child store via temporary authority (read-only fetch, main=C1)"
start_authority childprep "$OUT/child/store" "$OUT/child/sock"
CHILD_SOCK=$OUT/child/sock
CHILD_PREP_PID=$LAST_AUTH_PID

repo_must "$CHILD_SOCK" fetch-child-cut fetch \
  --source-store "$OUT/int/store" --source-ref main \
  --remote-ref remotes/integration/main
FETCHED=$(rjq 'r["commit"]'); FETCH_OBJ=$(rjq 'r["objects"]')
[[ $FETCHED = "$C1" ]] || die_run "child fetch brought $FETCHED, wanted C1=$C1"
ok child_fetch_closure "(integration closure fetched READ-ONLY into remotes/integration/main: commit == C1, objects=$FETCH_OBJ — the integration store is never opened for write here)"

repo_must "$CHILD_SOCK" ws-create-child workspace-create \
  --workspace child-main --branch main --from "$C1"
repo_must "$CHILD_SOCK" status-child status --workspace child-main
CHILD_HEAD=$(rjq 'r["head"]')
[[ $CHILD_HEAD = "$C1" ]] || die_run "child main head is $CHILD_HEAD, wanted C1"
repo_must "$CHILD_SOCK" ckpt-childprep checkpoint
shutdown_authority childprep "$CHILD_SOCK" "$CHILD_PREP_PID"
forget_pid "$CHILD_PREP_PID"
ok child_main_created "(child branch main CAS-published at the fetched C1 (status head == C1); childprep authority shut down cleanly — the sandbox daemon below is that store's only writer)"

# =================================================================================
# Phase 3 — the sandbox cell: real virtiofs (vhost-user) + Firecracker/KVM VM
# =================================================================================
log "Phase 3: sandbox VM (nydusd virtiofs + Firecracker/KVM), guest writes + API checkpoint"
mkdir -p "$OUT/child/cache"
write_cfg "$OUT/child/cfg.json" "$OUT/child/store" "$OUT/child/cache"
cp "$P0/boot.rafs" "$OUT/child/boot.rafs"
start_virtiofs child "$OUT/child/cfg.json" "$OUT/child/boot.rafs"
CHILD_NY=$LAST_NY_PID

# daemon-side view at mount: branch main rebuilt from the fetched commit
api_call "$OUT/child/api.sock" GET /api/v2/agentvfs/status
[[ $RESP_CODE = 200 ]] || die_run "child daemon status HTTP $RESP_CODE: $RESP_BODY"
printf '%s\n' "$RESP_BODY" >"$OUT/child-status-mount.json"
D_COMMIT=$(python3 -c 'import sys, json; print(json.loads(sys.stdin.read()).get("commit") or "")' <"$OUT/child-status-mount.json")
D_HEAD=$(python3 -c 'import sys, json; print(json.loads(sys.stdin.read()).get("head") or "")' <"$OUT/child-status-mount.json")
repo_must "$INT_SOCK" show-c1 show --target "$C1"
C1_TREE=$(rjq 'r["commit"]["commit"]["tree"]')
if [[ $D_COMMIT = "$C1" && $D_HEAD = "$C1_TREE" ]]; then
  ok child_daemon_serves_fetched_head "(daemon status at mount: commit == C1 ${C1:0:8}…, head == C1.tree ${C1_TREE:0:8}… — the sandbox fs rebuilt its view from the fetched commit)"
else
  bad child_daemon_serves_fetched_head "(status commit=$D_COMMIT head=$D_HEAD; wanted C1 / $C1_TREE)"
  die_run "child daemon does not serve the fetched head"
fi

# guest: reads the fetched host files, writes its own, waits for the host GO
prep_irfs child
cat > "$OUT/irfs-child/init" <<INIT
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo MIXED_CHILD_MOUNT_FAILED; reboot -f; exec /bin/sh; }
echo MIXED_CHILD_MOUNT_OK
V=/mnt/vfs
if [ "\$(cat \$V/base.txt 2>/dev/null)" = "$BASE_V1" ]; then
  echo MIXED_CHILD_BASE_OK
else
  echo "MIXED_CHILD_BASE_FAIL got=\$(cat \$V/base.txt 2>/dev/null)"
fi
if [ "\$(cat \$V/host-edit-1.txt 2>/dev/null)" = "$HOST1_V" ]; then
  echo MIXED_CHILD_HOST1_OK
else
  echo "MIXED_CHILD_HOST1_FAIL got=\$(cat \$V/host-edit-1.txt 2>/dev/null)"
fi
echo "$GNOTE_V" > \$V/guest-note.txt
mkdir -p \$V/guest
echo "$GNEST_V" > \$V/guest/nested.txt
sync
if [ "\$(cat \$V/guest-note.txt)" = "$GNOTE_V" ] && [ "\$(cat \$V/guest/nested.txt)" = "$GNEST_V" ]; then
  echo MIXED_CHILD_WROTE_OK
else
  echo MIXED_CHILD_WROTE_FAIL
fi
echo MIXED_CHILD_WRITES_DONE
read -t 90 GO < /dev/ttyS0
if [ "\$(cat \$V/base.txt 2>/dev/null)" = "$BASE_V1" ] && [ "\$(cat \$V/guest-note.txt)" = "$GNOTE_V" ]; then
  echo MIXED_CHILD_REREAD_OK
else
  echo MIXED_CHILD_REREAD_FAIL
fi
echo MIXED_CHILD_DONE
reboot -f
exec /bin/sh
INIT
pack_initramfs child

start_fc child "$OUT/initramfs-child.cpio.gz"
wait_grep "$LAST_FC_GLOG" MIXED_CHILD_WRITES_DONE 90 \
  || { grep -aE "MIXED_CHILD" "$LAST_FC_GLOG" >&2 || true; tail -20 "$LAST_FC_GLOG" >&2
       die_run "child guest never reached MIXED_CHILD_WRITES_DONE; $LAST_FC_GLOG"; }

if grep -q MIXED_CHILD_MOUNT_OK "$LAST_FC_GLOG"; then
  ok vm_child_boot "(cold FC/KVM boot; the guest mounted the real virtiofs 'agentvfs' tag over vhost-user)"
else
  bad vm_child_boot "($(grep -aoE 'MIXED_CHILD_[A-Z0-9_]+' "$LAST_FC_GLOG" | sort -u | tr '\n' ' '))"
  die_run "child guest never mounted virtiofs"
fi
if grep -q MIXED_CHILD_BASE_OK "$LAST_FC_GLOG" && grep -q MIXED_CHILD_HOST1_OK "$LAST_FC_GLOG"; then
  ok guest_reads_base_and_host_edits "(in-guest: base.txt == $BASE_V1 and host-edit-1.txt == $HOST1_V — the fetched host commit is live inside the sandbox)"
else
  bad guest_reads_base_and_host_edits "($(grep -aoE 'MIXED_CHILD_(BASE|HOST1)_[A-Z]+[^ ]*' "$LAST_FC_GLOG" | sort -u | tr '\n' ' '))"
fi
if grep -q MIXED_CHILD_WROTE_OK "$LAST_FC_GLOG"; then
  ok guest_writes_own_files "(in-guest plain writes: guest-note.txt + guest/nested.txt created and read back byte-exact through the mount)"
else
  bad guest_writes_own_files "($(grep -aoE 'MIXED_CHILD_WROTE_[A-Z]+' "$LAST_FC_GLOG" | tail -1))"
fi

# host commits the guest's writes through the nydusd API checkpoint
api_call "$OUT/child/api.sock" POST /api/v2/agentvfs/checkpoint
printf '%s\n' "$RESP_BODY" >"$OUT/child-checkpoint.json"
CG=$(python3 -c 'import sys, json; print(json.loads(sys.stdin.read()).get("commit") or "")' <"$OUT/child-checkpoint.json")
CG_ROOT=$(python3 -c 'import sys, json; print(json.loads(sys.stdin.read()).get("root") or "")' <"$OUT/child-checkpoint.json")
CG_OBJ=$(python3 -c 'import sys, json; print(json.loads(sys.stdin.read()).get("objects") or 0)' <"$OUT/child-checkpoint.json")
if [[ $RESP_CODE = 200 && ${#CG} = 64 && $CG != "$C1" && ${CG_OBJ:-0} -ge 1 ]]; then
  ok api_checkpoint_child "(POST /api/v2/agentvfs/checkpoint 200: commit CG=${CG:0:8}…, tree root ${CG_ROOT:0:8}…, objects=$CG_OBJ — the guest's writes committed through the real virtiofs cell's API)"
else
  bad api_checkpoint_child "(HTTP $RESP_CODE commit=$CG root=$CG_ROOT objects=$CG_OBJ)"
  die_run "child API checkpoint failed"
fi

api_call "$OUT/child/api.sock" GET /api/v2/agentvfs/status
D_COMMIT2=$(python3 -c 'import sys, json; print(json.loads(sys.stdin.read()).get("commit") or "")' <<<"$RESP_BODY")
if [[ $D_COMMIT2 = "$CG" ]]; then
  ok child_daemon_head_is_cg "(daemon status after the checkpoint: commit == CG ${CG:0:8}…)"
else
  bad child_daemon_head_is_cg "(status commit=$D_COMMIT2, wanted CG)"
fi

# GO: the guest re-reads the committed state, then reboots; daemon SIGTERMs clean
echo GO > "$LAST_FC_FIFO"
wait_grep "$LAST_FC_GLOG" MIXED_CHILD_DONE 60 \
  || die_run "child guest never finished post-GO verification"
if grep -q MIXED_CHILD_REREAD_OK "$LAST_FC_GLOG"; then
  ok guest_post_checkpoint_reread "(after GO: the guest re-read base.txt and its own guest-note.txt from the committed state, then exited via reboot)"
else
  bad guest_post_checkpoint_reread "($(grep -aoE 'MIXED_CHILD_REREAD_[A-Z]+' "$LAST_FC_GLOG" | tail -1))"
fi

teardown_cell "$CHILD_NY" "$LAST_FC_PID"
SHUT_ROOT=$(last_ckpt_root "$OUT/child/nydusd.log")
if [[ $TERM_SHAPE = exited && $SHUT_ROOT = "$CG_ROOT" ]]; then
  ok child_daemon_clean_shutdown "(SIGTERM: clean exit; shutdown checkpoint root == the API checkpoint's tree root ${CG_ROOT:0:8}… — the child store is durable before the integration fetch)"
else
  bad child_daemon_clean_shutdown "(exit=$TERM_SHAPE shutdown-root=$SHUT_ROOT wanted $CG_ROOT)"
fi

# =================================================================================
# Phase 4 — integration: parent advancement, fetch CG, real two-parent merge
# =================================================================================
log "Phase 4: integration advances (C2), fetches CG, merges (must be kind=merge)"
printf '%s\n' "$HOST2_V" >"$OUT/int/root/host-edit-2.txt"
repo_must "$INT_SOCK" commit-int-c2 commit \
  --workspace int-main --agent host-integration --task mixed-host-edit-2 \
  --turn 3 --tool-call gate31-mixed-sandbox
C2=$(rjq 'r["commit"]')
repo_must "$INT_SOCK" ckpt-int-2 checkpoint
if [[ ${#C2} = 64 && $C2 != "$C1" && $C2 != "$C0" && -f "$OUT/int/root/host-edit-2.txt" ]]; then
  ok int_parent_advancement "(host edit 2 committed AFTER the sandbox cut: main C1=${C1:0:8}… -> C2=${C2:0:8}… — merge-base(C2, CG) will be C1, so the merge cannot fast-forward)"
else
  bad int_parent_advancement "(C2=$C2)"
  die_run "parent advancement failed"
fi

repo_must "$INT_SOCK" fetch-child-commit fetch \
  --source-store "$OUT/child/store" --source-ref main \
  --remote-ref remotes/sandbox/child-main
FETCHED_CG=$(rjq 'r["commit"]'); FETCHED_OBJ=$(rjq 'r["objects"]')
if [[ $FETCHED_CG = "$CG" ]]; then
  ok int_fetch_child_commit "(sandbox commit fetched READ-ONLY from the now writer-less child store into remotes/sandbox/child-main: commit == CG, objects=$FETCHED_OBJ)"
else
  bad int_fetch_child_commit "(fetched $FETCHED_CG, wanted CG=$CG)"
  die_run "fetch of the child commit failed"
fi

repo_must "$INT_SOCK" show-cg show --target "$CG"
CG_PARENTS=$(rjq 'r["commit"]["commit"]["parents"]')
CG_TREE=$(rjq 'r["commit"]["commit"]["tree"]')
if [[ $CG_PARENTS = "[\"$C1\"]" && $CG_TREE = "$CG_ROOT" ]]; then
  ok child_commit_ancestry "(show CG: parents == [C1 ${C1:0:8}…] — the sandbox commit chains on the cut point, and its tree hash equals the daemon checkpoint's root across the store boundary)"
else
  bad child_commit_ancestry "(parents=$CG_PARENTS tree=$CG_TREE wanted [\"$C1\"] / $CG_ROOT)"
fi

repo_must "$INT_SOCK" merge-plan merge-plan \
  --workspace int-main --source remotes/sandbox/child-main
printf '%s\n' "$R_RAW" >"$OUT/merge-plan.json"
P_ID=$(rjq 'r["id"]'); P_KIND=$(rjq 'r["kind"]'); P_STATUS=$(rjq 'r["status"]')
P_BASE=$(rjq 'r["base"]'); P_OURS=$(rjq 'r["ours"]'); P_THEIRS=$(rjq 'r["theirs"]')
P_CONFLICTS=$(rjq 'len(r["conflicts"])')
if [[ $P_KIND = "merge" && $P_STATUS = "ready" && $P_BASE = "$C1" \
      && $P_OURS = "$C2" && $P_THEIRS = "$CG" && $P_CONFLICTS = "0" ]]; then
  ok merge_plan_is_real_merge "(plan ${P_ID:0:8}…: kind=merge (NOT fast_forward/up_to_date), ready, base=C1 ${C1:0:8}… ours=C2 ${C2:0:8}… theirs=CG ${CG:0:8}…, 0 conflicts)"
else
  bad merge_plan_is_real_merge "(kind=$P_KIND status=$P_STATUS base=$P_BASE ours=$P_OURS theirs=$P_THEIRS conflicts=$P_CONFLICTS)"
  die_run "merge plan is not the expected real merge"
fi

repo_must "$INT_SOCK" merge-commit merge-commit --plan "$P_ID" \
  --agent host-integration --task sandbox-merge --turn 4 --tool-call gate31-mixed-sandbox
M=$(rjq 'r["commit"]')
WANT_PARENTS=$(python3 -c 'import json, sys; print(json.dumps(sorted([sys.argv[1], sys.argv[2]])))' "$C2" "$CG")
repo_must "$INT_SOCK" status-after-merge status --workspace int-main
MAIN_HEAD=$(rjq 'r["head"]')
repo_must "$INT_SOCK" show-merged show --target "$M"
M_PARENTS=$(rjq 'sorted(r["commit"]["commit"]["parents"])')
if [[ ${#M} = 64 && $M != "$C2" && $M != "$CG" && $MAIN_HEAD = "$M" && $M_PARENTS = "$WANT_PARENTS" ]]; then
  ok merge_commit_two_parents "(merge commit M=${M:0:8}… published; parents == [C2, CG] exactly; main head == M)"
else
  bad merge_commit_two_parents "(M=$M head=$MAIN_HEAD parents=$M_PARENTS wanted $WANT_PARENTS)"
  die_run "merge commit ancestry wrong"
fi

repo_must "$INT_SOCK" log-main log --workspace int-main --limit 32
HISTORY=$(rjq '[c["id"] for c in r["commits"]]')
HIST_OK=1
for want in "$M" "$C2" "$C1" "$C0" "$CG"; do
  python3 -c 'import sys, json; sys.exit(0 if json.loads(sys.argv[1]).count(sys.argv[2]) == 1 else 1)' \
    "$HISTORY" "$want" || HIST_OK=0
done
if [[ $HIST_OK = 1 ]]; then
  ok history_complete "(log walks the joined history, each exactly once: M, C2, C1, C0, CG)"
else
  bad history_complete "(log=$HISTORY)"
fi
repo_must "$INT_SOCK" ckpt-int-3 checkpoint

# =================================================================================
# Phase 5 — host-side merged-tree verification
# =================================================================================
# The merged tree's guest files are owned 0:0 (the guest wrote them as root
# through virtiofs). Materializing them into a host directory as uid 1000
# fails BY DESIGN: the materializer refuses to write entries whose ownership
# it cannot reproduce ("cannot preserve ownership 0:0 ... Operation not
# permitted"). The merged tree is therefore verified two ways that do not
# cross that boundary: (a) entry-level hash lineage through `show` (the merge
# must reference each lineage's exact blobs), and (b) in-guest byte reads in
# Phase 6. The host lineage itself materializes fine (entries are 1000:1000,
# the run's own uid) and is byte-compared below.
log "Phase 5: host-side merged-tree verification (entry hashes + host lineage)"
repo_must "$INT_SOCK" show-merged show --target "$M"
repo_must "$INT_SOCK" show-c1-lineage show --target "$C1"
repo_must "$INT_SOCK" show-c2-lineage show --target "$C2"
repo_must "$INT_SOCK" show-cg-lineage show --target "$CG"
MERGE_CHK=$(python3 -c 'import sys, json
def entries(path):
    d = json.load(open(path))["result"]
    return {e["path"]: e for e in d["entries"]}
m  = entries(sys.argv[1])
c1 = entries(sys.argv[2])
c2 = entries(sys.argv[3])
cg = entries(sys.argv[4])
myuid = int(sys.argv[5])
want = {
    "/base.txt":       (c1["/base.txt"],       myuid),
    "/readme.md":      (c1["/readme.md"],      myuid),
    "/host-edit-1.txt": (c1["/host-edit-1.txt"], myuid),
    "/host-edit-2.txt": (c2["/host-edit-2.txt"], myuid),
    "/guest-note.txt": (cg["/guest-note.txt"], 0),
    "/guest/nested.txt": (cg["/guest/nested.txt"], 0),
}
bad = []
for p, (src, uid) in want.items():
    e = m.get(p)
    if e is None:
        bad.append(p + ":missing"); continue
    if e["hash"] != src["hash"]:
        bad.append(p + ":hash-diverged")
    if e["kind"] != "blob":
        bad.append(p + ":kind=" + e["kind"])
    if e["uid"] != uid:
        bad.append(p + ":uid=%d" % e["uid"])
extra = [p for p in m if p not in want and m[p]["kind"] != "tree"]
if extra:
    bad.append("extra:" + ",".join(sorted(extra)))
print("OK" if not bad else ";".join(bad))' \
  "$OUT/show-merged.json" "$OUT/show-c1-lineage.json" \
  "$OUT/show-c2-lineage.json" "$OUT/show-cg-lineage.json" "$(id -u)")
if [[ $MERGE_CHK = "OK" ]]; then
  ok merged_entry_hashes "(show M: exactly the 6 merged paths, each referencing its lineage's exact blob — base/readme/host-edit-1 from C1, host-edit-2 from C2, guest files from CG; ownership preserved in the tree (host files uid=$(id -u), guest files uid=0))"
else
  bad merged_entry_hashes "($MERGE_CHK)"
fi

mkdir -p "$OUT/int/verify-hostline"
repo_must "$INT_SOCK" ws-verify-hostline workspace-create \
  --workspace verify-hostline --branch verify/hostline --from "$C2" \
  --root "$OUT/int/verify-hostline"
HOST_OK=1; HOST_WHY=""
for f in base.txt readme.md host-edit-1.txt host-edit-2.txt; do
  cmp -s "$OUT/int/verify-hostline/$f" "$OUT/expect/$f" || { HOST_OK=0; HOST_WHY="$HOST_WHY $f"; }
done
if [[ $HOST_OK = 1 ]]; then
  ok host_lineage_materialization "(the host lineage (C2, all entries 1000:1000) materializes into a fresh host dir: base(v1), readme, host-edit-1, host-edit-2 byte-identical)"
else
  bad host_lineage_materialization "(mismatched:$HOST_WHY)"
fi

# =================================================================================
# Phase 6 — a fresh store + fresh VM started from the integration commit
# =================================================================================
log "Phase 6: new store + new VM from the integration merge commit"
start_authority finalprep "$OUT/final/store" "$OUT/final/sock"
FINAL_SOCK=$OUT/final/sock
FINAL_PREP_PID=$LAST_AUTH_PID
repo_must "$FINAL_SOCK" fetch-final fetch \
  --source-store "$OUT/int/store" --source-ref main \
  --remote-ref remotes/integration/main
FETCHED_M=$(rjq 'r["commit"]')
[[ $FETCHED_M = "$M" ]] || die_run "final fetch brought $FETCHED_M, wanted M=$M"
ok final_fetch_merge_commit "(new store fetched the integration merge READ-ONLY: commit == M)"
repo_must "$FINAL_SOCK" ws-create-final workspace-create \
  --workspace final-main --branch main --from "$M"
repo_must "$FINAL_SOCK" status-final status --workspace final-main
FINAL_HEAD=$(rjq 'r["head"]')
[[ $FINAL_HEAD = "$M" ]] || die_run "final main head is $FINAL_HEAD, wanted M"
ok final_main_at_merge "(final branch main CAS-published at M (status head == M))"
repo_must "$FINAL_SOCK" ckpt-finalprep checkpoint
shutdown_authority finalprep "$FINAL_SOCK" "$FINAL_PREP_PID"
forget_pid "$FINAL_PREP_PID"

mkdir -p "$OUT/final/cache"
write_cfg "$OUT/final/cfg.json" "$OUT/final/store" "$OUT/final/cache"
cp "$P0/boot.rafs" "$OUT/final/boot.rafs"
start_virtiofs final "$OUT/final/cfg.json" "$OUT/final/boot.rafs"
FINAL_NY=$LAST_NY_PID
api_call "$OUT/final/api.sock" GET /api/v2/agentvfs/status
F_COMMIT=$(python3 -c 'import sys, json; print(json.loads(sys.stdin.read()).get("commit") or "")' <<<"$RESP_BODY")
if [[ $RESP_CODE = 200 && $F_COMMIT = "$M" ]]; then
  ok final_daemon_serves_merge "(new daemon status at mount: commit == M ${M:0:8}… — a fresh sandbox starts at the merged commit)"
else
  bad final_daemon_serves_merge "(status HTTP $RESP_CODE commit=$F_COMMIT wanted M)"
  die_run "final daemon does not serve the merge commit"
fi

prep_irfs final
cat > "$OUT/irfs-final/init" <<INIT
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo MIXED_FINAL_MOUNT_FAILED; reboot -f; exec /bin/sh; }
echo MIXED_FINAL_MOUNT_OK
V=/mnt/vfs
FINAL_OK=1
for spec in "base.txt:$BASE_V1" "readme.md:$README_V0" "host-edit-1.txt:$HOST1_V" \
            "host-edit-2.txt:$HOST2_V" "guest-note.txt:$GNOTE_V" "guest/nested.txt:$GNEST_V"; do
  p=\${spec%%:*}
  want=\${spec#*:}
  got=\$(cat \$V/\$p 2>/dev/null)
  if [ "\$got" = "\$want" ]; then
    echo "MIXED_FINAL_OK \$p"
  else
    echo "MIXED_FINAL_FAIL \$p got='\$got'"
    FINAL_OK=0
  fi
done
if [ "\$FINAL_OK" = "1" ]; then
  echo MIXED_FINAL_ALL_OK
else
  echo MIXED_FINAL_SOME_FAILED
fi
echo MIXED_FINAL_DONE
reboot -f
exec /bin/sh
INIT
pack_initramfs final

start_fc final "$OUT/initramfs-final.cpio.gz"
wait_grep "$LAST_FC_GLOG" MIXED_FINAL_DONE 90 \
  || { grep -aE "MIXED_FINAL" "$LAST_FC_GLOG" >&2 || true; tail -20 "$LAST_FC_GLOG" >&2
       die_run "final guest never finished; $LAST_FC_GLOG"; }
N_OK=$(grep -ac '^MIXED_FINAL_OK ' "$LAST_FC_GLOG" || true)
if grep -q MIXED_FINAL_MOUNT_OK "$LAST_FC_GLOG"; then
  ok vm_final_boot "(second cold FC/KVM boot off the new store)"
else
  bad vm_final_boot "($(grep -aoE 'MIXED_FINAL_[A-Z0-9_]+' "$LAST_FC_GLOG" | sort -u | tr '\n' ' '))"
fi
if grep -q MIXED_FINAL_ALL_OK "$LAST_FC_GLOG" && [[ $N_OK -ge 6 ]]; then
  ok guest_reads_merged_tree "(in-guest: all 6 merged-tree files byte-identical — base(v1), readme, host-edit-1, host-edit-2, guest-note, guest/nested — host and sandbox lineages readable through one real virtiofs mount)"
else
  bad guest_reads_merged_tree "($(grep -aE 'MIXED_FINAL_(FAIL|OK) ' "$LAST_FC_GLOG" | sort -u | tr '\n' ' '))"
fi

teardown_cell "$FINAL_NY" "$LAST_FC_PID"

repo_must "$INT_SOCK" shutdown-int shutdown
for _ in $(seq 100); do
  kill -0 "$INT_PID" 2>/dev/null || { wait "$INT_PID" 2>/dev/null || true; break; }
  sleep 0.1
done
forget_pid "$INT_PID"

# =================================================================================
# Phase 7 — hygiene: this run left nothing behind
# =================================================================================
STRAY=""
for p in /proc/[0-9]*; do
  cmd=$(tr '\0' ' ' <"$p/cmdline" 2>/dev/null || true)
  case "$cmd" in
    "$OUT"*|*" $OUT/"*|*" $OUT")
      case "$cmd" in
        *nydusd*|*firecracker*|*agentvfs-repo*) STRAY="$STRAY ${p#/proc/}" ;;
      esac ;;
  esac
done
if [[ -z $STRAY ]]; then
  ok no_stray_processes "(no nydusd/firecracker/agentvfs-repo process still references $OUT)"
else
  bad no_stray_processes "(stray pids:$STRAY)"
fi

# =================================================================================
# Evidence boundary
# =================================================================================
echo
echo "SCOPE: real mixed cell — one integration authority + one sandbox VM"
echo "SCOPE: (virtiofs vhost-user + Firecracker/KVM) + one fresh VM off the merged"
echo "SCOPE: commit; cold starts only; one child; no performance matrix, no"
echo "SCOPE: memsnap/runtime transfer, no conflict-resolution path, no concurrent"
echo "SCOPE: writers on one store. Process-level authority evidence lives in"
echo "SCOPE: scripts/gate31-repository-process.sh; neither gate alone completes M1."

if summary; then exit 0; else exit 1; fi
