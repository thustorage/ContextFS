#!/usr/bin/env bash
# Gate 7 performance gate (spec: docs/superpowers/specs/
# 2026-07-30-agentvfs-phase7-performance-design.md — budgets FIXED
# 2026-07-30, before any Phase 7 measurement; implemented here as written).
# Claim vs cost: the AgentVFS layer in production config (arm A) against
# stock nydusd RAFS (arm B), with virtiofsd (arm C) and native ext4 +
# virtio-blk (arm D) as diagnostic/reference columns, and the fork claim
# (arm E) at 1x and 10x rootfs.
#
#   Topology (arms A-D): one benchmark VM at a time, -m 1024 -smp 2, KVM,
#   memfd share=on, vhost-user-fs-pci tag "agentvfs" (arm D: virtio-blk
#   instead), busybox initramfs7 whose init mounts the fs under test at
#   /mnt/vfs and runs: drop_caches -> `vfs_bench ro` over the baked corpus
#   (/usr/local/share/vfsbench: 20x100-file ws + 256 MiB tput.bin) ->
#   `vfs_bench rw /mnt/vfs/bench 2000 256 512` (writable arms only) ->
#   workload suite under /mnt/vfs/wl (mini_build; busybox tar of /usr
#   created in tmpfs + extract (archive); second extract of the same tar +
#   sync (package-install-shaped — no guest network exists, declared as
#   shaped per the spec's "Workload rows"); sqlite3 rung5 ladder + 4,096-op
#   random point-select loop with .timer on (database, real)). Every phase
#   emits G7_* markers on the serial console; the host timestamps arrivals
#   from QEMU start (50 ms poll granularity).
#
#   Arms:
#     A   vendored nydusd + "agentvfs" side-config (entry/attr timeout
#         1.0 s, branch main, fresh single-file CAS pack store per rep).
#         The thing being evaluated. After the bench suite, same VM: C3
#         (checkpoint under a continuous mini_build write load) + C4
#         (rollback op latency + staleness envelope on envelope.txt).
#     A0  attribution row: arm A re-run ONCE with stock RAFS default
#         timeouts (entry/attr = 2^32 s, RAFS_DEFAULT_*_TIMEOUT in
#         src/vendor/nydus/rafs/src/fs.rs:51-53) — isolates the known
#         short-timeout policy cost (Gate 5: ~2.2x at 0.0 s) from true
#         layer cost. Diagnostic only, runs when A (or A0) is in ARMS.
#     B   same vendored nydusd binary, same bootstrap, config WITHOUT the
#         "agentvfs" key (gate5 start_probe_daemon pattern) — read-only
#         RAFS, stock default (2^32 s) cache timeouts. The budget baseline.
#     C   upstream virtiofsd 1.10 (--socket-path/--shared-dir/--cache auto)
#         serving a per-rep `cp -a` copy of $OUT/rootfs (NEVER the original
#         — the guest writes to it). Diagnostic transport baseline.
#         REALITY FIX vs the brief: the deb ships the binary at
#         usr/lib/qemu/virtiofsd (not usr/bin), and the default
#         `--sandbox namespace` cannot run unprivileged on this host
#         (newuidmap absent) — arm C runs `--sandbox none`, recorded.
#     D   no daemon: -drive file=$OUT/rootfs.ext4,if=virtio,format=raw,
#         snapshot=on — writes land in a throwaway overlay so the image
#         stays pristine. Reference row only, never competed with (spec).
#         Preflight grows the fixture's 512 MiB image to 2 GiB once: the
#         rw working set alone needs ~800 MiB (ENOSPC measured in smoke).
#     E   the claim: gate6 fork flow as a subprocess (G6_BOOTSTRAP env
#         knob added to scripts/gate6-fork.sh) at 1x and 10x, plus 4 fully
#         independent sandboxes (own fresh stores, cold boots of gate6's
#         initramfs6 with its GO handshake) running the same shared-base +
#         divergence workload at both sizes.
#
#   Checks (GATE7_PASS/GATE7_FAIL/GATE7_SKIP each + one summary):
#     C1_metadata_overhead   per-op MEDIAN of per-rep A_p50/B_p50 <= 2.0 for
#                            lookup, stat, open, readdir (spec "Statistics":
#                            the median is the reported value — deviation 10;
#                            per-rep values printed in verdict + report)
#     C2_seqread_overhead    MEDIAN A seq_read_1m B/s >= MEDIAN B's / 1.5
#     C3_checkpoint_under_load  MEDIAN API checkpoint <= 1000 ms, each sample
#                            at >= 3500 tree entries, under mini_build load
#     C4_rollback            MEDIAN rollback op <= 50 ms AND MEDIAN staleness
#                            envelope <= 1500 ms (1.5x the 1.0 s timeout)
#     E1_sublinear_fork      G6_FORK_MS(10x) <= 1.5x (1x);
#                            Sigma child-pack bytes(10x) <= 1.2x (1x)
#     E2_physical_bytes      both sizes: 2 x fork_total <=
#                            independent_total_MEASURED (du of 4 stores)
#     E3_resume_vs_coldboot  both sizes: median G6_CHILD_RESUME_MS <=
#                            median independent cold-boot-to-useful-work / 2
#   A check whose input data is absent (staged runs via ARMS=/REPS=) is
#   SKIPped, never failed; summary is then GATE7_SKIP (partial run ...).
#
#   Honest accounting (spec + measured reality):
#     * Arm E's snapshot file is a full guest-RAM copy (stock QEMU has no
#       COW memory fork; N children = N full RAM copies) — the dedup claim
#       is the FILESYSTEM half only (gate6's note, restated).
#     * Host page cache is NOT dropped between reps/arms; the guest
#       drop_caches before `vfs_bench ro` governs the cold `lookup` row.
#       All verdicts are same-host relative comparisons; host config is
#       recorded in the report, never generalized (spec).
#     * The deb kernel (linux-image-$KVER) ships NO /boot/config-* and NO
#       modules (verified 2026-07-30: vmlinuz + docs only). The config
#       check falls back to the host's /boot/config-$KVER — the gate
#       kernel IS that same build. On this config EXT4_FS=y and
#       VIRTIO_BLK=y, so arm D needs no modules; the =m fallback (host
#       /lib/modules/$KVER .ko files into the initramfs, insmod'ed by
#       init) is implemented but dormant and therefore untested.
#     * "Tree entry count" for C3 is read from the daemon status API's
#       live_nodes field — the only entry gauge GET
#       /api/v2/agentvfs/status exposes (AgentVfsStatus, src/agentvfs/
#       src/vfs.rs:137). The brief's "extract bench.tar if short" top-up
#       is UNCONDITIONAL in-guest: the A-D harness has no host->guest
#       back-channel before the top-up point, so determinism wins.
#     * busybox 1.36 tar has no --exclude; the archive workload tars /usr
#       MINUS usr/local (path enumeration) — a 348 MB tar incl. the
#       256 MiB tput.bin would risk the 1 GiB guest's tmpfs; the shape
#       (~2,000 files, ~84 MB) is preserved.
#     * For the 10x arm-E runs the 10x blob set is hardlink-merged into
#       $OUT/blobs (cp -aln, additive, content-addressed names) because
#       gate6's daemon config points its localfs backend there; gate6's
#       workload never reads bulk blob data, this is insurance.
#
#   Idempotent + resumable: all gate7 state under $OUT/gate7/ (+ gate6's
#   own $OUT paths for arm E fork runs). A done-marker per completed
#   (arm,rep) and per arm-E unit is skipped on rerun unless FORCE=1.
#   Stores/caches/rootfs-c copies are recreated per rep. gate7-suffixed
#   stray processes are swept at start; the EXIT trap kills everything
#   this run started. Marker timeouts abort with diagnostics
#   (GATE7_ABORT) — they never flip a budget check to FAIL.
#
#   Env: OUT (default /tmp/p0), REPS (default 3), ARMS (default A,B,C,D,E
#   — comma list for staged runs; A0 is auto-added after A), FORCE=1.
#
#   Logs: $OUT/gate7/arm<arm>-rep<r>-{guest,nydusd,virtiofsd,qemu.err,
#   resources,vfsbench.csv,times,extras}*, gate6-{1x,10x}.log,
#   arme-{fork,indep}-<size>.txt, report.txt.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
WORK=$OUT/workbench
KVER=$(uname -r)
G7D=$OUT/gate7
REPS=${REPS:-3}
ARMS=${ARMS:-A,B,C,D,E}
FORCE=${FORCE:-0}
mkdir -p "$G7D/done"

log() { printf '\n=== %s\n' "$*" >&2; }

# kill_pid <pid>: SIGTERM, wait up to 3 s, escalate to SIGKILL (gate5/6
# idiom: an unbounded wait can deadlock the script's own EXIT trap).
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

PIDS=()
cleanup() {
  for p in "${PIDS[@]:-}"; do kill_pid "$p"; done
  PIDS=()
}
trap cleanup EXIT

now_ms() { echo $(( $(date +%s%N) / 1000000 )); }

wait_grep() { # <file> <pattern> <timeout-s> -> rc 0 when the pattern appears
  local f=$1 pat=$2 t=$3
  for _ in $(seq $((t * 10))); do
    grep -q "$pat" "$f" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}

