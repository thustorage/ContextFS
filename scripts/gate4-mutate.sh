#!/usr/bin/env bash
# Gate 4 mutation ladder (spec: docs/superpowers/specs/2026-07-29-agentvfs-phase4-durability-design.md,
# section "The mutation ladder"). One guest runs all 7 rungs against the
# mounted layer (at /mnt/vfs; no pivot_root — Gate 3 covers root-on-layer),
# printing RUNG<n>_GUEST_OK markers; the host then triggers a Tier 3
# checkpoint (SIGUSR1) and asserts the committed tree with store_dump:
#
#   1 metadata burst      create/stat/rename/unlink storm
#   2 executable replace  exec v1 from the base, overwrite, exec v2 (copy-up)
#   3 archive extraction  ~1,000-file tar with hardlinks/symlinks/fifo
#   4 mini-build mix      static probe, compile-shaped many-file I/O (the
#                         documented narrowing: no real in-guest gcc — Phase 7
#                         uses a full image)
#   5 sqlite              static sqlite3, 10k rows across 10 transactions,
#                         PRAGMA integrity_check
#   6 large + sparse      512 MiB dd (staged whole-file: backend RSS grows by
#                         ~file size — printed, not asserted); sparse write
#                         beyond the 1 GiB Phase 3 v1 limit must fail EFBIG
#   7 random writes       dd conv=notrunc at random offsets, sha256-verified
#                         guest-side against a ramfs reference copy
#
# Idempotent: reuses $OUT (/tmp/p0) artifacts + the workbench fixture; fresh
# pack store per run. Prints GATE4_MUTATE_PASS <rung> per rung and one
# summary line; exit 0 only when every rung passes.
# Logs: $OUT/gate4-mutate-guest.log, $OUT/gate4-mutate-nydusd.log.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
WORK=$OUT/workbench
KVER=$(uname -r)
STORE=$OUT/store4m
GLOG=$OUT/gate4-mutate-guest.log
NLOG=$OUT/gate4-mutate-nydusd.log
SOCK=$OUT/vhost4m.sock

log() { printf '\n=== %s\n' "$*" >&2; }

# kill_pid <pid>: SIGTERM, wait up to 3 s, escalate to SIGKILL (an unbounded
# wait can deadlock the EXIT trap if a daemon ever fails to exit).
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

# --- 1. builds + fixture -------------------------------------------------------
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

# --- 2. initramfs (busybox + /bench inputs) -------------------------------------
log "building initramfs"
rm -rf "$OUT/irfs4m"; mkdir -p "$OUT/irfs4m"/{bin,proc,sys,dev,mnt,bench,tmp,lib/modules}
cp "$(command -v busybox)" "$OUT/irfs4m/bin/busybox"
( cd "$OUT/irfs4m/bin" && for f in $(./busybox --list); do
    [[ $f = busybox ]] && continue
    ln -sf busybox "$f"
  done )
ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
case "$ko" in
  *.zst) zstd -dq -c "$ko" > "$OUT/irfs4m/lib/modules/virtiofs.ko" ;;
  *.xz)  xz -dc "$ko" > "$OUT/irfs4m/lib/modules/virtiofs.ko" ;;
  *.gz)  gzip -dc "$ko" > "$OUT/irfs4m/lib/modules/virtiofs.ko" ;;
  *)     cp "$ko" "$OUT/irfs4m/lib/modules/virtiofs.ko" ;;
esac
cp "$WORK/bench.tar" "$WORK/bin/exec_probe_v2" "$WORK/bin/wfile" "$WORK/rung5.sql" "$OUT/irfs4m/bench/"
cat > "$OUT/irfs4m/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo GATE4_MOUNT_FAILED; exec /bin/sh; }
echo GATE4_MOUNT_OK
V=/mnt/vfs

# --- rung 1: metadata + small files -------------------------------------------
mkdir -p $V/rung1
for i in $(seq 1 50); do echo "meta-$i" > $V/rung1/f$i; done
for i in $(seq 1 25); do mv $V/rung1/f$i $V/rung1/g$i; done
for i in $(seq 26 50); do rm $V/rung1/f$i; done
if [ "$(cat $V/rung1/g7)" = "meta-7" ] && [ ! -e $V/rung1/f30 ]; then
  echo RUNG1_GUEST_OK
else
  echo RUNG1_GUEST_FAIL
fi

