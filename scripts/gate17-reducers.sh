#!/usr/bin/env bash
# gate17: Phase 17 targeted reducers — census stage timers (17-M) +
# opendir snapshot cache (17-O).
#
# Spec: docs/superpowers/specs/2026-08-15-agentvfs-phase17-fsync-opendir-reducers-design.md
# (17-F2 deferred Tier 2 is PARKED — no C4 cells until the F1 decision lands.)
#
# Cells:
#   C1 suite cells: cargo test cells pin the unit level — census stage
#      counters, the inode-table cache slot semantics, the 7 opendir_cache
#      integration tests, and the rename_special_dir identity-collision
#      regression (the pre-existing bug the phase-17 proptest seed found).
#   C2 stage oracles: one armed FC cell (cache OFF) running the g17 dig
#      (40 file fsyncs + 2 dir fsyncs + readdir sweeps + cross-dir renames)
#      asserts the census "stages" object carries store.persist /
#      store.tier2_fsync / store.tier2_pending_objs / opendir.merged with
#      counts >= the workload's structural minimums (>=, never ==).
#   C3 cache oracle: cache ON vs OFF cells (both census-armed): the
#      in-guest recursive-listing hash (G17_LISTING) must be byte-identical,
#      the opendir/readdirplus op counts are printed (kernel pick varies;
#      ">=, never =="), and the ON arm must show opendir.cache_hit >= 100
#      (engagement). Serve-time delta printed, record-only.
#   C4 deferred Tier 2 (17-F2, owner-approved 2026-08-15): a deferred cell
#      (50 ms window) proves fsync ops persist-and-return (<100us avg vs
#      the pack sync), a SIGUSR1 checkpoint + store inspection proves
#      Tier-3 integrity in deferred mode, and a 60 s-window cell SIGKILLed
#      mid-window must reopen its store cleanly (recover-truncate path).
#   C5 overhead A/B: census ON vs OFF, 3+3 interleaved, record-only (the
#      gate16 C3 convention) on the Phase 17 build.
#
# Exit 0 iff every check passes.

set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p17-gate}
FC=${FC:-$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker}
NYDUSD=${NYDUSD:-$ROOT/target/debug/nydusd}
NYDUS_IMAGE=${NYDUS_IMAGE:-$ROOT/thirdparty/nydus/target/debug/nydus-image}
STORE_DUMP_BIN=$ROOT/target/debug/store_dump
if [[ -z ${G17_KERNEL:-} ]] && [[ -f /mnt/disk/agentstate/fc-fixture/vmlinuz-dax ]]; then
  FIXKERNEL=/mnt/disk/agentstate/fc-fixture/vmlinuz-dax
else
  FIXKERNEL=${G17_KERNEL:-/mnt/disk/agentstate/fc-fixture/vmlinuz}
fi
AB_REPS=3      # interleaved cells per arm (the §4f rule)

pass=0; fail=0; seen=""
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE17_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE17_FAIL $1${2:+ $2}"; }
summary() { echo "GATE17_SUMMARY pass=$pass fail=$fail checks:${seen}"; }
log() { printf '\n=== %s\n' "$*" >&2; }

PIDS=(); FDS=()
kill_pid() { local p=$1; kill -9 "$p" 2>/dev/null || true; for _ in $(seq 50); do kill -0 "$p" 2>/dev/null || break; sleep 0.1; done; }
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill_pid "$p"; done; for fd in "${FDS[@]:-}"; do eval "exec $fd>&-" 2>/dev/null || true; done; }
trap cleanup EXIT

wait_grep() { # <file> <pattern> <timeout-s>
  local f=$1 pat=$2 t=$3
  for _ in $(seq $((t * 10))); do
    grep -q "$pat" "$f" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}