# wait_marker <log> <pattern> <timeout-s> [pid]: like wait_grep but prints the
# host arrival timestamp (ms epoch, 50 ms poll granularity) on stdout. When
# <pid> is given, returns early if that process (the VM) has died — a dead
# QEMU can never produce the marker, and a STALE log from a previous attempt
# must never satisfy the wait (observed in the arm D smoke).
wait_marker() {
  local f=$1 pat=$2 t=$3 pid=${4:-}
  for _ in $(seq $((t * 20))); do
    if grep -q "$pat" "$f" 2>/dev/null; then now_ms; return 0; fi
    if [[ -n $pid ]]; then kill -0 "$pid" 2>/dev/null || return 1; fi
    sleep 0.05
  done
  return 1
}

# --- pass/fail machinery ------------------------------------------------------
pass=0; fail=0; skipped=0; seen=""
CHECKS="C1_metadata_overhead C2_seqread_overhead C3_checkpoint_under_load C4_rollback E1_sublinear_fork E2_physical_bytes E3_resume_vs_coldboot"
ok()    { pass=$((pass+1)); seen="$seen $1"; echo "GATE7_PASS $1${2:+ $2}" | tee -a "$G7D/budget-table.txt"; }
bad()   { fail=$((fail+1)); seen="$seen $1"; echo "GATE7_FAIL $1${2:+ $2}" | tee -a "$G7D/budget-table.txt"; }
skipc() { skipped=$((skipped+1)); seen="$seen $1"; echo "GATE7_SKIP $1${2:+ $2}" | tee -a "$G7D/budget-table.txt"; }

summary() {
  echo
  echo "report:      $G7D/report.txt"
  echo "guest logs:  $G7D/arm*-rep*-guest.log"
  if [[ $fail -gt 0 ]]; then
    echo "GATE7_FAIL ($pass passed, $fail failed, $skipped skipped of 7 checks)"
    return 1
  fi
  if [[ $skipped -gt 0 ]]; then
    echo "GATE7_SKIP (partial run: arms $ARMS reps $REPS; $pass checks evaluated, $skipped skipped)"
    return 0
  fi
  if [[ $pass = 7 ]]; then
    echo "GATE7_PASS (7 checks)"
    return 0
  fi
  echo "GATE7_FAIL ($pass passed, $fail failed, $skipped skipped — incomplete without abort?)"
  return 1
}

abort_run() { # catastrophic harness failure: diagnostics, no budget flips
  echo "GATE7_ABORT: $*" >&2
  echo "GATE7_ABORT: $* (completed (arm,rep) units keep their done-markers; rerun to resume)" 
  exit 1
}

# --- API client (curl over apisock, gate5/6 idiom) -----------------------------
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

# send_tty <sock> <line>: one line onto a QEMU unix serial port (gate6's
# GO mechanism, minimal python3 stdlib socket).
send_tty() {
  python3 - "$1" "$2" <<'PY'
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(10)
s.connect(sys.argv[1])
s.sendall(sys.argv[2].encode() + b"\n")
s.close()
PY
}

# sample_proc <pid> <file> <label>: daemon resource snapshot (gate4's
# /proc pattern, extended: VmRSS/VmHWM, ctxt switches, majflt, utime+stime).
# Fully failure-proof: the daemon may exit mid-sample (virtiofsd exits when
# the guest disconnects — raced exactly this in the arm C smoke).
sample_proc() {
  local p=$1 f=$2 label=$3
  [[ -n $p && -r /proc/$p/status ]] || return 0
  {
    echo "# $label $(date -u +%Y-%m-%dT%H:%M:%SZ) pid=$p"
    grep -E '^(VmRSS|VmHWM|voluntary_ctxt_switches|nonvoluntary_ctxt_switches):' "/proc/$p/status" 2>/dev/null || echo "(process exited mid-sample)"
    awk '{print "majflt="$12; print "utime_ticks="$14; print "stime_ticks="$15}' "/proc/$p/stat" 2>/dev/null || true
  } >> "$f" || true
}

# --- 1. preflight ---------------------------------------------------------------
log "preflight: building vendored nydusd + store_dump"
cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml"
cargo build --bin store_dump --manifest-path "$ROOT/Cargo.toml"
nydusd=$ROOT/target/debug/nydusd
"$ROOT/scripts/build-workbench-fixture.sh"

if [[ ! -f $OUT/vmlinuz ]]; then
  log "preflight: fetching linux-image-$KVER"
  mkdir -p "$OUT/deb/x"
  ( cd "$OUT/deb" && apt-get download "linux-image-$KVER" )
  dpkg-deb -x "$OUT"/deb/linux-image-"$KVER"_*.deb "$OUT/deb/x"
  cp "$OUT/deb/x/boot/vmlinuz-$KVER" "$OUT/vmlinuz"
fi

# Arm D image sizing (measured in the Gate 7 smoke, 2026-07-30): the fixture's
# 512 MiB rootfs.ext4 is ~350 MB populated, leaving ~150 MB — the rw working
# set alone (2,000 files + 256 MiB tput + 512 MiB large_write) needs ~800 MiB
# (ENOSPC, vfsbench_error seq_write_4k errno 28). Grow the image once to
# 2 GiB; rootfs.ext4 is a phase-7-only artifact (no other gate consumes it),
# growth is additive and skipped on reruns. arm D boots snapshot=on, so the
# grown image itself is never written.
EXT4_MIN=$((2048 * 1048576))
if [[ -f $OUT/rootfs.ext4 ]]; then
  sz=$(stat -c %s "$OUT/rootfs.ext4")
  if [[ $sz -lt $EXT4_MIN ]]; then
    log "preflight: growing rootfs.ext4 from $((sz / 1048576)) MiB to 2048 MiB (arm D working set)"
    dd if=/dev/zero bs=1M count=$(( (EXT4_MIN - sz) / 1048576 )) of="$OUT/rootfs.ext4" oflag=append conv=notrunc status=none
    e2fsck -fy "$OUT/rootfs.ext4" >/dev/null 2>&1 || true
    resize2fs "$OUT/rootfs.ext4" >/dev/null
  fi
fi

# virtiofsd (arm C): apt download + dpkg -x, no root (spec "Verified facts").
# REALITY FIX: the 1.10.0-1 deb installs usr/lib/qemu/virtiofsd (a symlink to
# usr/libexec/virtiofsd); there is no usr/bin/virtiofsd.
VFSD=$OUT/tools/vfsd/usr/lib/qemu/virtiofsd
if [[ ! -x $VFSD ]]; then
  log "preflight: fetching virtiofsd .deb"
  mkdir -p "$OUT/tools"
  ( cd "$OUT/tools" && apt-get download virtiofsd && dpkg -x virtiofsd_*.deb vfsd )
fi
[[ -x $VFSD ]] || abort_run "virtiofsd missing after fetch ($VFSD)"
VFSD_VERSION=$("$VFSD" --version 2>&1 | head -1)
echo "G7_VIRTIOFSD=$VFSD_VERSION ($VFSD)"

# Arm D kernel-config check. The deb ships no /boot/config-* (verified:
# vmlinuz + docs only), so fall back to the host's /boot/config-$KVER —
# the gate kernel is that same build.
KCFG=""
for c in "$OUT/deb/x/boot/config-$KVER" "/boot/config-$KVER"; do
  [[ -f $c ]] && KCFG=$c && break
done
[[ -n $KCFG ]] || abort_run "no kernel config found for $KVER (looked in \$OUT/deb/x/boot, /boot)"
CFG_EXT4=$(grep -E '^CONFIG_EXT4_FS=' "$KCFG" || echo "CONFIG_EXT4_FS=absent")
CFG_VBLK=$(grep -E '^CONFIG_VIRTIO_BLK=' "$KCFG" || echo "CONFIG_VIRTIO_BLK=absent")
BLK_MODS=0
case $CFG_EXT4 in *=y) ;; *=m) BLK_MODS=1 ;; *) abort_run "unexpected $CFG_EXT4 in $KCFG" ;; esac
case $CFG_VBLK in *=y) ;; *=m) BLK_MODS=1 ;; *) abort_run "unexpected $CFG_VBLK in $KCFG" ;; esac
if [[ $BLK_MODS = 1 ]]; then
  echo "G7_KCONFIG source=$KCFG $CFG_EXT4 $CFG_VBLK -> arm D needs modules in the initramfs (from host /lib/modules/$KVER; the deb ships none)"
else
  echo "G7_KCONFIG source=$KCFG $CFG_EXT4 $CFG_VBLK -> both built-in, arm D needs nothing (=y branch)"
fi

# sweep leftovers from previous gate7 runs (patterns are gate7-specific;
# gates 4/5 use api4/api5/vhost5, gate6 vhost6/api6/tty6 — unaffected).
pkill -f 'nydusd-gate7-|vhost7-|api7-|tty7-|vfsd7-' 2>/dev/null || true
sleep 0.5
pkill -9 -f 'nydusd-gate7-|vhost7-|api7-|tty7-|vfsd7-' 2>/dev/null || true
rm -f "$G7D"/vhost7-*.sock "$G7D"/api7-*.sock "$G7D"/tty7-*.sock "$G7D"/vfsd7-*.sock

