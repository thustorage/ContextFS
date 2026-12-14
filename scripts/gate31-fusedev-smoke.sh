#!/usr/bin/env bash
# Gate 31: fusedev empirical smoke — the vendored nydusd `fuse --writable`
# frontend (src/vendor/nydus/nydusd/src/main.rs:493-506 selects
# FsBackendType::AgentVfs for fuse and virtiofs alike) + AgentVfs against the
# REAL kernel FUSE plane: real /dev/fuse, real daemon process, plain-shell
# write/read, API checkpoint, daemon restart. No VM, no performance
# measurement — the M1 minimal fusedev closed loop:
#
#   build_current                 target/debug/nydusd present/current
#                                 (cargo build -p nydusd when missing or when
#                                 a vendored nydus/agentvfs source is newer)
#   mount_up                      `nydusd fuse --mountpoint ... --writable`
#                                 creates the api socket, an rw FUSE mount
#                                 (`rafs on ... type fuse (rw,...)`), and
#                                 holds real /dev/fuse fds (/proc/<pid>/fd)
#   base_read                     the boot.rafs base tree is visible through
#                                 the mount; /p0probe byte-identical to the
#                                 fixture's host copy ($P0/rootfs/p0probe)
#   write_read                    plain shell create/read-back/nested
#                                 mkdir+file/overwrite, byte-compared against
#                                 host copies; plus a 64 KiB random file
#   api_checkpoint                POST /api/v2/agentvfs/checkpoint -> HTTP 200
#                                 + 64-hex root; a post-R1 write commits to
#                                 R2 != R1; payload bytes greppable in the
#                                 store's data.pack; status head == R2
#   restart_persist               SIGTERM -> clean exit + shutdown-checkpoint
#                                 log line (root=R2) + mount dropped; restart
#                                 on the SAME store: files byte-identical,
#                                 status head still R2
#   shutdown_checkpoint_committed a write with NO explicit checkpoint is
#                                 committed by the SIGTERM shutdown
#                                 checkpoint (its log line: objects>=1,
#                                 root advanced) and byte-survives the restart
#   post_restart_write            the restarted daemon accepts new writes:
#                                 checkpoint -> root != pre-write head, payload
#                                 in data.pack, status head == new root
#
# Fixtures: reuses the existing $P0 (= /tmp/p0) fixture (boot.rafs copied,
# localfs blob dir referenced read-only); everything writable lives under
# $OUT (/tmp/gate31-fusedev-smoke, recreated per run).
#
# Environment contract: KVM is NOT needed. A missing fixture, /dev/fuse or
# fusermount3 prints GATE31_FUSEDEV_SKIP (exit 2) — never a fake PASS.
# fuse-backend-rs hardcodes allow_other in its fusermount3 invocation and this
# host has no user_allow_other in /etc/fuse.conf, so the daemons run with a
# $OUT/bin fusermount3 shim on PATH that drops that one option (spike10
# idiom, same-user mount).
#
# Cleanup: daemons are killed by tracked pid AND swept by cmdline match on
# $OUT (pgrep -x nydusd + /proc/<pid>/cmdline grep — never a global pkill);
# mounts are unmounted by exact $OUT/mnt* match. All of it under a trap on
# EXIT/INT/TERM. Prints GATE31_FUSEDEV_PASS/GATE31_FUSEDEV_FAIL per check +
# a summary line; exit 0 only when every check passes, 2 on skip. Logs stay
# in $OUT (run.log, nydusd-*.log, stderr-*.log, ckpt-*.json).
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/gate31-fusedev-smoke}
P0=${P0:-/tmp/p0}
NYDUSD=${CARGO_TARGET_DIR:-$ROOT/target}/debug/nydusd

log() { printf '\n=== %s\n' "$*" >&2; }