RESP_CODE=""; RESP_BODY=""
fc_call() { # <sock> <METHOD> <path> [body]
  local sock=$1 m=$2 p=$3 body=${4:-}
  local out
  if [[ -n $body ]]; then
    out=$(curl -sS --unix-socket "$sock" -X "$m" -H 'Content-Type: application/json' \
      -w $'\n%{http_code}' --data-raw "$body" "http://localhost$p" 2>/dev/null)
  else
    out=$(curl -sS --unix-socket "$sock" -X "$m" \
      -w $'\n%{http_code}' "http://localhost$p" 2>/dev/null)
  fi
  RESP_CODE=${out##*$'\n'}; RESP_BODY=${out%$'\n'*}
}
fc_must() { fc_call "$@"; [[ $RESP_CODE == 2* ]] || { echo "FC API $2 $3 -> $RESP_CODE: $RESP_BODY" >&2; exit 1; }; }

mkdir -p "$OUT"; rm -rf "$OUT/run"; mkdir -p "$OUT/run"

# =============================================================================
log "C1: cargo suite cells (census stages, cache unit + integration, id-collision regression)"
run_cargo() { # <cell> <args...>
  local cell=$1; shift
  if cargo test --manifest-path "$ROOT/Cargo.toml" -p agentvfs "$@" >&2; then
    ok "$cell"
  else
    bad "$cell"
  fi
}
run_cargo c1_census_stages --lib census
run_cargo c1_table_cache --lib inode_table
run_cargo c1_cache_integration --test vfs opendir_cache
run_cargo c1_id_collision --test vfs rename_special_dir
run_cargo c1_full_suite

# --- binaries (gate16 convention: build what's missing) ----------------------
if [[ ! -x $NYDUSD ]]; then
  log "gate17: building vendored nydusd (debug)"
  cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml" >&2
fi
if [[ ! -x $STORE_DUMP_BIN ]]; then
  log "gate17: building store_dump"
  cargo build -p agentvfs --bin store_dump --manifest-path "$ROOT/Cargo.toml" >&2
fi

# --- fixture: tiny rootfs + uncompressed RAFS pack (gate16 shape) ------------
FIX=$OUT/fixture
if [[ ! -f $FIX/boot.rafs ]]; then
  log "gate17: building fixture"
  rm -rf "$FIX"; mkdir -p "$FIX/rootfs/etc" "$FIX/blobs"
  echo "agentvfs g17 base" > "$FIX/rootfs/etc/issue"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$FIX/boot.rafs" -D "$FIX/blobs" \
    --compressor none "$FIX/rootfs" >/dev/null
fi

# --- initramfs: busybox + virtiofs.ko + the g17 dig probe ---------------------
if [[ ! -f $OUT/irfs.cpio.gz ]]; then
  GUEST_KVER=$(file "$FIXKERNEL" | grep -oE 'version [0-9][0-9.]*-[0-9]+-generic' | awk '{print $2}' || true)
  rm -rf "$OUT/irfs"; mkdir -p "$OUT/irfs/bin" "$OUT/irfs/lib/modules"
  cp "$(command -v busybox)" "$OUT/irfs/bin/busybox"
  # The g17 dig: deterministic fsync-heavy + opendir-heavy workload with a
  # recursive listing hash as the armed/unarmed oracle (gate13 g16probe
  # precedent — busybox has no fsync(2) applet, hence the static probe).
  cat > "$OUT/g17probe.c" <<'C'
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

static unsigned long long H;
static void h_bytes(const void *p, size_t n) {
    const unsigned char *c = p;
    size_t i;
    for (i = 0; i < n; i++) { H ^= c[i]; H *= 1099511628211ULL; }
}

static int write_file(const char *path, const char *body) {
    int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd < 0) return -1;
    size_t n = strlen(body);
    if (write(fd, body, n) != (ssize_t)n) return -1;
    if (fsync(fd)) return -1;   /* the fsync pattern under test */
    return close(fd);
}

static int sweep_dir(const char *path) {  /* one opendir+readdir pass (load) */
    DIR *d = opendir(path);
    if (!d) return -1;
    while (readdir(d)) {}
    return closedir(d);
}