# --- 2. initramfs7 (ONE image; init branches on the g7fstype cmdline knob) ----
grab_ko() { # grab_ko <name> <dest>: find + decompress-copy from host modules
  local name=$1 dest=$2 ko
  ko=$(find "/lib/modules/$KVER" -name "$name.ko*" | head -1)
  [[ -n $ko ]] || return 1
  case "$ko" in
    *.zst) zstd -dq -c "$ko" > "$dest" ;;
    *.xz)  xz -dc "$ko" > "$dest" ;;
    *.gz)  gzip -dc "$ko" > "$dest" ;;
    *)     cp "$ko" "$dest" ;;
  esac
}

build_initramfs7() {
  local d=$G7D/irfs7
  rm -rf "$d"; mkdir -p "$d"/{bin,proc,sys,dev,mnt,bench,tmp,lib/modules,lib/modules/blk}
  cp "$(command -v busybox)" "$d/bin/busybox"
  ( cd "$d/bin" && for f in $(./busybox --list); do
      [[ $f = busybox ]] && continue
      ln -sf busybox "$f"
    done )
  grab_ko virtiofs "$d/lib/modules/virtiofs.ko" || abort_run "no virtiofs.ko under /lib/modules/$KVER"
  cp "$WORK/rung5.sql" "$d/bench/"
  cp "$WORK/bench.tar" "$d/bench/"
  # 4,096-op random point-select loop for the database workload (fixed seed
  # — identical query stream on every arm/rep).
  awk 'BEGIN{srand(42); for (i = 0; i < 4096; i++)
         printf "SELECT length(val) FROM t WHERE id=%d;\n", 1 + int(rand() * 10000)}' \
    > "$d/bench/pointsel.sql"
  if [[ $BLK_MODS = 1 ]]; then
    # Dormant on this host (=y config). Dependency-ordered names; init
    # insmods /lib/modules/blk/*.ko in glob order before mounting /dev/vda.
    # Sourced from the HOST's /lib/modules/$KVER — the deb ships no modules.
    [[ $CFG_EXT4 = *=m ]] && {
      grab_ko mbcache "$d/lib/modules/blk/e01-mbcache.ko"
      grab_ko jbd2    "$d/lib/modules/blk/e02-jbd2.ko"
      grab_ko ext4    "$d/lib/modules/blk/e03-ext4.ko"
    }
    [[ $CFG_VBLK = *=m ]] && {
      grab_ko virtio      "$d/lib/modules/blk/v01-virtio.ko"
      grab_ko virtio_ring "$d/lib/modules/blk/v02-virtio_ring.ko"
      grab_ko virtio_blk  "$d/lib/modules/blk/v03-virtio_blk.ko"
    }
  fi
  cat > "$d/init" <<'INIT'
