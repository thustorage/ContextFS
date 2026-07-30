#!/usr/bin/env bash
# Gate 3: boot a guest whose ROOT is the AgentVFS layer (spec:
# docs/superpowers/specs/2026-07-29-agentvfs-phase4-durability-design.md,
# section "Gate 3 - boot from the layer").
#
# The initramfs only carries the loader: it insmods virtiofs, mounts the
# layer, and makes it the guest ROOT. pivot_root(2) is not usable here — it
# rejects the initramfs rootfs as old root with EINVAL (documented in
# pivot_root(2); observed verbatim as `pivot_root: Invalid argument`) — so
# the script uses busybox switch_root(8), the tool built for exactly this
# (move-mounts the pseudo-filesystems, chroots into the layer, execs
# /gate3-init.sh from the layer as PID 1); a chroot fallback is documented in
# init if switch_root itself ever fails. Inside the layer it remounts the
# pseudo-filesystems per the spec's path list (/proc, /sys, /sys/fs/cgroup,
# /dev, /dev/pts, /dev/shm, /dev/mqueue, /run, /run/lock, /tmp) and runs the
# first command through the normal dynamic-loader path: /bin/bash -c 'echo
# GATE3_FIRST_COMMAND; uname -a'.
#
# Measurement: host timestamps QEMU launch (ns), polls the guest log for the
# GATE3_FIRST_COMMAND marker, boot-to-first-command = marker-seen - launch.
# Poll granularity is 50 ms, so numbers carry up to ~50 ms of polling
# overhead; reported as-is. 3 consecutive runs, fresh pack store per run.
#
# Idempotent: reuses $OUT (/tmp/p0) artifacts (kernel .deb, rootfs, RAFS,
# workbench fixture); rebuilds them when absent via the shared fixture
# script. Prints GATE3_PASS / GATE3_FAIL and one summary line; exit 0 only
# on success. Logs: $OUT/gate3-guest-<run>.log, $OUT/gate3-nydusd-<run>.log.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
KVER=$(uname -r)
RUNS=${RUNS:-3}
mkdir -p "$OUT/irfs3"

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

# --- 1. daemon under test + fixture ------------------------------------------
log "building vendored nydusd"
cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml"
nydusd=$ROOT/target/debug/nydusd
"$ROOT/scripts/build-workbench-fixture.sh"

# --- 2. guest kernel (gate0/gate2 recipe) --------------------------------------
if [[ ! -f $OUT/vmlinuz ]]; then
  log "fetching linux-image-$KVER"
  mkdir -p "$OUT/deb/x"
  ( cd "$OUT/deb" && apt-get download "linux-image-$KVER" )
  dpkg-deb -x "$OUT"/deb/linux-image-"$KVER"_*.deb "$OUT/deb/x"
  cp "$OUT/deb/x/boot/vmlinuz-$KVER" "$OUT/vmlinuz"
fi

# --- 3. initramfs: loader only; guest root is the layer ------------------------
log "building initramfs"
rm -rf "$OUT/irfs3"; mkdir -p "$OUT/irfs3"/{bin,proc,sys,dev,lib/modules}
cp "$(command -v busybox)" "$OUT/irfs3/bin/busybox"
( cd "$OUT/irfs3/bin" && for f in $(./busybox --list); do
    [[ $f = busybox ]] && continue
    ln -sf busybox "$f"
  done )
ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
case "$ko" in
  *.zst) zstd -dq -c "$ko" > "$OUT/irfs3/lib/modules/virtiofs.ko" ;;
  *.xz)  xz -dc "$ko" > "$OUT/irfs3/lib/modules/virtiofs.ko" ;;
  *.gz)  gzip -dc "$ko" > "$OUT/irfs3/lib/modules/virtiofs.ko" ;;
  *)     cp "$ko" "$OUT/irfs3/lib/modules/virtiofs.ko" ;;
esac
cat > "$OUT/irfs3/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /newroot
mount -t virtiofs agentvfs /newroot || { echo GATE3_MOUNT_FAILED; exec /bin/sh; }
echo GATE3_MOUNT_OK