static int walk(const char *path) {       /* the listing oracle */
    DIR *d = opendir(path);
    if (!d) return -1;
    struct dirent *de;
    int rc = 0;
    while ((de = readdir(d)) && rc == 0) {
        if (!strcmp(de->d_name, ".") || !strcmp(de->d_name, "..")) continue;
        char p[512];
        struct stat st;
        snprintf(p, sizeof p, "%s/%s", path, de->d_name);
        if (lstat(p, &st)) { rc = -1; break; }
        h_bytes(de->d_name, strlen(de->d_name));
        h_bytes(&st.st_mode, sizeof st.st_mode);
        if (S_ISREG(st.st_mode)) {
            int fd;
            char buf[4096];
            ssize_t n;
            h_bytes(&st.st_size, sizeof st.st_size);
            fd = open(p, O_RDONLY);
            if (fd < 0) { rc = -1; break; }
            while ((n = read(fd, buf, sizeof buf)) > 0) h_bytes(buf, n);
            close(fd);
        } else if (S_ISDIR(st.st_mode)) {
            rc = walk(p);
        }
    }
    closedir(d);
    return rc;
}

int main(int argc, char **argv) {
    if (argc != 3 || strcmp(argv[1], "dig")) return 2;
    const char *root = argv[2];
    char w[512], a[520], b[520], p[700], q[700];
    int i, r, fail = 0, dfd;
    snprintf(w, sizeof w, "%s/w", root);
    snprintf(a, sizeof a, "%s/w/a", root);
    snprintf(b, sizeof b, "%s/w/b", root);
    if (mkdir(w, 0755) && errno != EEXIST) fail = 1;
    if (mkdir(a, 0755)) fail = 1;
    if (mkdir(b, 0755)) fail = 1;
    /* 40 file fsyncs + 2 dir fsyncs (the §4i atomic-replace pattern) */
    for (i = 0; i < 20 && !fail; i++) {
        char body[64];
        snprintf(body, sizeof body, "g17-a-%d\n", i);
        snprintf(p, sizeof p, "%s/f%d", a, i);
        if (write_file(p, body)) fail = 1;
        snprintf(body, sizeof body, "g17-b-%d\n", i);
        snprintf(p, sizeof p, "%s/f%d", b, i);
        if (write_file(p, body)) fail = 1;
    }
    dfd = open(a, O_RDONLY | O_DIRECTORY); if (dfd < 0 || fsync(dfd)) fail = 1; if (dfd >= 0) close(dfd);
    dfd = open(b, O_RDONLY | O_DIRECTORY); if (dfd < 0 || fsync(dfd)) fail = 1; if (dfd >= 0) close(dfd);
    /* readdir sweeps: 40 rounds x 3 dirs (the opendir load; ~120 hits when
       the Phase 17 cache is armed — gate17 C3's engagement threshold) */
    for (r = 0; r < 40 && !fail; r++) {
        if (sweep_dir(w) || sweep_dir(a) || sweep_dir(b)) fail = 1;
    }
    /* cross-dir renames (cache invalidation under load) */
    for (i = 0; i < 5 && !fail; i++) {
        snprintf(p, sizeof p, "%s/f%d", a, i);
        snprintf(q, sizeof q, "%s/g%d", b, i);
        if (rename(p, q)) fail = 1;
    }
    /* content oracle: a renamed file reads back exactly */
    {
        char buf[64];
        int fd = open(strcat(strcpy(q, b), "/g3"), O_RDONLY);
        ssize_t n = fd < 0 ? -1 : read(fd, buf, sizeof buf - 1);
        if (fd >= 0) close(fd);
        if (n <= 0) fail = 1;
        else { buf[n] = 0; if (strcmp(buf, "g17-a-3\n")) fail = 1; }
    }
    /* listing oracle: recursive hash over names/modes/sizes/contents */
    H = 1469598103934665603ULL;
    if (walk(root)) fail = 1;
    printf("G17_LISTING=%016llx\n", H);
    printf("%s\n", fail ? "G17_DIG_FAIL" : "G17_DIG_OK");
    return fail;
}
C
  gcc -static -O2 -o "$OUT/irfs/bin/g17probe" "$OUT/g17probe.c"
  if [[ -n $GUEST_KVER ]]; then
    zstd -d -c "/lib/modules/$GUEST_KVER/kernel/fs/fuse/virtiofs.ko.zst" \
      > "$OUT/irfs/lib/modules/virtiofs.ko" 2>/dev/null \
      || cp "/lib/modules/$GUEST_KVER/kernel/fs/fuse/virtiofs.ko" "$OUT/irfs/lib/modules/"
  fi
  cat > "$OUT/irfs/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "G17_FATAL: devtmpfs"