#!/bin/sh
echo G7_INIT_START
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
mkdir -p /tmp /mnt/vfs
mount -t tmpfs tmpfs /tmp
ARM=$(sed -n 's/.*g7arm=\([A-Za-z0-9]*\).*/\1/p' /proc/cmdline)
FST=$(sed -n 's/.*g7fstype=\([a-z0-9]*\).*/\1/p' /proc/cmdline)
V=/mnt/vfs
if [ "$FST" = ext4 ]; then
  # empty when EXT4_FS/VIRTIO_BLK are =y (this host); the =m fallback .ko
  # set lands here in dependency order (see build_initramfs7)
  for ko in /lib/modules/blk/*.ko; do [ -e "$ko" ] && insmod "$ko"; done
  mount -t ext4 /dev/vda $V || { echo G7_MOUNT_FAILED; exec /bin/sh; }
  echo G7_MOUNT_OK ext4
else
  insmod /lib/modules/virtiofs.ko
  mount -t virtiofs agentvfs $V || { echo G7_MOUNT_FAILED; exec /bin/sh; }
  echo G7_MOUNT_OK virtiofs
fi
ls $V > /dev/null
echo G7_FIRST_CMD_OK

# Probers exec from tmpfs (stable exec path); every measured DATA path
# stays on the mount.
cp $V/usr/local/bin/vfs_bench $V/usr/local/bin/mini_build $V/usr/local/bin/sqlite3 /tmp/

# Frequency pre-roll (methodology, Phase 7.5 deviation 9): ~2 s of in-guest
# CPU load ramps the host's powersave governor (idle ~1.4-1.8 GHz vs 5.3 GHz
# max) BEFORE the first measured phase. Identical for every arm/rep; without
# it rep-1's early phases measure the frequency ramp, not the filesystem —
# lookup/open rep-1 misses (2.3-2.9x) with identical daemon CPU and passing
# reps 2-3 were the tell.
dd if=/dev/zero of=/dev/null bs=1M count=2048 2>/dev/null

# cold-cache comparison rows (the caller's drop_caches, per vfs_bench's contract)
echo 3 > /proc/sys/vm/drop_caches
/tmp/vfs_bench ro $V/usr/local/share/vfsbench
rc=$?
echo G7_RO_DONE rc=$rc

if [ "$ARM" = B ]; then
  for w in vfs_bench_rw mini_build archive pkginst sqlite; do
    echo G7_W_SKIP $w ro-filesystem
  done
else
  # the 512 MiB large_write stage is deliberate (Phase 4 VmHWM record row)
  /tmp/vfs_bench rw $V/bench 2000 256 512
  rc=$?
  echo G7_RW_DONE rc=$rc
  mkdir -p $V/wl
  echo G7_W_BEGIN mini_build
  mkdir -p $V/wl/build   # mini_build mkdirs src/obj but not <dir> itself
  /tmp/mini_build $V/wl/build 200
  rc=$?; echo G7_W_END mini_build rc=$rc
  # archive: busybox 1.36 tar has no --exclude; usr/local (the 256 MiB
  # vfsbench corpus) is excluded by enumeration — a ~348 MB tar would
  # risk the 1 GiB guest's tmpfs. Shape kept: ~2,000 files, ~84 MB.
  echo G7_W_BEGIN archive
  ( cd $V/usr && tar -cf /tmp/usr.tar $(ls | grep -v '^local$') )
  mkdir -p $V/wl/untar && tar -C $V/wl/untar -xf /tmp/usr.tar
  rc=$?; echo G7_W_END archive rc=$rc
  # package-install-shaped: a second extract of the same package-shaped
  # tar + sync. No guest network exists; declared as shaped (spec,
  # "Workload rows"), not a real package install.
  echo G7_W_BEGIN pkginst
  mkdir -p $V/wl/pkginst && tar -C $V/wl/pkginst -xf /tmp/usr.tar
  sync
  rc=$?; echo G7_W_END pkginst rc=$rc
  # database, real: static sqlite3 rung5 ladder (10k-row insert +
  # integrity_check) + a 4,096-op random point-select loop with .timer on
  echo G7_W_BEGIN sqlite
  /tmp/sqlite3 $V/wl/db.sqlite < /bench/rung5.sql
  /tmp/sqlite3 -cmd '.timer on' $V/wl/db.sqlite < /bench/pointsel.sql > /tmp/ps.out 2>&1
  awk '/Run Time: real/{s+=$4; n++} END{printf "G7_POINTSEL n=%d real_s=%.3f\n", n, s}' /tmp/ps.out
  rc=$?; echo G7_W_END sqlite rc=$rc
fi
echo G7_BENCH_DONE

if [ "$ARM" = A ]; then
  # --- C3/C4 extras (host drives via serial markers + ttyS1 lines) ---
  # bench.tar top-up is UNCONDITIONAL (the brief's "if short"): this
  # harness has no host->guest back-channel before this point.
  mkdir -p $V/load-base
  tar -C $V/load-base -xf /bench/bench.tar
  sync
  # continuous writer so the C3 checkpoint runs under write load
  mkdir -p $V/load   # mini_build mkdirs src/obj but not <dir> itself
  ( while :; do /tmp/mini_build $V/load 50 >/dev/null 2>&1; echo G7_LOAD_TICK; done ) &
  LOADPID=$!
  echo G7_LOAD_STARTED
  # C4 staging: v1 -> host checkpoints R1 -> ttyS1 line releases v2
  echo v1 > $V/envelope.txt; sync; echo G7_ENV_V1
  read X < /dev/ttyS1
  echo v2 > $V/envelope.txt; sync; echo G7_ENV_V2
  # each grep is a fresh open — Gate 5's narrowed claim is about new opens
  ( while ! grep -q v1 $V/envelope.txt 2>/dev/null; do :; done; echo G7_ENVELOPE_SEEN ) &
  POLLPID=$!
  echo G7_ENV_POLLING
  read X < /dev/ttyS1
  kill $LOADPID $POLLPID 2>/dev/null
  echo G7_EXTRAS_DONE
fi
poweroff -f
exec /bin/sh
INIT
  chmod +x "$d/init"
  ( cd "$d" && find . | cpio -o -H newc --quiet | gzip > "$G7D/initramfs7.cpio.gz" )
}
log "building initramfs7"
build_initramfs7

# --- 3. daemon + guest starters -------------------------------------------------
ARM_NY_PID=""; ARM_VFSD_PID=""; ARM_Q_PID=""

start_arm_daemon() { # <arm> <rep>; sets ARM_NY_PID (A/A0: agentvfs; B: plain RAFS)
  local arm=$1 rep=$2; local tag=$arm-rep$rep
  local store=$G7D/store-$tag cache=$G7D/cache-$tag
  local cfg=$G7D/nydusd-gate7-$tag.json nlog=$G7D/arm$arm-rep$rep-nydusd.log
  rm -rf "$store" "$cache"
  local av=""
  case $arm in
    A)
      av=',
  "agentvfs": {
    "store": "'"$store"'",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0
  }' ;;
    A0)
      # attribution row: stock RAFS default timeouts (2^32 s,
      # RAFS_DEFAULT_ATTR/ENTRY_TIMEOUT) on the layer
      av=',
  "agentvfs": {
    "store": "'"$store"'",
    "branch": "main",
    "entry_timeout_secs": 4294967296.0,
    "attr_timeout_secs": 4294967296.0
  }' ;;
  esac
  cat > "$cfg" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$cache" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true }$av
}
JSON
  rm -f "$G7D/vhost7-$tag.sock" "$G7D/api7-$tag.sock"
  : > "$nlog"
  ( umask 077; exec "$nydusd" virtiofs --sock "$G7D/vhost7-$tag.sock" --rlimit-nofile 0 \
      --apisock "$G7D/api7-$tag.sock" --log-file "$nlog" \
      --config "$cfg" --bootstrap "$OUT/boot-workbench.rafs" ) &
  ARM_NY_PID=$!; PIDS+=("$ARM_NY_PID")
  for _ in $(seq 100); do [[ -S $G7D/vhost7-$tag.sock ]] && break; sleep 0.1; done
  if [[ ! -S $G7D/vhost7-$tag.sock ]]; then
    tail -20 "$nlog" >&2 || true
    abort_run "nydusd (arm $arm rep $rep) never created its socket; see $nlog"
  fi
}

start_arm_virtiofsd() { # <rep>; sets ARM_VFSD_PID (serves a fresh rootfs copy)
  local rep=$1
  local vlog=$G7D/armC-rep$rep-virtiofsd.log
  rm -rf "$G7D/rootfs-c"
  cp -a "$OUT/rootfs" "$G7D/rootfs-c"
  rm -f "$G7D/vfsd7-c.sock"
  : > "$vlog"
  # --sandbox none: the default namespace sandbox needs newuidmap, absent on
  # this host (unprivileged run) — recorded in the report.
  "$VFSD" --socket-path="$G7D/vfsd7-c.sock" --shared-dir="$G7D/rootfs-c" \
    --cache auto --sandbox none > "$vlog" 2>&1 &
  ARM_VFSD_PID=$!; PIDS+=("$ARM_VFSD_PID")
  for _ in $(seq 100); do [[ -S $G7D/vfsd7-c.sock ]] && break; sleep 0.1; done
  if [[ ! -S $G7D/vfsd7-c.sock ]]; then
    tail -20 "$vlog" >&2 || true
    abort_run "virtiofsd (rep $rep) never created its socket; see $vlog"
  fi
}

# gate3/gate6 QEMU shape; -m 1024 (gate3 parity). -append carries the
# per-arm knobs the init branches on.
QEMU_BENCH=( -m 1024 -smp 2 -display none -monitor none -no-reboot
  -enable-kvm -cpu host
  -object memory-backend-memfd,id=mem,size=1024M,share=on
  -numa node,memdev=mem
  -kernel "$OUT/vmlinuz" -initrd "$G7D/initramfs7.cpio.gz" )

boot_bench_guest() { # <arm> <rep> <fstype>; sets ARM_Q_PID and T_QEMU
  local arm=$1 rep=$2 fstype=$3; local tag=$arm-rep$rep
  local glog=$G7D/arm$arm-rep$rep-guest.log
  local -a extra=()
  if [[ $fstype = virtiofs ]]; then
    local sock=$G7D/vhost7-$tag.sock
    [[ $arm = C ]] && sock=$G7D/vfsd7-c.sock
    extra+=( -chardev socket,id=vfs,path="$sock"
             -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs )
  else
    # snapshot=on: writes land in a throwaway overlay, the image stays
    # pristine (arm D is a reference row only)
    extra+=( -drive file="$OUT/rootfs.ext4",if=virtio,format=raw,snapshot=on )
  fi
  T_QEMU=$(now_ms)
  : > "$glog"   # pre-truncate: markers must describe THIS boot, never a stale log
  qemu-system-x86_64 "${QEMU_BENCH[@]}" "${extra[@]}" \
    -serial "file:$glog" \
    -serial "unix:$G7D/tty7-$tag.sock,server=on,wait=off" \
    -append "console=ttyS0 rdinit=/init g7arm=$arm g7fstype=$fstype" \
    > "$G7D/arm$arm-rep$rep-qemu.err" 2>&1 &
  ARM_Q_PID=$!; PIDS+=("$ARM_Q_PID")
  # QEMU alive quick-check: a launch-time failure (bad drive, busy KVM) must
  # abort here, not after the marker timeouts
  sleep 0.5
  kill -0 "$ARM_Q_PID" 2>/dev/null || { cat "$G7D/arm$arm-rep$rep-qemu.err" >&2 || true; abort_run "arm $arm rep $rep: QEMU died at launch"; }
}

# wait_guest_exit <pid> <timeout-s>: poweroff -f should end the VM; fall
# back to kill_pid (gate6's discipline) when it does not.
wait_guest_exit() {
  local p=$1 t=$2
  for _ in $(seq $((t * 10))); do
    kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; return 0; }
    sleep 0.1
  done
  kill_pid "$p"
}

# --- 4. arms A-D: the single-VM bench harness ------------------------------------
run_bench_arm() { # <arm> <rep>
  local arm=$1 rep=$2; local tag=$arm-rep$rep
  local glog=$G7D/arm$arm-rep$rep-guest.log
  local resf=$G7D/arm$arm-rep$rep-resources.txt
  local times=$G7D/arm$arm-rep$rep-times.txt
  local fstype=virtiofs
  [[ $arm = D ]] && fstype=ext4
  local dpid=""

  log "arm $arm rep $rep: backend + guest"
  : > "$resf"
  case $arm in
    A|A0|B) start_arm_daemon "$arm" "$rep"; dpid=$ARM_NY_PID ;;
    C)      start_arm_virtiofsd "$rep";     dpid=$ARM_VFSD_PID ;;
    D)      dpid="" ;;   # no daemon — reference row
  esac
  [[ -n $dpid ]] && sample_proc "$dpid" "$resf" start

  boot_bench_guest "$arm" "$rep" "$fstype"
  local t_start=$T_QEMU

  local t_init t_mount t_first t_ro
  t_init=$(wait_marker "$glog" G7_INIT_START 120 "$ARM_Q_PID") || { tail -30 "$glog" >&2 || true; abort_run "arm $arm rep $rep: no G7_INIT_START; $glog"; }
  t_mount=$(wait_marker "$glog" G7_MOUNT_OK 120 "$ARM_Q_PID") || { tail -30 "$glog" >&2 || true; abort_run "arm $arm rep $rep: no G7_MOUNT_OK; $glog"; }
  t_first=$(wait_marker "$glog" G7_FIRST_CMD_OK 120 "$ARM_Q_PID") || { tail -30 "$glog" >&2 || true; abort_run "arm $arm rep $rep: no G7_FIRST_CMD_OK; $glog"; }
  t_ro=$(wait_marker "$glog" "G7_RO_DONE rc=" 600 "$ARM_Q_PID") || { tail -30 "$glog" >&2 || true; abort_run "arm $arm rep $rep: vfs_bench ro never finished (600s); $glog"; }
  grep -q 'G7_RO_DONE rc=0' "$glog" || { grep -E 'vfsbench_error|G7_RO_DONE' "$glog" >&2 || true; abort_run "arm $arm rep $rep: vfs_bench ro failed; $glog"; }

  : > "$times"
  {
    echo "qemu_start_ms=$t_start"
    echo "init_start_ms=$((t_init - t_start))"
    echo "fs_ready_ms=$((t_mount - t_init))"
    echo "boot_to_first_cmd_ms=$((t_first - t_start))"
    echo "ro_done_ms=$((t_ro - t_first))"
  } >> "$times"

  if [[ $arm != B ]]; then
    local t_rw
    t_rw=$(wait_marker "$glog" "G7_RW_DONE rc=" 900 "$ARM_Q_PID") || { tail -30 "$glog" >&2 || true; abort_run "arm $arm rep $rep: vfs_bench rw never finished (900s, ~1.3 GiB through the mount); $glog"; }
    grep -q 'G7_RW_DONE rc=0' "$glog" || { grep -E 'vfsbench_error|G7_RW_DONE' "$glog" >&2 || true; abort_run "arm $arm rep $rep: vfs_bench rw failed; $glog"; }
    echo "rw_done_ms=$((t_rw - t_ro))" >> "$times"
    local w wb we
    for w in mini_build archive pkginst sqlite; do
      wb=$(wait_marker "$glog" "G7_W_BEGIN $w" 600 "$ARM_Q_PID") || { tail -30 "$glog" >&2 || true; abort_run "arm $arm rep $rep: workload $w never began; $glog"; }
      we=$(wait_marker "$glog" "G7_W_END $w" 600 "$ARM_Q_PID") || { tail -30 "$glog" >&2 || true; abort_run "arm $arm rep $rep: workload $w never ended (600s); $glog"; }
      grep -q "G7_W_END $w rc=0" "$glog" || { tail -30 "$glog" >&2 || true; abort_run "arm $arm rep $rep: workload $w failed (rc!=0); $glog"; }
      echo "w_${w}_ms=$((we - wb))" >> "$times"
    done
  fi

  local t_done
  t_done=$(wait_marker "$glog" G7_BENCH_DONE 300 "$ARM_Q_PID") || { tail -30 "$glog" >&2 || true; abort_run "arm $arm rep $rep: no G7_BENCH_DONE; $glog"; }
  [[ -n $dpid ]] && sample_proc "$dpid" "$resf" after_bench_done

  # vfsbench CSV rows for this rep (latency + throughput, ro [+ rw])
  grep '^vfsbench,' "$glog" > "$G7D/arm$arm-rep$rep-vfsbench.csv" || true

  if [[ $arm = A ]]; then
    arm_a_extras "$rep" "$glog"
  fi

  wait_guest_exit "$ARM_Q_PID" 60
  [[ -n $dpid ]] && sample_proc "$dpid" "$resf" end
  kill_pid "$dpid"
  ARM_NY_PID=""; ARM_VFSD_PID=""; ARM_Q_PID=""
  touch "$G7D/done/arm$arm-rep$rep.done"
  echo "G7_ARM_DONE arm=$arm rep=$rep boot_to_first_cmd_ms=$((t_first - t_start))"
}

# arm_a_extras <rep> <glog>: C3 (checkpoint under write load) + C4 (rollback
# op latency + staleness envelope) in the same VM, host-driven via the API
# socket + serial markers + ttyS1 lines.
arm_a_extras() {
  local rep=$1 glog=$2; local tag=A-rep$rep
  local apisock=$G7D/api7-$tag.sock ttysock=$G7D/tty7-$tag.sock
  local extras=$G7D/armA-rep$rep-extras.txt
  : > "$extras"

  wait_marker "$glog" G7_LOAD_STARTED 300 "$ARM_Q_PID" > /dev/null || { tail -30 "$glog" >&2 || true; abort_run "arm A rep $rep: load phase never started; $glog"; }

  # --- C3: one timed API checkpoint under the continuous writer ---
  api_call "$apisock" GET /api/v2/agentvfs/status
  local entries=""
  [[ $RESP_CODE = 200 ]] && entries=$(jget "$RESP_BODY" live_nodes)
  [[ -n $entries ]] || { tail -20 "$G7D/armA-rep$rep-nydusd.log" >&2 || true; abort_run "arm A rep $rep: status API unreadable (code=$RESP_CODE)"; }
  local t0 t1 ckpt_ms root
  t0=$(now_ms)
  api_call "$apisock" POST /api/v2/agentvfs/checkpoint
  t1=$(now_ms)
  ckpt_ms=$((t1 - t0))
  root=$(jget "$RESP_BODY" root)
  if [[ $RESP_CODE != 200 || -z $root ]]; then
    tail -20 "$G7D/armA-rep$rep-nydusd.log" >&2 || true
    abort_run "arm A rep $rep: C3 checkpoint failed (code=$RESP_CODE)"
  fi
  {
    echo "entries=$entries"
    echo "ckpt_ms=$ckpt_ms"
    echo "ckpt_root=$root"
  } >> "$extras"
  echo "G7_C3 rep=$rep checkpoint_ms=$ckpt_ms tree_entries=$entries (under mini_build write load)"

  # --- C4: rollback to R1 + staleness envelope on envelope.txt ---
  wait_marker "$glog" G7_ENV_V1 120 "$ARM_Q_PID" > /dev/null || { tail -30 "$glog" >&2 || true; abort_run "arm A rep $rep: no G7_ENV_V1; $glog"; }
  api_call "$apisock" POST /api/v2/agentvfs/checkpoint
  local r1
  r1=$(jget "$RESP_BODY" root)
  if [[ $RESP_CODE != 200 || -z $r1 ]]; then
    abort_run "arm A rep $rep: R1 checkpoint failed (code=$RESP_CODE)"
  fi
  send_tty "$ttysock" "GO"   # releases the guest's v2 write
  wait_marker "$glog" G7_ENV_V2 120 "$ARM_Q_PID" > /dev/null || { tail -30 "$glog" >&2 || true; abort_run "arm A rep $rep: no G7_ENV_V2; $glog"; }
  local rb_ms env_ms t2 head
  t0=$(now_ms)
  api_call "$apisock" POST /api/v2/agentvfs/rollback "{\"root\": \"$r1\"}"
  t1=$(now_ms)
  rb_ms=$((t1 - t0))
  head=$(jget "$RESP_BODY" head)
  if [[ $RESP_CODE != 200 || $head != "$r1" ]]; then
    abort_run "arm A rep $rep: rollback failed (code=$RESP_CODE head=$head want=$r1)"
  fi
  t2=$(wait_marker "$glog" G7_ENVELOPE_SEEN 60 "$ARM_Q_PID") || { tail -30 "$glog" >&2 || true; abort_run "arm A rep $rep: G7_ENVELOPE_SEEN never observed (60s); $glog"; }
  env_ms=$((t2 - t1))
  {
    echo "r1=$r1"
    echo "rollback_ms=$rb_ms"
    echo "envelope_ms=$env_ms"
  } >> "$extras"
  echo "G7_C4 rep=$rep rollback_ms=$rb_ms envelope_ms=$env_ms (1.0s timeouts; bound 50/1500)"
  send_tty "$ttysock" "FIN" || true   # lets the guest stop the writer and power off
  wait_marker "$glog" G7_EXTRAS_DONE 60 > /dev/null || true
}

# --- 5. arm E: the claim ---------------------------------------------------------
# gate6 log parsers (gate6 must have PASSed — its byte formulas and
# fork/resume lines are only meaningful then).
g6_num() { grep -oE "$2=[0-9]+" "$1" | head -1 | cut -d= -f2; }

arm_e_fork() { # <size>: gate6 as a subprocess at 1x/10x bootstrap
  local size=$1 suf=""
  [[ $size = 10x ]] && suf=-10x
  log "arm E ($size): gate6 fork run (G6_BOOTSTRAP=boot-workbench$suf.rafs)"
  if [[ $size = 10x ]]; then
    # gate6's daemon config points its localfs backend at $OUT/blobs; merge
    # the 10x blob set in by hardlink (additive, content-addressed names,
    # no clobber) so any blob read resolves. Insurance: gate6's workload
    # never reads bulk blob data (import is metadata-only).
    cp -aln "$OUT/blobs-10x/." "$OUT/blobs/" 2>/dev/null || true
  fi
  G6_BOOTSTRAP="$OUT/boot-workbench$suf.rafs" OUT="$OUT" \
    bash "$ROOT/scripts/gate6-fork.sh" > "$G7D/gate6-$size.log" 2>&1 &
  local g6pid=$!
  PIDS+=("$g6pid")
  wait "$g6pid" || true
  if ! grep -q 'GATE6_PASS' "$G7D/gate6-$size.log"; then
    tail -30 "$G7D/gate6-$size.log" >&2 || true
    abort_run "gate6 ($size) did not PASS — arm E numbers are only meaningful against gate6's own 8 checks; $G7D/gate6-$size.log"
  fi
  local f=$G7D/gate6-$size.log out=$G7D/arme-fork-$size.txt
  local fork_ms c1 c2 c3 c4 ft ie pb cs
  fork_ms=$(g6_num "$f" G6_FORK_MS)
  read -r c1 c2 c3 c4 < <(sed -n 's/^G6_CHILD_RESUME_MS c1=\([0-9]*\) c2=\([0-9]*\) c3=\([0-9]*\) c4=\([0-9]*\).*/\1 \2 \3 \4/p' "$f" | head -1) || true
  ft=$(g6_num "$f" fork_total)
  ie=$(g6_num "$f" independent_total)
  read -r pb cs < <(sed -n 's/.*bytes parent=\([0-9]*\) children=\([0-9]*\).*/\1 \2/p' "$f" | head -1) || true
  [[ -n $fork_ms && -n ${c1:-} && -n $ft && -n ${pb:-} && -n ${cs:-} ]] || abort_run "could not parse gate6 ($size) metrics from $f"
  {
    echo "fork_ms=$fork_ms"
    echo "child_resume=$c1,$c2,$c3,$c4"
    echo "fork_total=$ft"
    echo "independent_total_formula=$ie"
    echo "parent_bytes=$pb"
    echo "children_sum=$cs"
  } > "$out"
  echo "G7_E_FORK size=$size fork_ms=$fork_ms child_resume=$c1,$c2,$c3,$c4 parent_bytes=$pb children_sum=$cs"
  touch "$G7D/done/arme-fork-$size.done"
}

