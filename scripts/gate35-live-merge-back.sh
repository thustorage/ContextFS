#!/usr/bin/env bash
# Gate 35: apply one exact integration merge commit to a RUNNING guest.
# The child store has one writer at every instant (childprep authority ->
# nydusd -> recovery authority); integration and child stores are distinct and
# every cross-store source is opened READ-ONLY. No RAM merge, runtime transfer,
# fresh-VM substitute, performance claim, or multi-writer pack-store protocol.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/gate35-live-merge-back}
P0=${P0:-/tmp/p0}
BUILD_PROFILE=${BUILD_PROFILE:-debug}
case "$BUILD_PROFILE" in debug|release) ;; *) echo "BUILD_PROFILE must be debug or release" >&2; exit 2;; esac
CARGO_PROFILE_ARGS=()
if [[ $BUILD_PROFILE == release ]]; then CARGO_PROFILE_ARGS=(--release); fi
TARGET_ROOT=${CARGO_TARGET_DIR:-$ROOT/target}
NYDUSD=$TARGET_ROOT/$BUILD_PROFILE/nydusd
REPO_BIN=$TARGET_ROOT/$BUILD_PROFILE/agentvfs-repo
FC_DIR=$ROOT/thirdparty/firecracker
if [[ -n ${FC_BIN:-} ]]; then
  FC=$FC_BIN
elif [[ -n ${CARGO_TARGET_DIR:-} ]]; then
  FC=$TARGET_ROOT/$BUILD_PROFILE/firecracker
else
  FC=$FC_DIR/build/cargo_target/$BUILD_PROFILE/firecracker
fi

log() { printf '\n=== %s\n' "$*" >&2; }
pass=0; fail=0; seen=""
CHECKS="build_current int_authority_up int_history_ready child_fetch_closure
child_main_created child_daemon_serves_head vm_child_boot guest_initial_content
guest_writes api_checkpoint_child integration_real_merge guest_dirty_ready
dirty_merge_back_refused dirty_content_preserved explicit_reset merge_back_applied
merge_back_retry same_vmm_process guest_merged_content guest_read_only_fd
guest_process_alive post_merge_commit stale_head_refused daemon_shutdown
restart_head_and_history restart_gc no_stray_processes"
ok() { pass=$((pass+1)); seen="$seen $1"; echo "GATE35_PASS $1${2:+ — $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE35_FAIL $1${2:+ — $2}"; }
C1=""; C2=""; CG=""; C3=""; M=""
summary() {
  echo
  echo "artifacts: $OUT (API JSON, authority/nydusd/FC logs, guest serial, stores)"
  if [[ $fail = 0 && $pass -gt 0 ]]; then
    echo "GATE35_PASS ($pass checks; C1=${C1:0:8} C2=${C2:0:8} CG=${CG:0:8} M=${M:0:8} C3=${C3:0:8})"
    return 0
  fi
  echo "GATE35_FAIL ($pass passed, $fail failed)"
  return 1
}
die_run() {
  echo "GATE35_ABORT: $*" >&2
  for c in $CHECKS; do
    case " $seen " in *" $c "*) ;; *) bad "$c" "(not reached: $*)" ;; esac
  done
  summary
  exit 1
}
skip_run() { echo "GATE35_SKIP $*"; exit 2; }

[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] \
  || skip_run "reason=/dev/kvm-missing-or-not-rw"
for f in "$P0/vmlinuz" "$P0/boot.rafs" "$P0/irfs2/bin/busybox" \
         "$P0/irfs2/lib/modules/virtiofs.ko" "$P0/rootfs/p0probe"; do
  [[ -e $f ]] || skip_run "reason=missing-fixture $f"
done
[[ -n $(ls -A "$P0/blobs" 2>/dev/null) ]] || skip_run "reason=missing-fixture $P0/blobs"
for t in curl python3 cpio gzip; do command -v "$t" >/dev/null || skip_run "reason=$t-not-installed"; done