# present only on the stock kernel (the -dax kernel has virtiofs built in)
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /newroot
mount -t virtiofs agentvfs /newroot || echo "G17_FATAL: mount rc=$?"
echo G17_MOUNT_OK
read up _ < /proc/uptime
/bin/g17probe dig /newroot || echo G17_PROBE_RC=$?
read up_end _ < /proc/uptime
echo $up $up_end | awk '{ printf "G17_DIG_CS=%d\n", ($2 - $1) * 100 }'
echo G17_DONE
sync
poweroff -f
INIT
  chmod +x "$OUT/irfs/init"
  (cd "$OUT/irfs" && find . | cpio -o -H newc --quiet | gzip) > "$OUT/irfs.cpio.gz"
fi

# --- daemon / FC helpers (gate16 shape) ---------------------------------------
write_cfg() { # <dest> <store> <cache>
  cat > "$1" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$FIX/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$3" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$2",
    "branch": "main",
    "entry_timeout_secs": 0.0,
    "attr_timeout_secs": 0.0
  }
}
JSON
}
# entry/attr timeouts 0: every round trip is structural, so C3's op-count
# equality oracle is deterministic across arms.

LAST_PID=""
start_nydusd() { # <cfg> <vhost-sock> <api-sock> <log> <errlog> <census-dir|empty> <cache|1|empty> [defer-ms]
  rm -f "$2" "$3"; : > "$4"
  # AGENTVFS_CENSUS_DIR arms the census; AGENTVFS_OPENDIR_CACHE=1 arms the
  # Phase 17 cache; AGENTVFS_DEFER_FSYNC_MS arms 17-F2 deferred Tier 2;
  # empty params expand to nothing (disarmed/default).
  # shellcheck disable=SC2086
  env ${6:+AGENTVFS_CENSUS_DIR="$6"} ${7:+AGENTVFS_OPENDIR_CACHE=1} ${8:+AGENTVFS_DEFER_FSYNC_MS="$8"} \
    "$NYDUSD" virtiofs --sock "$2" --rlimit-nofile 0 \
    --apisock "$3" --log-file "$4" \
    --config "$1" --bootstrap "$FIX/boot.rafs" < /dev/null > /dev/null 2> "$5" &
  LAST_PID=$!; PIDS+=("$LAST_PID")
  for _ in $(seq 100); do [[ -S $2 && -S $3 ]] && break; sleep 0.1; done
  if [[ ! -S $2 || ! -S $3 ]]; then
    tail -n 20 "$4" "$5" >&2 || true
    echo "nydusd never created its sockets" >&2; exit 1
  fi
}

LAST_FC_PID=""; LAST_FC_FD=""
start_fc() { # <api-sock> <serial-log> <fc-log> <stdin-fifo>
  rm -f "$1"; : > "$2" "$3"
  rm -f "$4"; mkfifo "$4"
  exec {LAST_FC_FD}<>"$4"
  FDS+=("$LAST_FC_FD")
  ( cd "$OUT/run" && exec "$FC" --api-sock "$1" --id "gate17-$$" ) \
    <&"$LAST_FC_FD" > "$2" 2> "$3" &
  LAST_FC_PID=$!; PIDS+=("$LAST_FC_PID")
  for _ in $(seq 100); do [[ -S $1 ]] && break; sleep 0.1; done
  [[ -S $1 ]] || { tail -n 20 "$3" >&2 || true; echo "FC never created $1" >&2; exit 1; }
}