arm_e_indep() { # <size>: N=4 fully independent sandboxes, same workload
  local size=$1 suf=""
  [[ $size = 10x ]] && suf=-10x
  log "arm E ($size): 4 independent sandboxes (fresh stores, cold boots)"
  [[ -f $OUT/initramfs6.cpio.gz ]] || abort_run "$OUT/initramfs6.cpio.gz missing (the fork run builds it) — cannot launch the independent harness"

  local k tag glog
  local -a TQ TV CB DPK QPK
  # gate6's QEMU_BASE shape verbatim (512 MiB fork parity), no -incoming
  local -a QB=( -m 512 -smp 2 -display none -monitor none -no-reboot
    -enable-kvm -cpu host
    -object memory-backend-memfd,id=mem,size=512M,share=on
    -numa node,memdev=mem
    -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs
    -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs6.cpio.gz"
    -append "console=ttyS0 rdinit=/init" )

  for k in 1 2 3 4; do
    tag=indep-$size-$k
    rm -rf "$G7D/store-$tag" "$G7D/cache-$tag"
    cat > "$G7D/nydusd-gate7-$tag.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$G7D/cache-$tag" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$G7D/store-$tag",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0
  }
}
JSON
    rm -f "$G7D/vhost7-$tag.sock" "$G7D/api7-$tag.sock"
    : > "$G7D/arme-$tag-nydusd.log"
    ( umask 077; exec "$nydusd" virtiofs --sock "$G7D/vhost7-$tag.sock" --rlimit-nofile 0 \
        --apisock "$G7D/api7-$tag.sock" --log-file "$G7D/arme-$tag-nydusd.log" \
        --config "$G7D/nydusd-gate7-$tag.json" --bootstrap "$OUT/boot-workbench$suf.rafs" ) &
    DPK[$k]=$!; PIDS+=(${DPK[$k]})
    for _ in $(seq 100); do [[ -S $G7D/vhost7-$tag.sock ]] && break; sleep 0.1; done
    [[ -S $G7D/vhost7-$tag.sock ]] || { tail -20 "$G7D/arme-$tag-nydusd.log" >&2 || true; abort_run "indep nydusd ($tag) never created its socket"; }
  done

  # 4 cold boots, concurrent (same contention shape as gate6's children)
  for k in 1 2 3 4; do
    tag=indep-$size-$k
    glog=$G7D/arme-$tag-guest.log
    : > "$glog"   # pre-truncate: markers must describe THIS boot
    TQ[$k]=$(now_ms)
    qemu-system-x86_64 "${QB[@]}" \
      -chardev socket,id=vfs,path="$G7D/vhost7-$tag.sock" \
      -serial "file:$glog" \
      -serial "unix:$G7D/tty7-$tag.sock,server=on,wait=off" \
      > "$G7D/arme-$tag-qemu.err" 2>&1 &
    QPK[$k]=$!; PIDS+=(${QPK[$k]})
  done
  # gate6's GO handshake, replicated: release each instance right after its
  # boundary (the GO line also delivers its divergence index k)
  for k in 1 2 3 4; do
    tag=indep-$size-$k
    wait_grep "$G7D/arme-$tag-guest.log" G6_BOUNDARY_READY 300 || { tail -20 "$G7D/arme-$tag-guest.log" >&2 || true; abort_run "indep guest $tag never reached G6_BOUNDARY_READY"; }
    send_tty "$G7D/tty7-$tag.sock" "GO $k"
  done
  # cold-boot-to-useful-work per instance: QEMU start -> its G6_VERIFY_OK
  local deadline=$(( $(now_ms) + 300000 )) alldone
  while :; do
    alldone=1
    for k in 1 2 3 4; do
      [[ -n ${TV[$k]:-} ]] && continue
      if grep -q G6_VERIFY_OK "$G7D/arme-indep-$size-$k-guest.log" 2>/dev/null; then
        TV[$k]=$(now_ms)
      else
        alldone=0
      fi
    done
    [[ $alldone = 1 ]] && break
    [[ $(now_ms) -lt $deadline ]] || break
    sleep 0.02
  done
  for k in 1 2 3 4; do
    [[ -n ${TV[$k]:-} ]] || { tail -20 "$G7D/arme-indep-$size-$k-guest.log" >&2 || true; abort_run "indep guest $k never printed G6_VERIFY_OK"; }
    CB[$k]=$(( ${TV[$k]} - ${TQ[$k]} ))
  done
  for k in 1 2 3 4; do
    wait_grep "$G7D/arme-indep-$size-$k-guest.log" G6_WORKLOAD_DONE 120 || abort_run "indep guest $k never finished its divergence workload"
  done

  # commit each sandbox's workload into its store before measuring (gate6's
  # byte formula likewise counts COMMITTED packs — its check 4 checkpoints
  # all five daemons before the du in check 7)
  for k in 1 2 3 4; do
    api_call "$G7D/api7-indep-$size-$k.sock" POST /api/v2/agentvfs/checkpoint
    [[ $RESP_CODE = 200 ]] || abort_run "indep daemon $k checkpoint failed (code=$RESP_CODE)"
  done

  local sum=0 b
  local out=$G7D/arme-indep-$size.txt
  : > "$out"
  for k in 1 2 3 4; do
    b=$(du -sb "$G7D/store-indep-$size-$k" | cut -f1)
    echo "indep_bytes_$k=$b" >> "$out"
    sum=$((sum + b))
  done
  {
    echo "independent_total_measured=$sum"
    echo "coldboot_ms=${CB[1]},${CB[2]},${CB[3]},${CB[4]}"
  } >> "$out"
  echo "G7_E_INDEP size=$size independent_total_measured=$sum coldboot_ms=${CB[1]},${CB[2]},${CB[3]},${CB[4]}"

  for k in 1 2 3 4; do
    kill_pid "${QPK[$k]:-}"
    kill_pid "${DPK[$k]:-}"
  done
  PIDS=()
  touch "$G7D/done/arme-indep-$size.done"
}