# Root switch into the layer. NOTE: pivot_root(2) cannot be used here — it
# rejects the initramfs rootfs as the old root with EINVAL (documented in
# pivot_root(2): "the current root is on the rootfs"; observed verbatim as
# `pivot_root: Invalid argument`). switch_root(8) is the tool built for
# exactly this: busybox switch_root move-mounts the pseudo-filesystems into
# the new root, chroots into the layer and execs /gate3-init.sh as PID 1.
# From there the guest root IS the AgentVFS mount. If switch_root itself ever
# fails, the documented last-resort fallback is chroot (root stays initramfs,
# /newroot is the layer — weaker, and the checks below flag it).
exec switch_root /newroot /gate3-init.sh
echo GATE3_SWITCHROOT_FAILED
mount -t proc proc /newroot/proc
mount -t sysfs sysfs /newroot/sys
mount -t devtmpfs devtmpfs /newroot/dev
exec chroot /newroot /bin/bash -c 'echo GATE3_FIRST_COMMAND; uname -a; echo GATE3_CHROOT_FALLBACK; exec /bin/sh'
INIT
chmod +x "$OUT/irfs3/init"
( cd "$OUT/irfs3" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs3.cpio.gz" )

# --- 4. three consecutive boots -------------------------------------------------
ms=()
for run in 1 2 3; do
  store=$OUT/store3-$run
  rm -rf "$store"
  cat > "$OUT/nydusd-gate3.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache3" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0
  }
}
JSON
  sock=$OUT/vhost3-$run.sock
  GLOG=$OUT/gate3-guest-$run.log
  NLOG=$OUT/gate3-nydusd-$run.log
  rm -f "$sock" "$OUT/api3-$run.sock"
  : > "$NLOG"
  log "run $run: starting nydusd (store $store)"
  "$nydusd" virtiofs --sock "$sock" --rlimit-nofile 0 \
    --apisock "$OUT/api3-$run.sock" --log-file "$NLOG" \
    --config "$OUT/nydusd-gate3.json" --bootstrap "$OUT/boot-workbench.rafs" &
  NYDUS_PID=$!; PIDS+=("$NYDUS_PID")
  for _ in $(seq 100); do [[ -S $sock ]] && break; sleep 0.1; done
  if [[ ! -S $sock ]]; then
    echo "nydusd never created $sock; see $NLOG" >&2
    tail -20 "$NLOG" >&2 || true
    exit 1
  fi

  log "run $run: booting guest"
  t0=$(date +%s%N)
  qemu-system-x86_64 -m 1024 -smp 2 -nographic -no-reboot \
    -enable-kvm -cpu host \
    -object memory-backend-memfd,id=mem,size=1024M,share=on \
    -numa node,memdev=mem \
    -chardev socket,id=vfs,path="$sock" \
    -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs \
    -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs3.cpio.gz" \
    -append "console=ttyS0 rdinit=/init" > "$GLOG" 2>&1 &
  QPID=$!; PIDS+=("$QPID")
  boot_ms=""
  for _ in $(seq 1200); do   # up to 60 s for the first-command marker
    if grep -q GATE3_FIRST_COMMAND "$GLOG" 2>/dev/null; then
      t1=$(date +%s%N)
      boot_ms=$(( (t1 - t0) / 1000000 ))
      break
    fi
    kill -0 "$QPID" 2>/dev/null || break
    sleep 0.05
  done
  # let the rest of init finish (pseudo-fs checks, GATE3_DONE)
  for _ in $(seq 100); do
    grep -q GATE3_DONE "$GLOG" 2>/dev/null && break
    kill -0 "$QPID" 2>/dev/null || break
    sleep 0.2
  done
  kill_pid "$QPID"
  kill_pid "$NYDUS_PID"
  PIDS=()

  if [[ -z $boot_ms ]]; then
    echo "GATE3_FAIL run$run (no GATE3_FIRST_COMMAND within 60 s; guest log: $GLOG)"
    exit 1
  fi
  ms+=("$boot_ms")
  echo "run $run: boot-to-first-command ${boot_ms} ms"
done

# --- 5. checks --------------------------------------------------------------------
pass=0; fail=0
ok()  { pass=$((pass+1)); echo "GATE3_PASS $1"; }
bad() { fail=$((fail+1)); echo "GATE3_FAIL $1"; }

for run in 1 2 3; do
  GLOG=$OUT/gate3-guest-$run.log
  NLOG=$OUT/gate3-nydusd-$run.log
  grep -q "AgentVfs filesystem imported" "$NLOG" \
    && ok "run$run backend_agentvfs" || bad "run$run backend_agentvfs"
  grep -q '^GATE3_MOUNT_OK' "$GLOG" && ok "run$run mount" || bad "run$run mount"
  if grep -q '^GATE3_ROOT_FSTYPE=virtiofs' "$GLOG"; then
    ok "run$run root_on_layer (switch_root; / fstype=virtiofs)"
  elif grep -q '^GATE3_CHROOT_FALLBACK' "$GLOG"; then
    bad "run$run root_on_layer (fell back to chroot)"
  else
    bad "run$run root_on_layer"
  fi
  grep -q '^GATE3_PSEUDO_OK 10/10' "$GLOG" && ok "run$run pseudo_fs" \
    || bad "run$run pseudo_fs ($(grep -c GATE3_PSEUDO_MISSING "$GLOG") missing)"
  grep -q 'Linux .* x86_64' "$GLOG" && ok "run$run uname" || bad "run$run uname"
  grep -q '^GATE3_DONE' "$GLOG" && ok "run$run guest_completed" || bad "run$run guest_completed"
done

echo
echo "boot-to-first-command (ms): run1=${ms[0]} run2=${ms[1]} run3=${ms[2]}"
if [[ $fail = 0 ]]; then
  echo "GATE3_PASS ($pass checks; boots: ${ms[0]} ms, ${ms[1]} ms, ${ms[2]} ms)"
  exit 0
else
  echo "GATE3_FAIL ($pass passed, $fail failed) — guest logs: $OUT/gate3-guest-*.log"
  exit 1
fi