boot_fc_cell() { # <rundir> <census-dir|empty> <cache|1|empty> [defer-ms]
  local R=$1 cen=${2:-} cache=${3:-} defer=${4:-}
  rm -rf "$R"; mkdir -p "$R"
  [[ -n $cen ]] && mkdir -p "$cen"
  write_cfg "$R/nydusd.json" "$R/store" "$R/cache"
  start_nydusd "$R/nydusd.json" "$R/vhost.sock" "$R/api.sock" "$R/nydusd.log" "$R/nydusd.err" "$cen" "$cache" "$defer"
  CELL_NYPID=$LAST_PID
  start_fc "$R/fc.sock" "$R/guest.log" "$R/fc.log" "$R/fifo"
  CELL_FCPID=$LAST_FC_PID
  fc_must "$R/fc.sock" PUT /machine-config '{"vcpu_count": 1, "mem_size_mib": 512}'
  fc_must "$R/fc.sock" PUT /boot-source "{
    \"kernel_image_path\": \"$FIXKERNEL\",
    \"initrd_path\": \"$OUT/irfs.cpio.gz\",
    \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
  }"
  fc_must "$R/fc.sock" PUT /fs/agentvfs "{
    \"fs_id\": \"agentvfs\",
    \"socket\": \"$R/vhost.sock\",
    \"tag\": \"agentvfs\"
  }"
  fc_must "$R/fc.sock" PUT /actions '{"action_type": "InstanceStart"}'
  wait_grep "$R/guest.log" G17_MOUNT_OK 60 || { tail -n 40 "$R/guest.log" >&2; echo "no mount marker" >&2; exit 1; }
}

run_cell() { # <rundir> <census-dir|empty> <cache|1|empty> [defer-ms] — boot + wait + kill
  boot_fc_cell "$1" "$2" "$3" "${4:-}"
  wait_grep "$1/guest.log" G17_DONE 120 || { tail -n 40 "$1/guest.log" >&2; echo "dig never finished ($1)" >&2; exit 1; }
  kill_pid "$CELL_FCPID" 2>/dev/null || true
  kill_pid "$CELL_NYPID" 2>/dev/null || true
}

last_snap() { grep '"type":"snap"' "$1" | tail -1; }
# field <snap-line> <stage-or-op-name> -> count (empty -> 0)
field_count() { echo "$1" | grep -o "\"$2\":\[[0-9]*" | cut -d'[' -f2 | tail -1; }

# =============================================================================
log "C2: stage oracles — armed cell, cache OFF"
R=$OUT/c2
run_cell "$R" "$R/census" ""
grep -q G17_DIG_OK "$R/guest.log" \
  && ok c2_dig "(content/count oracles held)" \
  || { bad c2_dig; tail -n 20 "$R/guest.log" >&2; }
CEN=$(ls "$R/census"/census-fs-*.jsonl 2>/dev/null | head -1 || true)
if [[ -z $CEN || ! -s $CEN ]]; then
  bad c2_census_file "(no census-fs-*.jsonl in $R/census)"
else
  ok c2_census_file "($CEN)"
  S=$(last_snap "$CEN")
  check_stage() { # <stage> <min>
    local n; n=$(field_count "$S" "$1"); n=${n:-0}
    if [[ $n -ge $2 ]]; then ok "c2_stage_$1" "(count $n >= $2)"
    else bad "c2_stage_$1" "(count $n < $2)"; fi
  }
  check_stage "store.tier2_fsync" 42
  check_stage "store.persist" 40
  check_stage "store.tier2_pending_objs" 42
  check_stage "opendir.merged" 1
  check_stage "opendir.pin" 1
  # the dig's own fsync family must be visible at op level too
  n=$(field_count "$S" "fsync"); n=${n:-0}
  [[ $n -ge 40 ]] && ok c2_op_fsync "(count $n >= 40)" || bad c2_op_fsync "(count $n < 40)"
fi