# --- rung 2: executable replacement (copy-up + exec-of-replaced) ---------------
out1=$($V/usr/local/bin/exec_probe)
cat /bench/exec_probe_v2 > $V/usr/local/bin/exec_probe
# drop guest caches so the re-exec is served by the backend, not the page cache
sync
echo 3 > /proc/sys/vm/drop_caches
out2=$($V/usr/local/bin/exec_probe)
$V/usr/local/bin/exec_probe > $V/rung2.out
echo "RUNG2_VERSIONS $out1 -> $out2"
if [ "$out1" = EXEC_PROBE_V1 ] && [ "$out2" = EXEC_PROBE_V2 ]; then
  echo RUNG2_GUEST_OK
else
  echo RUNG2_GUEST_FAIL
fi

# --- rung 3: archive extraction (~1,000 files, hardlinks, symlinks, fifo) ------
mkdir -p $V/archive
tar -xf /bench/bench.tar -C $V/archive
nfiles=$(find $V/archive -type f | wc -l)
ia=$(stat -c %i $V/archive/links/hard_a); ib=$(stat -c %i $V/archive/links/hard_b)
echo "RUNG3_STATS files=$nfiles hardlink_inodes=$ia/$ib"
if [ "$nfiles" -ge 1000 ] && [ "$ia" = "$ib" ] \
   && [ -p $V/archive/links/fifo ] && [ -L $V/archive/links/sym_a ] \
   && [ "$(readlink $V/archive/links/sym_a)" = "../sub/d01/f21.txt" ] \
   && [ "$(cat $V/archive/sub/d00/f500.txt)" = "bench file 500
line two of 500" ]; then
  echo RUNG3_GUEST_OK
else
  echo RUNG3_GUEST_FAIL
fi

# --- rung 4: mini-build compile-shaped mix (static probe; documented narrowing:
#     no real in-guest gcc — Phase 7 uses a full image) --------------------------
mkdir -p $V/build
$V/usr/local/bin/mini_build $V/build 200 && echo RUNG4_GUEST_OK || echo RUNG4_GUEST_FAIL

# --- rung 5: sqlite, 10k rows across transactions -------------------------------
mkdir -p $V/db
out=$($V/usr/local/bin/sqlite3 $V/db/test.db < /bench/rung5.sql 2>&1)
echo "$out" | sed 's/^/RUNG5_SQL /'
if echo "$out" | grep -q 'ROWCOUNT=10000' && echo "$out" | grep -qx 'ok'; then
  echo RUNG5_GUEST_OK
else
  echo RUNG5_GUEST_FAIL
fi

# --- rung 6: 512 MiB dd + sparse beyond 1 GiB must fail EFBIG -------------------
if dd if=/dev/zero of=$V/bigfile bs=1M count=512 2>/tmp/dd.err; then
  echo RUNG6_DD_OK
else
  echo "RUNG6_DD_FAIL $(cat /tmp/dd.err)"
fi
if dd if=/dev/zero of=$V/sparse bs=1M seek=1025 count=1 2>/tmp/sparse.err; then
  echo RUNG6_EFBIG_MISSING
else
  echo "RUNG6_SPARSE_ERR $(cat /tmp/sparse.err)"
  echo RUNG6_EFBIG_OK
fi

# --- rung 7: random dd conv=notrunc, verified against a ramfs reference --------
dd if=/dev/urandom of=/tmp/randref bs=1M count=8 2>/dev/null
cp /tmp/randref $V/rand
for spec in 'p1 123457' 'p2 4000001' 'p3 7999999'; do
  set -- $spec
  dd if=/dev/urandom of=/tmp/$1 bs=64k count=1 2>/dev/null
  dd if=/tmp/$1 of=/tmp/randref bs=1 seek=$2 conv=notrunc 2>/dev/null
  dd if=/tmp/$1 of=$V/rand   bs=1 seek=$2 conv=notrunc 2>/dev/null
done
sync
echo 3 > /proc/sys/vm/drop_caches
ha=$(sha256sum /tmp/randref | cut -d' ' -f1)
hb=$(sha256sum $V/rand | cut -d' ' -f1)
echo "RUNG7_SHA $ha $hb"
if [ -n "$ha" ] && [ "$ha" = "$hb" ]; then echo RUNG7_GUEST_OK; else echo RUNG7_GUEST_FAIL; fi

echo GATE4_MUTATE_DONE
exec /bin/sh
INIT
chmod +x "$OUT/irfs4m/init"
( cd "$OUT/irfs4m" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs4m.cpio.gz" )

# --- 3. daemon + guest -----------------------------------------------------------
rm -rf "$STORE"
cat > "$OUT/nydusd-gate4m.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache4m" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$STORE",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0
  }
}
JSON
rm -f "$SOCK" "$OUT/api4m.sock"
: > "$NLOG"
log "starting nydusd (store $STORE)"
"$nydusd" virtiofs --sock "$SOCK" --rlimit-nofile 0 \
  --apisock "$OUT/api4m.sock" --log-file "$NLOG" \
  --config "$OUT/nydusd-gate4m.json" --bootstrap "$OUT/boot-workbench.rafs" &