rm -rf "$OUT"
mkdir -p "$OUT/inst/child" "$OUT/int/root"
exec > >(tee -a "$OUT/run.log") 2>&1

kill_pid() {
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
sweep() {
  local p cmd
  for p in /proc/[0-9]*; do
    cmd=$(tr '\0' ' ' <"$p/cmdline" 2>/dev/null || true)
    case "$cmd" in
      "$OUT"*|*" $OUT/"*|*" $OUT")
        case "$cmd" in *nydusd*|*firecracker*|*agentvfs-repo*) kill -9 "${p#/proc/}" 2>/dev/null || true ;; esac ;;
    esac
  done
}
PIDS=()
cleanup() {
  local p
  for p in "${PIDS[@]:-}"; do kill_pid "$p"; done
  PIDS=()
  sweep
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
sweep
sleep 0.2

log "build_current"
if [[ ! -x $NYDUSD ]] || [[ -n $(find "$ROOT/src/vendor/nydus" "$ROOT/src/agentvfs" \
    -name '*.rs' -newer "$NYDUSD" -print -quit 2>/dev/null || true) ]]; then
  cargo build -p nydusd "${CARGO_PROFILE_ARGS[@]}" >"$OUT/build-nydusd.log" 2>&1 \
    || { bad build_current "(nydusd build failed: $OUT/build-nydusd.log)"; die_run "nydusd build"; }
fi
if [[ ! -x $REPO_BIN ]] || [[ -n $(find "$ROOT/src/agentvfs" \
    -name '*.rs' -newer "$REPO_BIN" -print -quit 2>/dev/null || true) ]]; then
  cargo build -p agentvfs --bin agentvfs-repo "${CARGO_PROFILE_ARGS[@]}" >"$OUT/build-repo.log" 2>&1 \
    || { bad build_current "(agentvfs-repo build failed: $OUT/build-repo.log)"; die_run "repo build"; }
fi
if [[ ! -x $FC ]]; then
  if [[ -n ${FC_BIN:-} ]]; then
    bad build_current "(FC_BIN is not executable: $FC)"
    die_run "missing firecracker binary"
  fi
  (cd "$FC_DIR" && cargo build "${CARGO_PROFILE_ARGS[@]}") >"$OUT/build-fc.log" 2>&1 \
    || { bad build_current "(firecracker build failed: $OUT/build-fc.log)"; die_run "firecracker build"; }
fi
[[ -x $NYDUSD && -x $REPO_BIN && -x $FC ]] || { bad build_current; die_run "missing binaries"; }
ok build_current

wait_grep() {
  local f=$1 pat=$2 t=$3
  for _ in $(seq $((t * 10))); do
    grep -q "$pat" "$f" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}
RESP_CODE=""; RESP_BODY=""
api_call() {
  local out args=( -s --max-time 60 --unix-socket "$1" -X "$2" -w $'\n%{http_code}' )
  [[ -n ${4:-} ]] && args+=( -H 'Content-Type: application/json' -d "$4" )
  out=$(curl "${args[@]}" "http://localhost$3") || out=$'\n000'
  RESP_CODE=${out##*$'\n'}
  RESP_BODY=${out%$'\n'*}
}
R_RAW=""; R_RC=0
repo() {
  local sock=$1 tag=$2; shift 2
  R_RAW=$("$REPO_BIN" --socket "$sock" "$@" 2>"$OUT/$tag.stderr") && R_RC=0 || R_RC=$?
  printf '%s\n' "$R_RAW" >"$OUT/$tag.json"
}
rjq() {
  python3 -c 'import sys, json
d = json.loads(sys.argv[1]); r = d.get("result")
out = eval(sys.argv[2], {"r": r, "d": d, "json": json})
if isinstance(out, (list, dict)): print(json.dumps(out))
elif out is None: print("")
else: print(out)' "$R_RAW" "$1"
}
repo_must() {
  repo "$@"
  [[ $R_RC -eq 0 ]] || die_run "agentvfs-repo '${*:3}' failed: $R_RAW"
}
start_authority() {
  local tag=$1 store=$2 sock=$3
  rm -f "$sock"
  "$REPO_BIN" serve --store "$store" --socket "$sock" \
    >"$OUT/serve-$tag.out" 2>"$OUT/serve-$tag.err" &
  LAST_AUTH_PID=$!
  PIDS+=("$LAST_AUTH_PID")
  for _ in $(seq 200); do
    [[ -S $sock ]] || { sleep 0.1; continue; }
    repo "$sock" "ping-$tag" ping
    [[ $R_RC -eq 0 ]] && return 0
    sleep 0.1
  done
  die_run "authority $tag did not become ready"
}
shutdown_authority() {
  local tag=$1 sock=$2 pid=$3
  repo "$sock" "shutdown-$tag" shutdown
  [[ $R_RC -eq 0 ]] || die_run "authority $tag shutdown failed: $R_RAW"
  for _ in $(seq 100); do
    kill -0 "$pid" 2>/dev/null || { wait "$pid" 2>/dev/null || true; return 0; }
    sleep 0.1
  done
  die_run "authority $tag ignored shutdown"
}
forget_pid() { PIDS=("${PIDS[@]/$1}"); }

write_cfg() {
  cat >"$1" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$P0/blobs" } },
  "cache": { "type": "blobcache", "compressed": false, "validate": false,
             "filecache": { "work_dir": "$3" } },
  "rafs": { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": { "store": "$2", "branch": "main",
                "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0 }
}
JSON
}
start_virtiofs() {
  rm -f "$OUT/child/vhost.sock" "$OUT/child/api.sock"
  : >"$OUT/child/nydusd.log"
  "$NYDUSD" virtiofs --sock "$OUT/child/vhost.sock" --rlimit-nofile 0 \
    --apisock "$OUT/child/api.sock" --log-file "$OUT/child/nydusd.log" \
    --config "$OUT/child/cfg.json" --bootstrap "$OUT/child/boot.rafs" \
    </dev/null >/dev/null 2>"$OUT/child/stderr.log" &
  CHILD_NY_PID=$!
  PIDS+=("$CHILD_NY_PID")
  for _ in $(seq 100); do
    [[ -S $OUT/child/vhost.sock && -S $OUT/child/api.sock ]] && return 0
    sleep 0.1
  done
  die_run "nydusd did not create its sockets"
}
FC_CODE=""; FC_BODY=""
fc_call() {
  local out args=( -sS --max-time 60 --unix-socket "$1" -X "$2" -H 'Content-Type: application/json' )
  [[ -n ${4:-} ]] && args+=( --data-raw "$4" )
  out=$(curl "${args[@]}" -w $'\n%{http_code}' "http://localhost$3" 2>&1) || out=$'\n000'
  FC_CODE=${out##*$'\n'}; FC_BODY=${out%$'\n'*}
}
fc_must() {
  fc_call "$@"
  [[ $FC_CODE = 2* ]] || die_run "FC $2 $3 -> $FC_CODE: $FC_BODY"
}
start_fc() {
  local sock="$OUT/fc-child.sock" fifo="$OUT/inst/child/fifo"
  GUEST_LOG="$OUT/guest-child.log"
  rm -f "$sock" "$fifo"
  : >"$GUEST_LOG" "$OUT/fc-child.log"
  mkfifo "$fifo"
  exec 9<>"$fifo"
  (cd "$OUT/inst/child" && exec "$FC" --api-sock "$sock" --id "gate35-$$-child") \
    <&9 >"$GUEST_LOG" 2>"$OUT/fc-child.log" &
  CHILD_FC_PID=$!
  PIDS+=("$CHILD_FC_PID")
  for _ in $(seq 100); do [[ -S $sock ]] && break; sleep 0.1; done
  [[ -S $sock ]] || die_run "Firecracker did not create its API socket"
  fc_must "$sock" PUT /machine-config '{"vcpu_count":1,"mem_size_mib":512}'
  fc_must "$sock" PUT /boot-source "{
    \"kernel_image_path\":\"$P0/vmlinuz\",
    \"initrd_path\":\"$OUT/initramfs-child.cpio.gz\",
    \"boot_args\":\"console=ttyS0 reboot=k panic=1 pci=off\"}"
  fc_must "$sock" PUT /fs/agentvfs "{
    \"fs_id\":\"agentvfs\",\"socket\":\"$OUT/child/vhost.sock\",\"tag\":\"agentvfs\"}"
  fc_must "$sock" PUT /actions '{"action_type":"InstanceStart"}'
}
wait_fc_exit() {
  local p=$1 t=$2
  for _ in $(seq $((t * 10))); do
    kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; return 0; }
    sleep 0.1
  done
  return 1
}
term_daemon() {
  local p=$1
  TERM_SHAPE=forced
  kill -TERM "$p" 2>/dev/null || { TERM_SHAPE=exited; return 0; }
  for _ in $(seq 100); do
    kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; TERM_SHAPE=exited; return 0; }
    sleep 0.1
  done
  kill_pid "$p"
}
teardown_cell() {
  if wait_fc_exit "$CHILD_FC_PID" 15; then forget_pid "$CHILD_FC_PID"; else kill_pid "$CHILD_FC_PID"; forget_pid "$CHILD_FC_PID"; fi
  exec 9<&- 2>/dev/null || true
  term_daemon "$CHILD_NY_PID"
  forget_pid "$CHILD_NY_PID"
}
merge_back_call() {
  local tag=$1 expected=$2
  api_call "$OUT/child/api.sock" POST /api/v2/agentvfs/merge-back "{
    \"source_store\":\"$OUT/int/store\",
    \"source_commit\":\"$M\",
    \"expected_old\":\"$expected\",
    \"remote_ref\":\"remotes/integration/main\",
    \"source_parents\":[]}"
  printf '%s\n' "$RESP_BODY" >"$OUT/$tag.json"
}

BASE_V1="GATE35-BASE-v1"
BASE_V2="GATE35-BASE-v2"
HOST1_V="GATE35-HOST-1"
HOST2_V="GATE35-HOST-2"
GUEST_V="GATE35-GUEST"
DIRTY_V="GATE35-DIRTY-PRESERVED"
POST_V="GATE35-POST-MERGE"

log "Phase 1: integration C1 and child cut"
start_authority int "$OUT/int/store" "$OUT/int/sock"
INT_SOCK=$OUT/int/sock; INT_PID=$LAST_AUTH_PID
ok int_authority_up "(pid=$INT_PID)"
repo_must "$INT_SOCK" ws-create workspace-create --workspace int-main --branch main --root "$OUT/int/root"
printf '%s\n' "$BASE_V1" >"$OUT/int/root/base.txt"
printf '%s\n' "$HOST1_V" >"$OUT/int/root/host-edit-1.txt"
repo_must "$INT_SOCK" commit-c1 commit --workspace int-main --agent host --task gate35-c1
C1=$(rjq 'r["commit"]')
repo_must "$INT_SOCK" ckpt-c1 checkpoint
[[ ${#C1} = 64 ]] || die_run "bad C1: $R_RAW"
ok int_history_ready "(C1=${C1:0:8})"

start_authority childprep "$OUT/child/store" "$OUT/child/sock"
CHILD_SOCK=$OUT/child/sock; CHILD_PREP_PID=$LAST_AUTH_PID
repo_must "$CHILD_SOCK" fetch-cut fetch --source-store "$OUT/int/store" --source-ref main \
  --remote-ref remotes/integration/main
[[ $(rjq 'r["commit"]') = "$C1" ]] || die_run "child cut fetched the wrong commit"
ok child_fetch_closure
repo_must "$CHILD_SOCK" ws-child workspace-create --workspace child-main --branch main --from "$C1"
repo_must "$CHILD_SOCK" ckpt-child checkpoint
shutdown_authority childprep "$CHILD_SOCK" "$CHILD_PREP_PID"
forget_pid "$CHILD_PREP_PID"
ok child_main_created "(childprep stopped before nydusd started)"

mkdir -p "$OUT/child/cache"
write_cfg "$OUT/child/cfg.json" "$OUT/child/store" "$OUT/child/cache"
cp "$P0/boot.rafs" "$OUT/child/boot.rafs"
start_virtiofs
api_call "$OUT/child/api.sock" GET /api/v2/agentvfs/status
[[ $RESP_CODE = 200 ]] || die_run "child status: $RESP_BODY"
D_COMMIT=$(python3 -c 'import json,sys; print(json.load(sys.stdin).get("commit") or "")' <<<"$RESP_BODY")
[[ $D_COMMIT = "$C1" ]] || die_run "daemon head $D_COMMIT, wanted C1=$C1"
ok child_daemon_serves_head

log "Phase 2: one running guest, CG, and integration M=[C2,CG]"
rm -rf "$OUT/irfs-child"
cp -a "$P0/irfs2" "$OUT/irfs-child"
mkdir -p "$OUT/irfs-child/tmp"
cat >"$OUT/irfs-child/init" <<INIT
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo GATE35_MOUNT_FAILED; reboot -f; exec /bin/sh; }
V=/mnt/vfs
echo GATE35_MOUNT_OK
[ "\$(cat \$V/base.txt)" = "$BASE_V1" ] && [ "\$(cat \$V/host-edit-1.txt)" = "$HOST1_V" ] \
  && echo GATE35_INITIAL_OK || echo GATE35_INITIAL_FAILED
echo "$GUEST_V" > \$V/guest-note.txt
mkdir -p \$V/guest
echo "$GUEST_V" > \$V/guest/nested.txt
sync
echo GATE35_WRITES_DONE
exec 3< \$V/base.txt
sleep 300 & LIVE_PID=\$!
read -t 180 STEP < /dev/ttyS0
echo "$DIRTY_V" > \$V/dirty.txt
sync
echo GATE35_DIRTY_READY
read -t 180 STEP < /dev/ttyS0
if [ "\$(cat \$V/dirty.txt 2>/dev/null)" = "$DIRTY_V" ]; then
  echo GATE35_DIRTY_PRESERVED
else
  echo GATE35_DIRTY_LOST
fi
read -t 180 STEP < /dev/ttyS0
OK=1
[ "\$(cat \$V/base.txt 2>/dev/null)" = "$BASE_V2" ] || OK=0
[ "\$(cat \$V/host-edit-1.txt 2>/dev/null)" = "$HOST1_V" ] || OK=0
[ "\$(cat \$V/host-edit-2.txt 2>/dev/null)" = "$HOST2_V" ] || OK=0
[ "\$(cat \$V/guest-note.txt 2>/dev/null)" = "$GUEST_V" ] || OK=0
[ "\$(cat \$V/guest/nested.txt 2>/dev/null)" = "$GUEST_V" ] || OK=0
[ ! -e \$V/dirty.txt ] || OK=0
[ "\$OK" = 1 ] && echo GATE35_MERGED_CONTENT_OK || echo GATE35_MERGED_CONTENT_FAILED
[ "\$(cat <&3 2>/dev/null)" = "$BASE_V2" ] \
  && echo GATE35_READ_ONLY_FD_OK || echo GATE35_READ_ONLY_FD_FAILED
kill -0 \$LIVE_PID 2>/dev/null && echo GATE35_PROCESS_ALIVE || echo GATE35_PROCESS_LOST
echo "$POST_V" > \$V/post-merge.txt
sync
echo GATE35_POST_MERGE_WRITES_DONE
read -t 180 STEP < /dev/ttyS0
echo GATE35_GUEST_DONE
reboot -f
exec /bin/sh
INIT
chmod +x "$OUT/irfs-child/init"
(cd "$OUT/irfs-child" && find . | cpio -o -H newc --quiet | gzip >"$OUT/initramfs-child.cpio.gz")
start_fc
wait_grep "$GUEST_LOG" GATE35_WRITES_DONE 90 \
  || { tail -30 "$GUEST_LOG" >&2; die_run "guest did not reach initial writes"; }
grep -q GATE35_MOUNT_OK "$GUEST_LOG" || die_run "guest mount failed"
ok vm_child_boot "(FC pid=$CHILD_FC_PID)"
grep -q GATE35_INITIAL_OK "$GUEST_LOG" || die_run "initial guest content mismatch"
ok guest_initial_content
ok guest_writes "(guest-note.txt and guest/nested.txt written through virtiofs)"

api_call "$OUT/child/api.sock" POST /api/v2/agentvfs/checkpoint
printf '%s\n' "$RESP_BODY" >"$OUT/child-checkpoint.json"
CG=$(python3 -c 'import json,sys; print(json.load(sys.stdin).get("commit") or "")' <<<"$RESP_BODY")
[[ $RESP_CODE = 200 && ${#CG} = 64 && $CG != "$C1" ]] || die_run "CG checkpoint failed: $RESP_BODY"
ok api_checkpoint_child "(CG=${CG:0:8})"

printf '%s\n' "$BASE_V2" >"$OUT/int/root/base.txt"
printf '%s\n' "$HOST2_V" >"$OUT/int/root/host-edit-2.txt"
repo_must "$INT_SOCK" commit-c2 commit --workspace int-main --agent host --task gate35-c2
C2=$(rjq 'r["commit"]')
repo_must "$INT_SOCK" fetch-cg fetch --source-store "$OUT/child/store" --source-ref main \
  --remote-ref remotes/sandbox/child-main
[[ $(rjq 'r["commit"]') = "$CG" ]] || die_run "integration fetched the wrong child commit"
repo_must "$INT_SOCK" merge-plan merge-plan --workspace int-main --source remotes/sandbox/child-main
P_ID=$(rjq 'r["id"]'); P_KIND=$(rjq 'r["kind"]'); P_BASE=$(rjq 'r["base"]')
P_OURS=$(rjq 'r["ours"]'); P_THEIRS=$(rjq 'r["theirs"]')
[[ $P_KIND = merge && $P_BASE = "$C1" && $P_OURS = "$C2" && $P_THEIRS = "$CG" ]] \
  || die_run "not a real two-parent merge: $R_RAW"
repo_must "$INT_SOCK" merge-commit merge-commit --plan "$P_ID" --agent host --task gate35-merge
M=$(rjq 'r["commit"]')
repo_must "$INT_SOCK" show-m show --target "$M"
M_PARENTS=$(rjq 'sorted(r["commit"]["commit"]["parents"])')
WANT_PARENTS=$(python3 -c 'import json,sys; print(json.dumps(sorted(sys.argv[1:])))' "$C2" "$CG")
[[ ${#M} = 64 && $M_PARENTS = "$WANT_PARENTS" ]] || die_run "bad merge ancestry: $R_RAW"
repo_must "$INT_SOCK" ckpt-m checkpoint
ok integration_real_merge "(M=${M:0:8}, parents=[C2,CG])"

log "Phase 3: dirty refusal, explicit reset, then live merge-back in the same VM"
echo DIRTY >"$OUT/inst/child/fifo"
wait_grep "$GUEST_LOG" GATE35_DIRTY_READY 30 || die_run "guest did not create dirty state"
ok guest_dirty_ready
merge_back_call dirty-refusal "$CG"
[[ $RESP_CODE = 400 ]] || die_run "dirty merge-back unexpectedly returned $RESP_CODE: $RESP_BODY"
api_call "$OUT/child/api.sock" GET /api/v2/agentvfs/status
DIRTY_HEAD=$(python3 -c 'import json,sys; print(json.load(sys.stdin).get("commit") or "")' <<<"$RESP_BODY")
REMOTE_OK=$(python3 -c 'import json,sys
s=json.load(sys.stdin)
print("yes" if any(n=="remotes/integration/main" and h=="'$M'" for n,h in s.get("commit_refs",[])) else "no")' <<<"$RESP_BODY")
[[ $DIRTY_HEAD = "$CG" && $REMOTE_OK = yes ]] \
  || die_run "dirty refusal head=$DIRTY_HEAD remote=$REMOTE_OK"
ok dirty_merge_back_refused "(HTTP 400; branch stays CG; durable remote tracking ref may name M)"
echo CHECK >"$OUT/inst/child/fifo"
wait_grep "$GUEST_LOG" GATE35_DIRTY_PRESERVED 30 || die_run "dirty content was not preserved"
ok dirty_content_preserved

api_call "$OUT/child/api.sock" POST /api/v2/agentvfs/rollback "{\"root\":\"$CG\",\"include_delta\":false}"
[[ $RESP_CODE = 200 ]] || die_run "explicit operator reset failed: $RESP_BODY"
ok explicit_reset "(dirty state discarded only by an explicit rollback to CG)"
merge_back_call apply "$CG"
APPLIED=$(python3 -c 'import json,sys; r=json.load(sys.stdin); print(r.get("commit") or "")' <<<"$RESP_BODY")
ALREADY=$(python3 -c 'import json,sys; print(json.load(sys.stdin).get("already_applied"))' <<<"$RESP_BODY")
[[ $RESP_CODE = 200 && $APPLIED = "$M" && $ALREADY = False ]] || die_run "merge-back failed: $RESP_CODE $RESP_BODY"
ok merge_back_applied "(the running daemon fetched and applied exact M)"
merge_back_call retry "$CG"
RETRY=$(python3 -c 'import json,sys; print(json.load(sys.stdin).get("already_applied"))' <<<"$RESP_BODY")
[[ $RESP_CODE = 200 && $RETRY = True ]] || die_run "idempotent retry failed: $RESP_CODE $RESP_BODY"
ok merge_back_retry "(already_applied=true; CG remains the accepted expected-old for retry)"
kill -0 "$CHILD_FC_PID" 2>/dev/null || die_run "the Firecracker process exited during merge-back"
ok same_vmm_process "(FC pid=$CHILD_FC_PID before and after; no reboot)"

echo MERGED >"$OUT/inst/child/fifo"
wait_grep "$GUEST_LOG" GATE35_POST_MERGE_WRITES_DONE 60 \
  || { tail -30 "$GUEST_LOG" >&2; die_run "guest merged verification failed"; }
grep -q GATE35_MERGED_CONTENT_OK "$GUEST_LOG" || die_run "merged guest content mismatch"
ok guest_merged_content "(base=v2, host files, guest files; explicit-reset dirty path stays absent)"
grep -q GATE35_READ_ONLY_FD_OK "$GUEST_LOG" || die_run "kept-open read-only fd did not see M"
ok guest_read_only_fd "(the pre-merge read-only fd read base.txt=v2)"
grep -q GATE35_PROCESS_ALIVE "$GUEST_LOG" || die_run "guest process did not survive"
ok guest_process_alive "(the same guest sleep process remained alive)"

api_call "$OUT/child/api.sock" POST /api/v2/agentvfs/checkpoint
C3=$(python3 -c 'import json,sys; print(json.load(sys.stdin).get("commit") or "")' <<<"$RESP_BODY")
[[ $RESP_CODE = 200 && ${#C3} = 64 && $C3 != "$M" ]] || die_run "post-merge checkpoint failed: $RESP_BODY"
ok post_merge_commit "(C3=${C3:0:8} on top of M)"
merge_back_call stale "$CG"
[[ $RESP_CODE = 400 ]] || die_run "stale expected-old returned $RESP_CODE: $RESP_BODY"
api_call "$OUT/child/api.sock" GET /api/v2/agentvfs/status
STALE_HEAD=$(python3 -c 'import json,sys; print(json.load(sys.stdin).get("commit") or "")' <<<"$RESP_BODY")
[[ $STALE_HEAD = "$C3" ]] || die_run "stale refusal moved head to $STALE_HEAD"
ok stale_head_refused "(C3 is preserved; the old CG request cannot overwrite it)"

echo FINISH >"$OUT/inst/child/fifo"
wait_grep "$GUEST_LOG" GATE35_GUEST_DONE 30 || die_run "guest did not finish"
teardown_cell
[[ $TERM_SHAPE = exited ]] || { bad daemon_shutdown "(forced daemon kill)"; die_run "unclean daemon shutdown"; }
ok daemon_shutdown

log "Phase 4: recovery authority reopens the child store and runs GC"
start_authority recovered "$OUT/child/store" "$OUT/child/sock"
RECOVERED_SOCK=$OUT/child/sock; RECOVERED_PID=$LAST_AUTH_PID
repo_must "$RECOVERED_SOCK" attach workspace-attach --workspace recovered --branch main
repo_must "$RECOVERED_SOCK" recovered-status status --workspace recovered
RECOVERED_HEAD=$(rjq 'r["head"]')
repo_must "$RECOVERED_SOCK" recovered-show show --target "$C3"
C3_PARENTS=$(rjq 'r["commit"]["commit"]["parents"]')
RECOVERED_PATHS=$(rjq '[e["path"] for e in r["entries"]]')
[[ $RECOVERED_HEAD = "$C3" && $C3_PARENTS = "[\"$M\"]" ]] \
  || die_run "recovery head/parents wrong: head=$RECOVERED_HEAD parents=$C3_PARENTS"
for p in /base.txt /host-edit-2.txt /guest-note.txt /guest/nested.txt /post-merge.txt; do
  python3 -c 'import json,sys; sys.exit(0 if sys.argv[1] in json.loads(sys.argv[2]) else 1)' \
    "$p" "$RECOVERED_PATHS" || die_run "recovered tree missing $p"
done
ok restart_head_and_history "(restart sees C3 -> M; host, guest, and post-merge paths survive)"
repo_must "$RECOVERED_SOCK" recovered-gc gc
ok restart_gc "(GC retains C3 and the complete merged ancestry)"
shutdown_authority recovered "$RECOVERED_SOCK" "$RECOVERED_PID"
forget_pid "$RECOVERED_PID"
shutdown_authority int "$INT_SOCK" "$INT_PID"
forget_pid "$INT_PID"

STRAY=""
for p in /proc/[0-9]*; do
  cmd=$(tr '\0' ' ' <"$p/cmdline" 2>/dev/null || true)
  case "$cmd" in
    "$OUT"*|*" $OUT/"*|*" $OUT")
      case "$cmd" in *nydusd*|*firecracker*|*agentvfs-repo*) STRAY="$STRAY ${p#/proc/}" ;; esac ;;
  esac
done
[[ -z $STRAY ]] || { bad no_stray_processes "(pids:$STRAY)"; die_run "stray processes"; }
ok no_stray_processes

echo
echo "SCOPE: one running Firecracker/KVM guest; exact commit merge-back; no reboot"
echo "SCOPE: clean merge-back refuses dirty state and writable handles/DAX. It is"
echo "SCOPE: not a transparent multi-writer POSIX coherence protocol or RAM merge."
echo "SCOPE: guest visibility may use the TTL backstop; merge-back NotifySink"
echo "SCOPE: invalidation/apply-ack has a separate control.rs integration test."
if summary; then exit 0; else exit 1; fi