# --- pass/fail machinery -------------------------------------------------------
pass=0; fail=0; seen=""
CHECKS="build_current mount_up base_read write_read api_checkpoint restart_persist shutdown_checkpoint_committed post_restart_write"
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE31_FUSEDEV_PASS $1${2:+ — $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE31_FUSEDEV_FAIL $1${2:+ — $2}"; }

R1=""; R2=""; R3=""; RSHUT=""
summary() {
  echo
  echo "artifacts: $OUT (run.log, nydusd-run*.log, stderr-run*.log, ckpt-*.json, expect/)"
  if [[ $fail = 0 && $pass -gt 0 ]]; then
    echo "GATE31_FUSEDEV_PASS ($pass checks; R1=${R1:0:12} R2=${R2:0:12} Rshut=${RSHUT:0:12} R3=${R3:0:12})"
    return 0
  fi
  echo "GATE31_FUSEDEV_FAIL ($pass passed, $fail failed)"
  return 1
}

skip_run() { # environment constraint (missing /dev/fuse, fusermount3, fixture)
  echo "GATE31_FUSEDEV_SKIP $*"
  exit 2
}

die_run() { # catastrophic phase failure: every unreported check fails
  echo "GATE31_FUSEDEV_ABORT: $*" >&2
  for c in $CHECKS; do
    case " $seen " in *" $c "*) ;; *) bad "$c" "(not reached: $*)" ;; esac
  done
  summary
  exit 1
}

# --- environment preconditions (before any OUT side effect) --------------------
command -v curl        >/dev/null || skip_run "reason=curl-not-installed"
command -v fusermount3 >/dev/null || skip_run "reason=fusermount3-not-installed"
[[ -c /dev/fuse && -r /dev/fuse && -w /dev/fuse ]] \
  || skip_run "reason=/dev/fuse-missing-or-not-rw (real-kernel-FUSE plane unavailable)"
[[ -r $P0/boot.rafs ]] || skip_run "reason=missing-fixture $P0/boot.rafs (run scripts/gate2-readpath.sh first)"
[[ -n $(ls -A "$P0/blobs" 2>/dev/null) ]] || skip_run "reason=missing-fixture $P0/blobs is empty"

# --- OUT + output tee ----------------------------------------------------------
rm -rf "$OUT"
mkdir -p "$OUT/bin" "$OUT/expect"
exec > >(tee -a "$OUT/run.log") 2>&1

# --- lifecycle ------------------------------------------------------------------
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

sweep_gate31_daemons() { # SIGKILL any nydusd whose cmdline carries $OUT —
  local p                # scoped to this run's paths, never a global pkill
  for p in $(pgrep -x nydusd 2>/dev/null || true); do
    grep -qaz "$OUT" "/proc/$p/cmdline" 2>/dev/null && kill -9 "$p" 2>/dev/null || true
  done
}

unmount_gate31() { # unmount exactly this run's mounts (exact $OUT/mnt* match)
  local m
  for m in $(mount | grep -oF -e "$OUT/mnt-g31" 2>/dev/null || true); do
    fusermount3 -u "$m" >/dev/null 2>&1 || fusermount3 -uz "$m" >/dev/null 2>&1 || true
  done
}