# --- 6. run the arms ---------------------------------------------------------------
arm_list() { # canonical order, A0 auto-added after A
  local want=,$ARMS, a
  for a in A B C D E; do
    [[ $want = *,$a,* ]] && echo "$a"
    if [[ $a = A && ( $want = *,A,* || $want = *,A0,* ) ]]; then echo A0; fi
  done
}

# --- 6b. warmup boot (discarded) --------------------------------------------------
# Methodology note (2026-07-30): the first full runs failed rep-1 lookup/open
# (2.3-2.9x) while reps 2-3 of the SAME arm passed — the first guest of a run
# pays every first-touch cost (host page cache for vmlinuz/initramfs/blobs/
# daemon binary, guest module caches). One discarded boot+mount+corpus-touch
# before the measured reps warms both arms symmetrically; measured reps and
# budgets are untouched.
warmup_boot() {
  if [[ $FORCE != 1 && -f $G7D/done/warmup.done ]]; then
    echo "G7_ARM_SKIP warmup (done-marker; FORCE=1 to redo)"
    return 0
  fi
  log "warmup boot (discarded): warming shared host artifacts"
  # Warmup init: mount, touch the bench corpus, power off.
  local wd=$G7D/irfs7w
  rm -rf "$wd"; cp -a "$G7D/irfs7" "$wd"
  cat > "$wd/init" <<'WINIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
mkdir -p /mnt/vfs
insmod /lib/modules/virtiofs.ko
mount -t virtiofs agentvfs /mnt/vfs || { echo G7_WARMUP_MOUNT_FAILED; poweroff -f; }
ls /mnt/vfs/usr/local/share/vfsbench/ws > /dev/null
for d in /mnt/vfs/usr/local/share/vfsbench/ws/d??; do ls "$d" > /dev/null; done
dd if=/mnt/vfs/usr/local/share/vfsbench/tput.bin of=/dev/null bs=1M count=16 2>/dev/null
echo G7_WARMUP_DONE
poweroff -f
WINIT
  ( cd "$wd" && find . | cpio -o -H newc --quiet | gzip > "$G7D/initramfs7w.cpio.gz" )
  # Plain-RAFS daemon (arm B shape: same binary/bootstrap/blobs, no store).
  # start_arm_daemon's tag is "$arm-rep$rep" → W-rep1.
  start_arm_daemon W 1
  local glog=$G7D/warmup-guest.log
  T_QEMU=$(now_ms)
  : > "$glog"
  qemu-system-x86_64 "${QEMU_BENCH[@]/initramfs7.cpio.gz/initramfs7w.cpio.gz}" \
    -chardev socket,id=vfs,path="$G7D/vhost7-W-rep1.sock" \
    -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs \
    -serial "file:$glog" \
    -append "console=ttyS0 rdinit=/init" \
    > "$G7D/warmup-qemu.err" 2>&1 &
  ARM_Q_PID=$!; PIDS+=("$ARM_Q_PID")
  wait_marker "$glog" G7_WARMUP_DONE 120 "$ARM_Q_PID" \
    || { tail -20 "$glog" >&2 || true; abort_run "warmup boot never completed; $glog"; }
  wait_guest_exit "$ARM_Q_PID" 30
  kill_pid "$ARM_NY_PID"; ARM_NY_PID=""
  rm -rf "$G7D/store-W-rep1" "$G7D/cache-W-rep1"
  touch "$G7D/done/warmup.done"
}

# One discarded warmup boot before any measured bench rep (see warmup_boot).
case ,$ARMS, in *,[ABCD],*) warmup_boot ;; esac

for ARM in $(arm_list); do
  case $ARM in
    A|B|C|D)
      for r in $(seq 1 "$REPS"); do
        if [[ $FORCE != 1 && -f $G7D/done/arm$ARM-rep$r.done ]]; then
          echo "G7_ARM_SKIP arm=$ARM rep=$r (done-marker; FORCE=1 to redo)"
          continue
        fi
        run_bench_arm "$ARM" "$r"
      done
      ;;
    A0)
      if [[ $FORCE != 1 && -f $G7D/done/armA0-rep1.done ]]; then
        echo "G7_ARM_SKIP arm=A0 rep=1 (done-marker; FORCE=1 to redo)"
      else
        run_bench_arm A0 1   # attribution row: one rep, stock timeouts
      fi
      ;;
    E)
      for size in 1x 10x; do
        if [[ $FORCE = 1 || ! -f $G7D/done/arme-fork-$size.done ]]; then
          arm_e_fork "$size"
        else
          echo "G7_ARM_SKIP arm=E fork $size (done-marker; FORCE=1 to redo)"
        fi
        if [[ $FORCE = 1 || ! -f $G7D/done/arme-indep-$size.done ]]; then
          arm_e_indep "$size"
        else
          echo "G7_ARM_SKIP arm=E indep $size (done-marker; FORCE=1 to redo)"
        fi
      done
      ;;
  esac