NYDUS_PID=$!; PIDS+=("$NYDUS_PID")
for _ in $(seq 100); do [[ -S $SOCK ]] && break; sleep 0.1; done
[[ -S $SOCK ]] || { echo "nydusd never created $SOCK; see $NLOG" >&2; tail -20 "$NLOG" >&2 || true; exit 1; }
rss0=$(awk '/VmRSS/{print $2}' "/proc/$NYDUS_PID/status")

log "booting guest (rung ladder)"
qemu-system-x86_64 -m 2048 -smp 2 -nographic -no-reboot \
  -enable-kvm -cpu host \
  -object memory-backend-memfd,id=mem,size=2048M,share=on \
  -numa node,memdev=mem \
  -chardev socket,id=vfs,path="$SOCK" \
  -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs \
  -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs4m.cpio.gz" \
  -append "console=ttyS0 rdinit=/init" > "$GLOG" 2>&1 &
QPID=$!; PIDS+=("$QPID")
for _ in $(seq 600); do   # up to 5 min: the 512 MiB staged dd dominates
  grep -q GATE4_MUTATE_DONE "$GLOG" 2>/dev/null && break
  kill -0 "$QPID" 2>/dev/null || break
  sleep 0.5
done
if ! grep -q GATE4_MUTATE_DONE "$GLOG" 2>/dev/null; then
  echo "GATE4_MUTATE_FAIL (guest never finished; guest log: $GLOG)" >&2
  tail -30 "$GLOG" >&2 || true
  exit 1
fi
rss1=$(awk '/VmRSS/{print $2}' "/proc/$NYDUS_PID/status")
hwm1=$(awk '/VmHWM/{print $2}' "/proc/$NYDUS_PID/status")

# --- 4. Tier 3 checkpoint, then host-side store_dump assertions -------------------
log "SIGUSR1 checkpoint"
ckpt_before=$(grep -c 'agentvfs checkpoint branch=' "$NLOG" || true)
kill -USR1 "$NYDUS_PID"
for _ in $(seq 100); do
  [[ $(grep -c 'agentvfs checkpoint branch=' "$NLOG" || true) -gt $ckpt_before ]] && break
  sleep 0.1
done
kill_pid "$QPID"
kill_pid "$NYDUS_PID"
PIDS=()

pass=0; fail=0
ok()  { pass=$((pass+1)); echo "GATE4_MUTATE_PASS $1"; }
bad() { fail=$((fail+1)); echo "GATE4_MUTATE_FAIL $1"; }
guest_ok() { grep -q "^RUNG$1_GUEST_OK" "$GLOG"; }
stat_field() { # stat_field <path> <field-regex> -> rc of store_dump + grep
  "$store_dump" "$STORE" --stat "$1" 2>/dev/null | grep -q "$2"
}

if ! grep -q 'agentvfs checkpoint branch=main root=' "$NLOG"; then
  bad "checkpoint (no 'agentvfs checkpoint' line in $NLOG)"
else
  ok "checkpoint ($(grep 'agentvfs checkpoint branch=' "$NLOG" | tail -1 | grep -oE 'objects=[0-9]+'))"
fi

# rung 1: renamed kept, originals renamed-away/deleted absent
if guest_ok 1 && stat_field /rung1/g7 'kind=blob' \
   && ! "$store_dump" "$STORE" --stat /rung1/f7 >/dev/null 2>&1 \
   && ! "$store_dump" "$STORE" --stat /rung1/f30 >/dev/null 2>&1; then
  ok "rung1 metadata_burst"