# =============================================================================
log "C3: cache oracle — cache ON vs OFF, both census-armed"
ROFF=$OUT/c3-off
RON=$OUT/c3-on
run_cell "$ROFF" "$ROFF/census" ""
run_cell "$RON" "$RON/census" "1"
grep -q G17_DIG_OK "$ROFF/guest.log" && grep -q G17_DIG_OK "$RON/guest.log" \
  && ok c3_digs || { bad c3_digs; exit 1; }
LOFF=$(grep -o 'G17_LISTING=[0-9a-f]*' "$ROFF/guest.log" | head -1)
LON=$(grep -o 'G17_LISTING=[0-9a-f]*' "$RON/guest.log" | head -1)
[[ -n $LOFF && $LOFF == "$LON" ]] \
  && ok c3_listing_oracle "($LON identical across arms)" \
  || bad c3_listing_oracle "(off=$LOFF on=$LON)"
COFF=$(ls "$ROFF/census"/census-fs-*.jsonl | head -1)
CON=$(ls "$RON/census"/census-fs-*.jsonl | head -1)
SOFF=$(last_snap "$COFF"); SON=$(last_snap "$CON")
# Op counts are RECORDED, not asserted: the guest kernel's readdir-vs-
# readdirplus pick and its opendir issue rate vary run-to-run (observed
# 121 vs 127 across two UNCACHED cells of this same dig) — the gate16 rule
# is ">=, never ==". The cache's "cost, not count" claim is carried by the
# listing oracle (content identical), the engagement gauge, and the timing
# print below.
for op in opendir readdirplus; do
  noff=$(field_count "$SOFF" "$op"); noff=${noff:-0}
  non=$(field_count "$SON" "$op"); non=${non:-0}
  echo "GATE17_C3_OPS $op off=$noff on=$non"
done
hits=$(field_count "$SON" "opendir.cache_hit"); hits=${hits:-0}
[[ $hits -ge 100 ]] \
  && ok c3_cache_engaged "($hits cache hits >= 100)" \
  || bad c3_cache_engaged "($hits hits — cache never engaged)"
# record-only serve-time reading (no budget, the gate13 convention)
t_off=$(echo "$SOFF" | grep -o '"opendir":\[[0-9]*,[0-9]*' | cut -d, -f2 || true)
t_on=$(echo "$SON" | grep -o '"opendir":\[[0-9]*,[0-9]*' | cut -d, -f2 || true)
echo "GATE17_C3_TIMING opendir_serve_ns off=${t_off:-0} on=${t_on:-0}"

# =============================================================================
log "C4: deferred Tier 2 (17-F2) — early-return, commit integrity, crash recovery"
RD=$OUT/c4-defer
boot_fc_cell "$RD" "$RD/census" "" "50"
wait_grep "$RD/guest.log" G17_DONE 120 || { tail -n 40 "$RD/guest.log" >&2; echo "dig never finished (c4-defer)" >&2; exit 1; }
grep -q G17_DIG_OK "$RD/guest.log" && ok c4_dig || { bad c4_dig; tail -n 20 "$RD/guest.log" >&2; }
CD=$(ls "$RD/census"/census-fs-*.jsonl 2>/dev/null | head -1 || true)
if [[ -z $CD ]]; then
  bad c4_census_file "(no census stream in $RD/census)"
else
  SD=$(last_snap "$CD")
  nfs=$(field_count "$SD" "fsync"); nfs=${nfs:-0}
  [[ $nfs -ge 40 ]] \
    && ok c4_fsync_ops "($nfs fsync ops — the guest pattern is unchanged)" \
    || bad c4_fsync_ops "($nfs < 40)"
  # early-return proof: per-op fsync serve collapses to persist-only
  fns=$(echo "$SD" | grep -o '"fsync":\[[0-9]*,[0-9]*' | cut -d, -f2 | tail -1); fns=${fns:-0}
  avg=$(( nfs > 0 ? fns / nfs : 0 ))
  [[ $fns -gt 0 && $avg -lt 100000 ]] \
    && ok c4_early_return "(fsync avg $((avg / 1000))us < 100us — persist+return)" \
    || bad c4_early_return "(fsync avg $((avg / 1000))us — still paying the pack sync)"