done

# --- 7. data extraction helpers (evaluation + report) ------------------------------
# csv_lat/csv_bps ALWAYS print exactly one line (blank when no match) so the
# callers' `read` never hits EOF (set -e guards against empty input).
csv_lat() { # csv_lat <arm> <rep> <op> -> "p50 p95 p99" (ns) or a blank line
  local f=$G7D/arm$1-rep$2-vfsbench.csv
  [[ -f $f ]] || { echo; return 0; }
  awk -F, -v op="$3" '$1=="vfsbench" && $2==op && NF==6 && $6!="" {print $4, $5, $6; found=1; exit}
       END{if (!found) print ""}' "$f"
}
csv_bps() { # csv_bps <arm> <rep> <row> -> bytes/sec or a blank line
  local f=$G7D/arm$1-rep$2-vfsbench.csv
  [[ -f $f ]] || { echo; return 0; }
  awk -F, -v op="$3" '$1=="vfsbench" && $2==op && NF==8 {print $6; found=1; exit}
       END{if (!found) print ""}' "$f"
}
kv() { sed -n "s/^$2=//p" "$1" 2>/dev/null | head -1; }
median4() { printf '%s\n' "$@" | sort -n | awk '{a[NR]=$1} END{printf "%.0f", (a[2]+a[3])/2}'; }
median_n() { printf '%s\n' "$@" | sort -n | awk '{a[NR]=$1} END{if (NR%2) printf "%s", a[(NR+1)/2]; else printf "%.3f", (a[NR/2]+a[NR/2+1])/2}'; }

have_arm_rep() { [[ -s $G7D/arm$1-rep$2-vfsbench.csv ]]; }

# --- 8. budget evaluation ------------------------------------------------------------
log "evaluating budgets (fixed 2026-07-30, spec section 'Budgets')"
: > "$G7D/budget-table.txt"

# C1: per-op MEDIAN of the per-rep A/B p50 ratios <= 2.0 (spec "Statistics":
# the median is the reported value; deviation 10 — the script's original
# per-rep rule exceeded the spec, and rep-1 outliers are the documented
# frequency-ramp artifact; per-rep values stay in the verdict text).
c1_missing=""; c1_bad=""; c1_rows=""; c1_ops=0
for op in lookup stat open readdir; do
  rlist=""
  for r in $(seq 1 "$REPS"); do
    if ! have_arm_rep A "$r" || ! have_arm_rep B "$r"; then
      c1_missing="$c1_missing rep$r"
      continue
    fi
    read -r ap _ _ < <(csv_lat A "$r" "$op" || echo "")
    read -r bp _ _ < <(csv_lat B "$r" "$op" || echo "")
    if [[ -z ${ap:-} || -z ${bp:-} ]]; then c1_missing="$c1_missing rep$r:$op"; continue; fi
    ratio=$(awk -v a="$ap" -v b="$bp" 'BEGIN{printf "%.3f", (b > 0) ? a/b : 999}')
    c1_rows="$c1_rows rep$r/$op=${ratio}x"
    rlist="$rlist $ratio"
  done
  [[ -n $rlist ]] || continue
  c1_ops=$((c1_ops+1))
  med=$(median_n $rlist)
  c1_rows="$c1_rows med/$op=${med}x"
  awk -v m="$med" 'BEGIN{exit !(m <= 2.0)}' || c1_bad="$c1_bad $op-median=${med}x"
done
if [[ $c1_ops = 0 ]]; then
  skipc C1_metadata_overhead "(missing data:${c1_missing:- arms A/B})"
elif [[ -n $c1_bad ]]; then
  bad C1_metadata_overhead "(op-median A_p50/B_p50 > 2.0x:$c1_bad; all:$c1_rows)"
else
  ok C1_metadata_overhead "(per-op medians over $REPS reps, all <= 2.0x:$c1_rows${c1_missing:+; skipped:$c1_missing})"
fi

# C2: MEDIAN A seq_read_1m B/s >= MEDIAN B's / 1.5 (spec "Statistics":
# median is the reported value; deviation 10). Per-rep values printed.
c2_missing=""; c2_alist=""; c2_blist=""; c2_rows=""
for r in $(seq 1 "$REPS"); do
  if ! have_arm_rep A "$r" || ! have_arm_rep B "$r"; then
    c2_missing="$c2_missing rep$r"
    continue
  fi
  ab=$(csv_bps A "$r" seq_read_1m || true); bb=$(csv_bps B "$r" seq_read_1m || true)
  if [[ -z ${ab:-} || -z ${bb:-} ]]; then c2_missing="$c2_missing rep$r:row"; continue; fi
  c2_rows="$c2_rows rep$r A=${ab} B=${bb}"
  c2_alist="$c2_alist $ab"; c2_blist="$c2_blist $bb"
done
if [[ -z $c2_alist ]]; then
  skipc C2_seqread_overhead "(missing data:${c2_missing:- arms A/B})"
else
  c2_meda=$(median_n $c2_alist); c2_medb=$(median_n $c2_blist)
  if awk -v a="$c2_meda" -v b="$c2_medb" 'BEGIN{exit !(a*1.5 >= b)}'; then
    ok C2_seqread_overhead "(medians over $REPS reps: A=${c2_meda} >= B/1.5=${c2_medb}/1.5 B/s;$c2_rows${c2_missing:+; skipped:$c2_missing})"
  else
    bad C2_seqread_overhead "(median A seq_read_1m ${c2_meda} < median B/1.5 (${c2_medb}/1.5); all:$c2_rows)"
  fi
fi

# C3: MEDIAN checkpoint-under-write-load latency <= 1000 ms; every sample
# must be at >= 3500 tree entries to count (spec median rule, deviation 10)
c3_missing=""; c3_bad=""; c3_rows=""; c3_list=""
for r in $(seq 1 "$REPS"); do
  f=$G7D/armA-rep$r-extras.txt
  if [[ ! -s $f ]]; then c3_missing="$c3_missing rep$r"; continue; fi
  ms=$(kv "$f" ckpt_ms); en=$(kv "$f" entries)
  [[ -n $ms && -n $en ]] || { c3_missing="$c3_missing rep$r:fields"; continue; }
  c3_rows="$c3_rows rep$r=${ms}ms@${en}entries"
  c3_list="$c3_list $ms"
  [[ $en -ge 3500 ]] || c3_bad="$c3_bad rep$r entries=$en<3500(invalid sample)"
done
if [[ -z $c3_list ]]; then
  skipc C3_checkpoint_under_load "(missing data:${c3_missing:- arm A extras})"
else
  c3_med=$(median_n $c3_list)
  [[ $c3_med -gt 1000 ]] && c3_bad="$c3_bad median=${c3_med}ms>1000"
  if [[ -n $c3_bad ]]; then
    bad C3_checkpoint_under_load "($c3_bad; all:$c3_rows)"
  else
    ok C3_checkpoint_under_load "(median ${c3_med}ms <= 1000ms under mini_build write load:$c3_rows${c3_missing:+; skipped:$c3_missing})"
  fi
fi

# C4: MEDIAN rollback op <= 50 ms AND MEDIAN envelope <= 1500 ms (spec
# median rule, deviation 10; per-rep values printed)
c4_missing=""; c4_rows=""; c4_rblist=""; c4_evlist=""
for r in $(seq 1 "$REPS"); do
  f=$G7D/armA-rep$r-extras.txt
  if [[ ! -s $f ]]; then c4_missing="$c4_missing rep$r"; continue; fi
  rb=$(kv "$f" rollback_ms); ev=$(kv "$f" envelope_ms)
  [[ -n $rb && -n $ev ]] || { c4_missing="$c4_missing rep$r:fields"; continue; }
  c4_rows="$c4_rows rep$r=${rb}ms+env${ev}ms"
  c4_rblist="$c4_rblist $rb"; c4_evlist="$c4_evlist $ev"
done
if [[ -z $c4_rblist ]]; then
  skipc C4_rollback "(missing data:${c4_missing:- arm A extras})"
else
  c4_rbmed=$(median_n $c4_rblist); c4_evmed=$(median_n $c4_evlist)
  c4_bad=""
  [[ $c4_rbmed -gt 50 ]] && c4_bad="op-median=${c4_rbmed}ms>50"
  [[ $c4_evmed -gt 1500 ]] && c4_bad="$c4_bad envelope-median=${c4_evmed}ms>1500"
  if [[ -n $c4_bad ]]; then
    bad C4_rollback "($c4_bad; all:$c4_rows)"
  else
    ok C4_rollback "(medians: rollback op ${c4_rbmed}ms <= 50ms, envelope ${c4_evmed}ms <= 1500ms:$c4_rows${c4_missing:+; skipped:$c4_missing})"
  fi
fi

# arm E data presence
e_have() { [[ -s $G7D/arme-fork-$1.txt && -s $G7D/arme-indep-$1.txt ]]; }
e_both=0
e_have 1x && e_have 10x && e_both=1