else
  bad "rung1 metadata_burst (guest: $(grep -c '^RUNG1_GUEST_OK' "$GLOG"), tree:)"
  "$store_dump" "$STORE" --list 2>/dev/null | grep 'rung1' || true
fi

# rung 2: replaced exec committed (V2 output file size 14 = "EXEC_PROBE_V2\n")
if guest_ok 2 && stat_field /rung2.out 'kind=blob size=14' \
   && stat_field /usr/local/bin/exec_probe 'kind=blob'; then
  ok "rung2 executable_replacement ($(grep -oE 'RUNG2_VERSIONS.*' "$GLOG"))"
else
  bad "rung2 executable_replacement"
fi

# rung 3: archive committed: fifo kind, symlink kind, hardlink hashes equal, count
ha=$("$store_dump" "$STORE" --stat /archive/links/hard_a 2>/dev/null | grep -oE 'hash=[0-9a-f]+' | head -1)
hb=$("$store_dump" "$STORE" --stat /archive/links/hard_b 2>/dev/null | grep -oE 'hash=[0-9a-f]+' | head -1)
narch=$("$store_dump" "$STORE" --list 2>/dev/null | grep -c '^path=/archive/')
nexp=$(cd "$WORK/bench-src" && find . -mindepth 1 | wc -l)
if guest_ok 3 && stat_field /archive/links/fifo 'kind=fifo' \
   && stat_field /archive/links/sym_a 'kind=symlink' \
   && [[ -n $ha && $ha = "$hb" && $ha != "hash=$(printf '0%.0s' {1..64})" ]] \
   && [[ $narch -eq $nexp ]]; then
  ok "rung3 archive_extraction ($narch tree entries)"
else
  bad "rung3 archive_extraction (entries=$narch expected=$nexp hard_a=$ha hard_b=$hb)"
fi

# rung 4: mini-build output committed, exact deterministic size 200*(16+4096)
if guest_ok 4 && stat_field /build/out.a 'kind=blob size=822400'; then
  ok "rung4 mini_build ($(grep -oE 'MINI_BUILD_OK.*' "$GLOG"))"
else
  bad "rung4 mini_build"
fi

# rung 5: sqlite DB committed, guest integrity_check ok
if guest_ok 5 && stat_field /db/test.db 'kind=blob size=[1-9]'; then
  sz=$("$store_dump" "$STORE" --stat /db/test.db 2>/dev/null | grep -oE 'size=[0-9]+' | cut -d= -f2)
  ok "rung5 sqlite (db size=$sz, guest integrity_check ok)"
else
  bad "rung5 sqlite"
fi

# rung 6: 512 MiB committed; sparse beyond 1 GiB rejected (EFBIG), per tree
sparse_state=absent
if "$store_dump" "$STORE" --stat /sparse >/dev/null 2>&1; then
  sparse_state=$("$store_dump" "$STORE" --stat /sparse 2>/dev/null | grep -oE 'size=[0-9-]+' | head -1)
fi
if grep -q '^RUNG6_DD_OK' "$GLOG" && grep -q '^RUNG6_EFBIG_OK' "$GLOG" \
   && stat_field /bigfile 'kind=blob size=536870912' \
   && [[ $sparse_state = absent || $sparse_state = size=0 ]]; then
  ok "rung6 large_sparse (512MiB committed; sparse>1GiB rejected: $(grep -oE 'RUNG6_SPARSE_ERR.*' "$GLOG" | head -c 100); tree /sparse: $sparse_state; nydusd VmRSS ${rss0}K -> ${rss1}K, VmHWM ${hwm1}K)"
else
  bad "rung6 large_sparse (sparse tree state: $sparse_state; $(grep -E 'RUNG6' "$GLOG" | head -5))"
fi

# rung 7: random writes committed at exact size, sha256 verified guest-side
if guest_ok 7 && stat_field /rand 'kind=blob size=8388608'; then
  ok "rung7 random_writes ($(grep -oE 'RUNG7_SHA.*' "$GLOG" | head -c 80))"
else
  bad "rung7 random_writes"
fi

echo
echo "guest log: $GLOG"
echo "nydusd log: $NLOG"
if [[ $fail = 0 && $pass -gt 0 ]]; then
  echo "GATE4_MUTATE_PASS (7 rungs + checkpoint, $pass checks)"
  exit 0
else
  echo "GATE4_MUTATE_FAIL ($pass passed, $fail failed) — guest log: $GLOG"
  exit 1
fi