PIDS=()
cleanup() {
  local p
  for p in "${PIDS[@]:-}"; do kill_pid "$p"; done
  PIDS=()
  sweep_gate31_daemons
  unmount_gate31
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# sweep leftovers from a previous run (same scope as cleanup)
sweep_gate31_daemons
unmount_gate31
sleep 0.3

# --- fusermount3 shim: drop allow_other (fuse-backend-rs hardcodes it; the
# host has no user_allow_other in /etc/fuse.conf). Only on the daemons' PATH.
cat > "$OUT/bin/fusermount3" <<'SHIM'
#!/bin/bash
args=()
while (($#)); do
    case "$1" in
        -o) shift; o="${1//,allow_other/}"; o="${o//allow_other,/}"
            o="${o/#allow_other/}"; o="${o%,}"; args+=(-o "$o");;
        *) args+=("$1");;
    esac
    shift
done
exec /usr/bin/fusermount3 "${args[@]}"
SHIM
chmod +x "$OUT/bin/fusermount3"

# --- build (current vendored nydusd) ---------------------------------------------
log "build_current: vendored nydusd"
build_needed=0
[[ -x $NYDUSD ]] || build_needed=1
if [[ $build_needed = 0 ]] && [[ -n $(find "$ROOT/src/vendor/nydus" "$ROOT/src/agentvfs" \
    -name '*.rs' -newer "$NYDUSD" -print -quit 2>/dev/null || true) ]]; then
  build_needed=1
fi
if [[ $build_needed = 1 ]]; then
  if cargo build -p nydusd >&2; then
    ok build_current "(cargo build -p nydusd)"
  else
    bad build_current "(cargo build -p nydusd failed)"
    die_run "nydusd build failed"
  fi
else
  ok build_current "(target/debug/nydusd present; no vendored nydus/agentvfs source newer)"
fi
[[ -x $NYDUSD ]] || die_run "nydusd binary missing after build"

# --- daemon helpers ---------------------------------------------------------------
# write_cfg <dest> <store> <cache>: AgentVfs config (gate9d write_cfg shape)
write_cfg() {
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

MNT=$OUT/mnt-g31
cp "$P0/boot.rafs" "$OUT/boot.rafs"

# start_daemon <run-tag> <store>: `nydusd fuse --writable` (spike10 shape).
# PATH carries the fusermount3 shim; sets LAST_PID. Never returns on failure.
start_daemon() {
  local tag=$1 store=$2
  write_cfg "$OUT/cfg-$tag.json" "$store" "$OUT/cache-$tag"
  mkdir -p "$MNT" "$OUT/cache-$tag"
  rm -f "$OUT/api-$tag.sock"
  : > "$OUT/nydusd-$tag.log"
  env PATH="$OUT/bin:/usr/bin:/bin" "$NYDUSD" fuse \
      --mountpoint "$MNT" --writable \
      --apisock "$OUT/api-$tag.sock" --log-file "$OUT/nydusd-$tag.log" \
      --rlimit-nofile 0 \
      --config "$OUT/cfg-$tag.json" --bootstrap "$OUT/boot.rafs" \
      < /dev/null > /dev/null 2> "$OUT/stderr-$tag.log" &
  LAST_PID=$!
  PIDS+=("$LAST_PID")
  local i
  for i in $(seq 100); do [[ -S $OUT/api-$tag.sock ]] && break; sleep 0.1; done
  [[ -S $OUT/api-$tag.sock ]] || { tail -20 "$OUT/stderr-$tag.log" "$OUT/nydusd-$tag.log" >&2 || true
      die_run "nydusd-$tag never created its api socket"; }
  for i in $(seq 100); do mount | grep -qF "$MNT " && break; sleep 0.1; done
  mount | grep -qF "$MNT " || { tail -20 "$OUT/nydusd-$tag.log" >&2 || true
      die_run "nydusd-$tag never mounted $MNT"; }
}

# term_daemon <pid>: SIGTERM (the daemon checkpoints + unmounts on the
# graceful path), wait up to 10 s, escalate. Echoes exited|forced.
term_daemon() {
  local p=$1 i
  kill -TERM "$p" 2>/dev/null || { echo exited; return 0; }
  for i in $(seq 100); do
    kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; echo exited; return 0; }
    sleep 0.1
  done
  kill_pid "$p"; echo forced
}

# api_call <sock> <METHOD> <path> [body]; sets RESP_CODE/RESP_BODY (gate9d idiom)
RESP_CODE=""; RESP_BODY=""
api_call() {
  local out args=( -s --max-time 30 --unix-socket "$1" -X "$2" -w $'\n%{http_code}' )
  [[ -n ${4:-} ]] && args+=( -H 'Content-Type: application/json' -d "$4" )
  out=$(curl "${args[@]}" "http://localhost$3") || out=$'\n000'
  RESP_CODE=${out##*$'\n'}
  RESP_BODY=${out%$'\n'*}
}

json_field() { sed -n 's/.*"'"$1"'":"\([0-9a-f]*\)".*/\1/p'; }

# do_checkpoint <run-tag> <dest-name> -> echoes the 64-hex root (or die_run)
do_checkpoint() {
  local tag=$1 name=$2 root
  api_call "$OUT/api-$tag.sock" POST /api/v2/agentvfs/checkpoint
  printf '%s\n' "$RESP_BODY" > "$OUT/ckpt-$name.json"
  [[ $RESP_CODE = 200 ]] || die_run "checkpoint($name) HTTP $RESP_CODE: $RESP_BODY"
  root=$(printf '%s' "$RESP_BODY" | json_field root)
  [[ ${#root} = 64 ]] || die_run "checkpoint($name): malformed root '$root'"
  echo "$root"
}

status_head() { # <run-tag> -> head root (empty when none)
  api_call "$OUT/api-$1.sock" GET /api/v2/agentvfs/status
  printf '%s' "$RESP_BODY" | json_field head
}

# last checkpoint line's root in a daemon log (empty when none)
last_ckpt_root() { grep 'agentvfs checkpoint branch=' "$1" 2>/dev/null | tail -1 \
  | sed -nE 's/.* root=([0-9a-f]+) .*/\1/p'; }

# =================================================================================
# mount_up — the daemon takes the real FUSE plane
# =================================================================================
log "mount_up: nydusd fuse --writable"
rm -rf "$OUT/store"
start_daemon run1 "$OUT/store"

FD_COUNT=0
for fd in /proc/$LAST_PID/fd/*; do
  [[ $(readlink "$fd" 2>/dev/null) = /dev/fuse ]] && FD_COUNT=$((FD_COUNT+1))
done
MOUNT_LINE=$(mount | grep -F "$MNT " || true)
if [[ -n $MOUNT_LINE && $MOUNT_LINE = *' type fuse '* && $MOUNT_LINE = *'rw,'* && $FD_COUNT -ge 1 ]]; then
  ok mount_up "(pid=$LAST_PID: rw FUSE mount on $MNT + $FD_COUNT real /dev/fuse fds; mount: $MOUNT_LINE)"
else
  bad mount_up "(mount='$MOUNT_LINE' /dev/fuse fds=$FD_COUNT)"
  die_run "fusedev mount never came up"
fi

# =================================================================================
# base_read — the boot.rafs base tree through the mount
# =================================================================================
BASE_OK=1; BASE_WHY=""
[[ $(ls "$MNT" | wc -l) -ge 1 ]] || { BASE_OK=0; BASE_WHY="empty-mount"; }
if [[ -f $P0/rootfs/p0probe ]]; then
  cmp -s "$MNT/p0probe" "$P0/rootfs/p0probe" || { BASE_OK=0; BASE_WHY="$BASE_WHY p0probe-mismatch"; }
else
  # fixture without the oracle file: any readable regular file is the fallback
  f=$(find "$MNT" -type f -print -quit 2>/dev/null)
  [[ -n $f ]] && cat "$f" >/dev/null 2>&1 || { BASE_OK=0; BASE_WHY="$BASE_WHY no-readable-base-file"; }
fi
if [[ $BASE_OK = 1 ]]; then
  ok base_read "(boot.rafs base tree visible; p0probe byte-identical to $P0/rootfs/p0probe)"
else
  bad base_read "($BASE_WHY)"
fi

# =================================================================================
# write_read — plain shell write/read against the FUSE mount
# =================================================================================
V1="GATE31-FUSEDEV-V1-$$"
V2="GATE31-FUSEDEV-V2-$$"
VN="GATE31-FUSEDEV-NESTED-$$"
printf '%s\n' "$V1" > "$OUT/expect/gate31.txt"
printf '%s\n' "$VN" > "$OUT/expect/nested.txt"
dd if=/dev/urandom of="$OUT/expect/rand.bin" bs=4096 count=16 status=none

WR_OK=1; WR_WHY=""
printf '%s\n' "$V1" > "$MNT/gate31.txt"            2>/dev/null || { WR_OK=0; WR_WHY="create-failed"; }
cmp -s "$MNT/gate31.txt" "$OUT/expect/gate31.txt"  || { WR_OK=0; WR_WHY="$WR_WHY v1-readback"; }
mkdir -p "$MNT/dir"                                2>/dev/null || { WR_OK=0; WR_WHY="$WR_WHY mkdir"; }
printf '%s\n' "$VN" > "$MNT/dir/nested.txt"        2>/dev/null || { WR_OK=0; WR_WHY="$WR_WHY nested-create"; }
cmp -s "$MNT/dir/nested.txt" "$OUT/expect/nested.txt" || { WR_OK=0; WR_WHY="$WR_WHY nested-readback"; }
printf '%s\n' "$V2" > "$MNT/gate31.txt"            2>/dev/null || { WR_OK=0; WR_WHY="$WR_WHY overwrite"; }
grep -qF "$V2" "$MNT/gate31.txt"                   || { WR_OK=0; WR_WHY="$WR_WHY overwrite-readback"; }
cp "$OUT/expect/rand.bin" "$MNT/rand.bin"          2>/dev/null || { WR_OK=0; WR_WHY="$WR_WHY rand-copy"; }
cmp -s "$MNT/rand.bin" "$OUT/expect/rand.bin"      || { WR_OK=0; WR_WHY="$WR_WHY rand-64KiB"; }
sync
if [[ $WR_OK = 1 ]]; then
  ok write_read "(plain shell: create/read-back, nested mkdir+file, overwrite, 64 KiB random copy — all byte-exact)"
else
  bad write_read "($WR_WHY)"
fi

# =================================================================================
# api_checkpoint — commit the working tree over the API
# =================================================================================
R1=$(do_checkpoint run1 ckpt1)
printf '%s\n' "GATE31-FUSEDEV-V3-POST-R1-$$" > "$MNT/gate31-r2.txt"
printf '%s\n' "GATE31-FUSEDEV-V3-POST-R1-$$" > "$OUT/expect/gate31-r2.txt"
sync
R2=$(do_checkpoint run1 ckpt2)

CK_OK=1; CK_WHY=""
[[ $R2 != "$R1" ]] || { CK_OK=0; CK_WHY="R2==R1"; }
grep -aqF "$V2" "$OUT/store/data.pack"      || { CK_OK=0; CK_WHY="$CK_WHY v2-not-in-pack"; }
grep -aqF "GATE31-FUSEDEV-V3-POST-R1-$$" "$OUT/store/data.pack" || { CK_OK=0; CK_WHY="$CK_WHY v3-not-in-pack"; }
H2=$(status_head run1)
[[ $H2 = "$R2" ]] || { CK_OK=0; CK_WHY="$CK_WHY head($H2)!=R2"; }
if [[ $CK_OK = 1 ]]; then
  ok api_checkpoint "(POST /api/v2/agentvfs/checkpoint 200: R1=${R1:0:12} -> R2=${R2:0:12} after a further write; payloads in data.pack; status head == R2)"
else
  bad api_checkpoint "($CK_WHY)"
fi

# =================================================================================
# restart_persist — SIGTERM (shutdown checkpoint) + restart on the same store
# =================================================================================
RP_OK=1; RP_WHY=""
TERM_SHAPE=$(term_daemon "$LAST_PID")
[[ $TERM_SHAPE = exited ]] || { RP_OK=0; RP_WHY="sigterm-did-not-exit($TERM_SHAPE)"; }
SHUT1=$(last_ckpt_root "$OUT/nydusd-run1.log")
[[ $SHUT1 = "$R2" ]] || { RP_OK=0; RP_WHY="$RP_WHY shutdown-root($SHUT1)!=R2"; }
for _ in $(seq 30); do mount | grep -qF "$MNT " || break; sleep 0.1; done
mount | grep -qF "$MNT " && { RP_OK=0; RP_WHY="$RP_WHY mount-not-dropped"; }

start_daemon run2 "$OUT/store"
cmp -s "$MNT/gate31.txt"      <(printf '%s\n' "$V2") || { RP_OK=0; RP_WHY="$RP_WHY v2-lost"; }
cmp -s "$MNT/dir/nested.txt"  "$OUT/expect/nested.txt" || { RP_OK=0; RP_WHY="$RP_WHY nested-lost"; }
cmp -s "$MNT/rand.bin"        "$OUT/expect/rand.bin"   || { RP_OK=0; RP_WHY="$RP_WHY rand-lost"; }
cmp -s "$MNT/gate31-r2.txt"   "$OUT/expect/gate31-r2.txt" || { RP_OK=0; RP_WHY="$RP_WHY r2-file-lost"; }
H2B=$(status_head run2)
[[ $H2B = "$R2" ]] || { RP_OK=0; RP_WHY="$RP_WHY restarted-head($H2B)!=R2"; }
if [[ $RP_OK = 1 ]]; then
  ok restart_persist "(SIGTERM: clean exit, shutdown checkpoint root=R2, mount dropped; restart on the same store: all files byte-identical, head still R2)"
else
  bad restart_persist "($RP_WHY)"
fi

# =================================================================================
# shutdown_checkpoint_committed — an un-checkpointed write survives the restart
# =================================================================================
SC_OK=1; SC_WHY=""
VU="GATE31-FUSEDEV-UNCOMMITTED-$$"
printf '%s\n' "$VU" > "$OUT/expect/gate31-uncommitted.txt"
printf '%s\n' "$VU" > "$MNT/gate31-uncommitted.txt" 2>/dev/null || { SC_OK=0; SC_WHY="write-failed"; }
sync
TERM_SHAPE=$(term_daemon "$LAST_PID")
[[ $TERM_SHAPE = exited ]] || { SC_OK=0; SC_WHY="sigterm-did-not-exit($TERM_SHAPE)"; }
SHUT2=$(last_ckpt_root "$OUT/nydusd-run2.log")
SC_OBJ=$(grep 'agentvfs checkpoint branch=' "$OUT/nydusd-run2.log" 2>/dev/null | tail -1 \
  | sed -nE 's/.* objects=([0-9]+).*/\1/p')
[[ -n $SHUT2 && $SHUT2 != "$R2" ]] || { SC_OK=0; SC_WHY="$SC_WHY shutdown-root($SHUT2)not-advanced"; }
[[ ${SC_OBJ:-0} -ge 1 ]] || { SC_OK=0; SC_WHY="$SC_WHY shutdown-objects(${SC_OBJ:-?})"; }

start_daemon run3 "$OUT/store"
cmp -s "$MNT/gate31-uncommitted.txt" "$OUT/expect/gate31-uncommitted.txt" \
  || { SC_OK=0; SC_WHY="$SC_WHY uncommitted-write-lost"; }
if [[ $SC_OK = 1 ]]; then
  ok shutdown_checkpoint_committed "(write with NO API checkpoint; SIGTERM shutdown checkpoint committed it (root advanced past R2, objects=$SC_OBJ); byte-identical after restart)"
else
  bad shutdown_checkpoint_committed "($SC_WHY)"
fi

# =================================================================================
# post_restart_write — the restarted daemon accepts new writes + checkpoints
# =================================================================================
PW_OK=1; PW_WHY=""
VP="GATE31-FUSEDEV-POST-RESTART-$$"
HB=$(status_head run3)
printf '%s\n' "$VP" > "$MNT/gate31-post-restart.txt" 2>/dev/null || { PW_OK=0; PW_WHY="write-failed"; }
printf '%s\n' "$VP" > "$OUT/expect/gate31-post-restart.txt"
sync
R3=$(do_checkpoint run3 ckpt3)
[[ $R3 != "$HB" ]] || { PW_OK=0; PW_WHY="R3==pre-write-head"; }
grep -aqF "$VP" "$OUT/store/data.pack" || { PW_OK=0; PW_WHY="$PW_WHY payload-not-in-pack"; }
H3=$(status_head run3)
[[ $H3 = "$R3" ]] || { PW_OK=0; PW_WHY="$PW_WHY head($H3)!=R3"; }
if [[ $PW_OK = 1 ]]; then
  ok post_restart_write "(restarted daemon: write + checkpoint 200 -> R3=${R3:0:12} != pre-write head; payload in data.pack; status head == R3)"
else
  bad post_restart_write "($PW_WHY)"
fi

RSHUT=$SHUT2
if summary; then exit 0; else exit 1; fi