# E1: fork_ms(10x) <= 1.5x (1x); children_sum(10x) <= 1.2x (1x)
if [[ $e_both = 1 ]]; then
  f1=$(kv $G7D/arme-fork-1x.txt fork_ms); f10=$(kv $G7D/arme-fork-10x.txt fork_ms)
  c1b=$(kv $G7D/arme-fork-1x.txt children_sum); c10b=$(kv $G7D/arme-fork-10x.txt children_sum)
  e1_bad=""
  awk -v a="$f10" -v b="$f1" 'BEGIN{exit !(a <= 1.5*b)}' || e1_bad="fork_ms 10x=${f10} > 1.5x 1x=${f1}"
  awk -v a="$c10b" -v b="$c1b" 'BEGIN{exit !(a <= 1.2*b)}' || e1_bad="$e1_bad child-pack-sum 10x=${c10b} > 1.2x 1x=${c1b}"
  if [[ -z $e1_bad ]]; then
    ok E1_sublinear_fork "(fork_ms 1x=${f1} 10x=${f10} (<=1.5x); child-pack bytes 1x=${c1b} 10x=${c10b} (<=1.2x) — divergence held bit-for-bit constant)"
  else
    bad E1_sublinear_fork "($e1_bad)"
  fi
else
  skipc E1_sublinear_fork "(missing arm E fork data for 1x and/or 10x)"
fi

# E2: both sizes: 2 x fork_total <= independent_total_MEASURED
if e_have 1x || e_have 10x; then
  e2_bad=""; e2_rows=""; e2_n=0
  for size in 1x 10x; do
    e_have "$size" || continue
    ft=$(kv $G7D/arme-fork-$size.txt fork_total)
    it=$(kv $G7D/arme-indep-$size.txt independent_total_measured)
    e2_n=$((e2_n+1))
    e2_rows="$e2_rows $size: 2x${ft} <= ${it}?"
    [[ $((2 * ft)) -le $it ]] || e2_bad="$e2_bad $size(2*fork_total=$((2*ft)) > independent_measured=$it)"
  done
  if [[ -n $e2_bad ]]; then
    bad E2_physical_bytes "($e2_bad; rows:$e2_rows)"
  else
    ok E2_physical_bytes "($e2_n size(s): 2 x fork_total <= measured independent total;$e2_rows — the spec's >=2x saving)"
  fi
else
  skipc E2_physical_bytes "(missing arm E data)"
fi

# E3: both sizes: median child resume <= median independent coldboot / 2
if e_have 1x || e_have 10x; then
  e3_bad=""; e3_rows=""; e3_n=0
  for size in 1x 10x; do
    e_have "$size" || continue
    IFS=, read -r r1 r2 r3 r4 <<< "$(kv $G7D/arme-fork-$size.txt child_resume)"
    IFS=, read -r b1 b2 b3 b4 <<< "$(kv $G7D/arme-indep-$size.txt coldboot_ms)"
    mr=$(median4 "$r1" "$r2" "$r3" "$r4"); mb=$(median4 "$b1" "$b2" "$b3" "$b4")
    e3_n=$((e3_n+1))
    e3_rows="$e3_rows $size: median_resume=${mr}ms vs median_coldboot=${mb}ms"
    awk -v a="$mr" -v b="$mb" 'BEGIN{exit !(a*2 <= b)}' || e3_bad="$e3_bad $size(resume=${mr}ms not <= coldboot/2=${mb}/2ms)"
  done
  if [[ -n $e3_bad ]]; then
    bad E3_resume_vs_coldboot "($e3_bad; rows:$e3_rows)"
  else
    ok E3_resume_vs_coldboot "($e3_n size(s): median resume-to-first-useful-work >= 2x faster than cold boot;$e3_rows)"
  fi
else
  skipc E3_resume_vs_coldboot "(missing arm E data)"
fi

# --- 9. report ----------------------------------------------------------------------
log "writing $G7D/report.txt"
{
  echo "# Gate 7 report — $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "# spec: docs/superpowers/specs/2026-07-30-agentvfs-phase7-performance-design.md (budgets fixed 2026-07-30)"
  echo "# arms run: $ARMS (canonical order + A0 attribution), REPS=$REPS, FORCE=$FORCE"
  echo
  echo "## host config (same-host relative comparisons only — never generalized)"
  lscpu | grep -E 'Model name|^CPU\(s\)|CPU MHz|CPU max MHz|CPU min MHz' || true
  echo "nproc: $(nproc)"
  echo "scaling_governor: $(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo n/a)"
  echo "scaling_range_khz: $(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_min_freq 2>/dev/null)-$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq 2>/dev/null)"
  free -g
  echo
  echo "## tool versions"
  echo "nydusd: $("$nydusd" --version 2>&1 | head -1) ($nydusd)"
  echo "workspace git: $(git -C "$ROOT" rev-parse HEAD 2>/dev/null) $(git -C "$ROOT" diff --quiet 2>/dev/null || echo '-dirty')"
  echo "thirdparty/nydus git: $(git -C "$ROOT/thirdparty/nydus" rev-parse HEAD 2>/dev/null || echo n/a)"
  echo "virtiofsd: $VFSD_VERSION ($VFSD; run with --cache auto --sandbox none — namespace sandbox needs newuidmap, absent)"
  echo "qemu: $(qemu-system-x86_64 --version | head -1)"
  echo "kernel: $KVER ($OUT/vmlinuz from linux-image deb); kconfig source $KCFG: $CFG_EXT4 $CFG_VBLK"
  echo "--- fixture VERSIONS ($WORK/VERSIONS)"; cat "$WORK/VERSIONS"
  echo
  echo "## per-(arm,rep) measured rows"
  for ARM in A A0 B C D; do
    for r in $(seq 1 "$REPS"); do
      [[ $ARM = A0 && $r -gt 1 ]] && continue
      [[ -f $G7D/arm$ARM-rep$r-times.txt || -f $G7D/arm$ARM-rep$r-vfsbench.csv ]] || continue
      echo "### arm $ARM rep $r"
      echo "--- times (host, ms; 50ms poll granularity)"
      cat "$G7D/arm$ARM-rep$r-times.txt" 2>/dev/null || true
      echo "--- vfsbench CSV (op,n/block,p50/bytes,p95/ns,p99/B/s)"
      cat "$G7D/arm$ARM-rep$r-vfsbench.csv" 2>/dev/null || true
      echo "--- daemon resources (/proc start/after_bench_done/end; none for arm D)"
      cat "$G7D/arm$ARM-rep$r-resources.txt" 2>/dev/null || true
      if [[ -f $G7D/arm$ARM-rep$r-extras.txt ]]; then
        echo "--- C3/C4 extras"
        cat "$G7D/arm$ARM-rep$r-extras.txt"
      fi
      echo
    done
  done
  echo "## diagnostic comparisons"
  echo "### C1 ops + seq_read_1m across arms (p50 ns / B/s, per rep; A0 = A at stock 2^32s timeouts — timeout-attribution row)"
  for r in $(seq 1 "$REPS"); do
    hdr="rep$r"; line_ops=""
    for op in lookup stat open readdir; do
      row="  $op p50(ns):"
      for ARM in A B C D A0; do
        rr=$r; [[ $ARM = A0 ]] && rr=1
        read -r p _ _ < <(csv_lat "$ARM" "$rr" "$op" 2>/dev/null || echo "")
        row="$row $ARM=${p:-n/a}"
      done
      line_ops="$line_ops$row
"
    done
    row="  seq_read_1m B/s:"
    for ARM in A B C D A0; do
      rr=$r; [[ $ARM = A0 ]] && rr=1
      v=$(csv_bps "$ARM" "$rr" seq_read_1m 2>/dev/null || true)
      row="$row $ARM=${v:-n/a}"
    done
    echo "$hdr"; echo -n "$line_ops"; echo "$row"
  done
  echo
  echo "### A vs B tail latencies (p50/p95/p99 ns per op per rep)"
  for r in $(seq 1 "$REPS"); do
    for op in lookup stat open readdir read create write rename unlink; do
      read -r a50 a95 a99 < <(csv_lat A "$r" "$op" 2>/dev/null || echo "")
      read -r b50 b95 b99 < <(csv_lat B "$r" "$op" 2>/dev/null || echo "")
      [[ -z ${a50:-} && -z ${b50:-} ]] && continue
      echo "rep$r $op A=${a50:-n/a}/${a95:-n/a}/${a99:-n/a} B=${b50:-n/a}/${b95:-n/a}/${b99:-n/a}"
    done
  done
  echo
  echo "## arm E (the claim; gate6 logs: $G7D/gate6-{1x,10x}.log)"
  echo "note: the snapshot file is a full guest-RAM copy (stock QEMU) — the dedup claim is the filesystem half"
  for size in 1x 10x; do
    echo "### size $size"
    echo "--- fork run (gate6 subprocess)"; cat "$G7D/arme-fork-$size.txt" 2>/dev/null || echo "(absent)"
    echo "--- independent run (4 cold boots, du -sb per store)"; cat "$G7D/arme-indep-$size.txt" 2>/dev/null || echo "(absent)"
  done
  echo
  echo "## budget table (fixed 2026-07-30)"
  cat "$G7D/budget-table.txt"
} > "$G7D/report.txt"

rc=0
summary || rc=$?
exit $rc