fi
# Tier-3 integrity in deferred mode: SIGUSR1 checkpoint, then inspect the
# committed store with both processes dead (the gate16 C2 mechanism).
kill -USR1 "$CELL_NYPID"
wait_grep "$RD/nydusd.log" "agentvfs checkpoint branch=main" 30 \
  || { tail -n 20 "$RD/nydusd.log" >&2; echo "no checkpoint line (c4)" >&2; exit 1; }
kill_pid "$CELL_FCPID"; kill_pid "$CELL_NYPID"
LIST=$("$STORE_DUMP_BIN" "$RD/store" --list)
echo "$LIST" | grep -q '^path=/w/b/g3 ' \
  && echo "$LIST" | grep -q '^path=/w/a/f19 ' \
  && ok c4_commit_intact "(committed tree complete in deferred mode)" \
  || bad c4_commit_intact "(dig files missing from the committed tree)"

# 60 s window: nothing flushes in-cell; the SIGKILL lands mid-window with
# appends written-but-unflushed — the recovery-open must take the store.
RC=$OUT/c4-crash
boot_fc_cell "$RC" "" "" "60000"
wait_grep "$RC/guest.log" G17_DONE 120 || { tail -n 40 "$RC/guest.log" >&2; echo "dig never finished (c4-crash)" >&2; exit 1; }
grep -q G17_DIG_OK "$RC/guest.log" || { bad c4_crash_dig; tail -n 10 "$RC/guest.log" >&2; exit 1; }
kill_pid "$CELL_FCPID" || true
kill -9 "$CELL_NYPID" 2>/dev/null || true
for _ in $(seq 50); do kill -0 "$CELL_NYPID" 2>/dev/null || break; sleep 0.1; done
R2=$OUT/c4-crash-reopen
rm -rf "$R2"; mkdir -p "$R2"
write_cfg "$R2/nydusd.json" "$RC/store" "$R2/cache"
# start_nydusd hard-exits on failure — reaching the ok() IS the pass.
start_nydusd "$R2/nydusd.json" "$R2/vhost.sock" "$R2/api.sock" "$R2/nydusd.log" "$R2/nydusd.err" "" ""
ok c4_crash_reopen "(store recovered + served after a mid-window SIGKILL)"
kill_pid "$LAST_PID" || true

# =============================================================================
log "C5: overhead A/B — census ON vs OFF, ${AB_REPS}+${AB_REPS} interleaved (record-only)"
declare -a ONCS OFFCS
for rep in $(seq 1 $AB_REPS); do
  for arm in on off; do
    R=$OUT/ab-r$rep-$arm
    cen=""
    [[ $arm = on ]] && cen="$R/census"
    run_cell "$R" "$cen" ""
    grep -q G17_DIG_OK "$R/guest.log" || { bad c5_oracle "(rep=$rep arm=$arm)"; tail -n 10 "$R/guest.log" >&2; exit 1; }
    cs=$(grep -o 'G17_DIG_CS=[0-9]*' "$R/guest.log" | head -1 | cut -d= -f2)
    echo "GATE17_AB_SAMPLE rep=$rep arm=$arm dig_cs=$cs"
    if [[ $arm = on ]]; then ONCS+=("$cs"); else OFFCS+=("$cs"); fi
  done
done
median() { printf '%s\n' "$@" | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
MON=$(median "${ONCS[@]}"); MOFF=$(median "${OFFCS[@]}")
echo "GATE17_AB on_median_cs=$MON off_median_cs=$MOFF samples_on=${ONCS[*]} samples_off=${OFFCS[*]}"
awk -v a="$MON" -v b="$MOFF" 'BEGIN{printf "GATE17_AB_RATIO=%.3f\n", (b > 0) ? a/b : 0}'
ok c5_ab_recorded "(on ${MON}cs vs off ${MOFF}cs medians; record-only, no budget)"

summary
[[ $fail = 0 ]]
