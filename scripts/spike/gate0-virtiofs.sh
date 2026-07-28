#!/usr/bin/env bash
# Gate 0 spike: boot a QEMU guest on nydusd over vhost-user-fs, then measure how
# long a host-side mutation of the writable layer takes to become guest-visible.
#
# Answers Phase 0 Q1 (does the transport work, and which format features survive
# RAFS) and Q2 (is host-initiated mutation visible to a running guest).
# See docs/explore.md, "Phase 0 Q1 and Q2: executed".
#
# Reproduces the 2026-07-28 run. Needs no root. Reuses whatever is in $OUT.
#
# Recorded environment of that run:
#   nydus     v2.4.4-9-ge3190057, Profile "debug", rustc 1.94.0
#   qemu      8.2.2 (Debian 1:8.2.2+ds-0ubuntu1.16), i440FX PC machine
#   guest     6.17.0-35-generic, virtiofs.ko insmod'd from the host module tree
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
KVER=$(uname -r)
NYDUS=$ROOT/thirdparty/nydus
mkdir -p "$OUT"/{blobs,cache,shared,irfs}

log() { printf '\n=== %s\n' "$*" >&2; }

# --- 1. nydusd + nydus-image ------------------------------------------------
# --features=virtiofs builds the vhost-user backend; it is NOT on by default.
# Debug profile is what the recorded run used; release also works and is faster.
if [[ ! -x $NYDUS/target/debug/nydusd ]]; then
  log "building nydusd + nydus-image (~2 min)"
  cargo build --features=virtiofs --bin nydusd --manifest-path "$NYDUS/Cargo.toml"
  cargo build --bin nydus-image --manifest-path "$NYDUS/Cargo.toml"
fi
nydusd=$NYDUS/target/debug/nydusd
nydus_image=$NYDUS/target/debug/nydus-image

# --- 2. guest kernel --------------------------------------------------------
# /boot/vmlinuz-$KVER is mode 0600 here, so pull the matching .deb instead. Same
# version as the world-readable /lib/modules tree, so virtiofs.ko loads clean.
# apt-get download resolves the pool URL itself and needs no root.
# Alternative if the package is not in the index:
#   sudo install -m0644 /boot/vmlinuz-$KVER $OUT/vmlinuz
if [[ ! -f $OUT/vmlinuz ]]; then
  log "fetching linux-image-$KVER"
  mkdir -p "$OUT/deb/x"
  ( cd "$OUT/deb" && apt-get download "linux-image-$KVER" )
  dpkg-deb -x "$OUT"/deb/linux-image-"$KVER"_*.deb "$OUT/deb/x"
  cp "$OUT/deb/x/boot/vmlinuz-$KVER" "$OUT/vmlinuz"
fi

# --- 3. initramfs -----------------------------------------------------------
# virtiofs is a module here, so init must insmod it before mounting.
# The init body below is byte-identical to the run that produced the numbers.
build_initramfs() {
  rm -rf "$OUT/irfs"; mkdir -p "$OUT/irfs"/{bin,proc,sys,dev,mnt,lib/modules}
  cp "$(command -v busybox)" "$OUT/irfs/bin/busybox"
  ( cd "$OUT/irfs/bin" && ./busybox --install -s . )
  find "/lib/modules/$KVER" -name 'virtiofs.ko*' -exec cp {} "$OUT/irfs/lib/modules/virtiofs.ko" \;
  cat > "$OUT/irfs/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo MOUNT_FAILED; exec /bin/sh; }
echo "MOUNT_OK"
echo "=== exec test with proper loader ==="
/mnt/vfs/lib64/ld-linux-x86-64.so.2 /mnt/vfs/bin/echo "EXEC_OK from rafs" 2>&1
echo "=== Q2: cold read of probe ==="
cat /mnt/vfs/p0probe
echo "=== Q2: warm the caches (stat + read + hold open fd) ==="
stat -c 'size=%s mtime=%Y' /mnt/vfs/p0probe
cat /mnt/vfs/p0probe > /dev/null
echo "=== Q2: signalling host to mutate; polling for change ==="
echo "GUEST_READY_FOR_MUTATION"
i=0
while [ $i -lt 60 ]; do
  c=$(cat /mnt/vfs/p0probe 2>/dev/null)
  case "$c" in
    *VERSION_2*) echo "OBSERVED_CHANGE_AFTER_${i}_POLLS content=$c"; break ;;
  esac
  i=$((i+1)); sleep 1
done
[ $i -ge 60 ] && echo "NEVER_OBSERVED_CHANGE_60s"
echo "=== Q2: stat after change ==="
stat -c 'size=%s mtime=%Y' /mnt/vfs/p0probe
echo "=== Q2: fresh-path read of a never-touched file ==="
cat /mnt/vfs/p0probe2 2>&1
echo "=== P0 DONE ==="
INIT
  chmod +x "$OUT/irfs/init"
  ( cd "$OUT/irfs" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs.cpio.gz" )
}
log "building initramfs"; build_initramfs

# --- 4. helpers -------------------------------------------------------------
# Default --rlimit-nofile is 1000000, above this box's 524288 hard limit -> EPERM.
start_nydusd() {
  local sock=$OUT/vhost.sock logf=$1; shift
  rm -f "$sock"
  "$nydusd" virtiofs --sock "$sock" --rlimit-nofile 0 \
    --apisock "$OUT/api.sock" --log-file "$logf" "$@" &
  NYDUS_PID=$!
  for _ in $(seq 100); do [[ -S $sock ]] && return 0; sleep 0.1; done
  echo "nydusd never created $sock; see $logf" >&2; return 1
}

# Boot with vhost-user-fs-pci on the default i440FX machine. The device requires
# all guest RAM be shared memory, hence memory-backend-memfd + numa.
boot_guest() {
  local logf=$1
  qemu-system-x86_64 -m 1024 -smp 2 -nographic -no-reboot \
    -enable-kvm -cpu host \
    -object memory-backend-memfd,id=mem,size=1024M,share=on \
    -numa node,memdev=mem \
    -chardev socket,id=vfs,path="$OUT/vhost.sock" \
    -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs \
    -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs.cpio.gz" \
    -append "console=ttyS0 rdinit=/init" > "$logf" 2>&1 || true
}

# --- 5. Q1: RAFS over vhost-user-fs -----------------------------------------
# Format-gap fixture: hardlink, FIFO, unix socket, symlink. tar MUST carry
# --xattrs, or `docker export | tar -x` silently drops them and any xattr
# finding becomes an artifact of the extractor rather than a fact about RAFS.
if [[ ! -f $OUT/boot.rafs ]]; then
  log "building RAFS image from ubuntu:24.04"
  docker export "$(docker create --rm ubuntu:24.04 true)" > "$OUT/rootfs.tar"
  mkdir -p "$OUT/rootfs"
  tar -C "$OUT/rootfs" --xattrs --xattrs-include='*' -xf "$OUT/rootfs.tar"
  echo "VERSION_1_ORIGINAL" > "$OUT/rootfs/p0probe"     # 18 bytes + NL
  echo "STATIC_BASELINE"    > "$OUT/rootfs/p0probe2"
  ( cd "$OUT/rootfs" && printf 'payload\n' > orig && ln orig hardlink \
      && ln -s orig symlink && mkfifo fifo \
      && python3 -c 'import socket;socket.socket(socket.AF_UNIX).bind("sock")' )
  # -B is the bootstrap (metadata) path; older docs call it -o.
  "$nydus_image" create -t dir-rafs -B "$OUT/boot.rafs" -D "$OUT/blobs" "$OUT/rootfs"
fi
cat > "$OUT/nydusd.json" <<JSON
{ "device": { "backend": { "type": "localfs", "config": { "dir": "$OUT/blobs" } },
              "cache":   { "type": "blobcache", "config": { "work_dir": "$OUT/cache" } } },
  "mode": "direct", "digest_validate": false, "iostats_files": false }
JSON

log "Q1: booting guest on RAFS"
start_nydusd "$OUT/nydusd.log" --config "$OUT/nydusd.json" --bootstrap "$OUT/boot.rafs"
timeout 120 bash -c "$(declare -f boot_guest); OUT=$OUT boot_guest $OUT/guest.log" || true
kill "$NYDUS_PID" 2>/dev/null || true; wait "$NYDUS_PID" 2>/dev/null || true

# --- 6. Q2: mutation visibility on the writable layer -----------------------
# RAFS is immutable, so it cannot answer Q2. --shared-dir runs PassthroughFs,
# which is precisely the slot AgentVFS is meant to replace.
printf 'VERSION_1_ORIGINAL\n' > "$OUT/shared/p0probe"
printf 'STATIC_BASELINE\n'    > "$OUT/shared/p0probe2"
mkdir -p "$OUT/shared/sub"; printf 'sub\n' > "$OUT/shared/sub/f"

log "Q2: booting guest on PassthroughFs, mutating once warm"
start_nydusd "$OUT/ptlog" --shared-dir "$OUT/shared"
# Wait for the guest's own readiness marker rather than a fixed sleep, so the
# caches are provably warm before the host writes.
( for _ in $(seq 600); do
    grep -q GUEST_READY_FOR_MUTATION "$OUT/q2.log" 2>/dev/null && break; sleep 0.1
  done
  printf 'VERSION_2_MUTATED\n' > "$OUT/shared/p0probe" ) &
mutator=$!
timeout 120 bash -c "$(declare -f boot_guest); OUT=$OUT boot_guest $OUT/q2.log" || true
wait "$mutator" 2>/dev/null || true
kill "$NYDUS_PID" 2>/dev/null || true; wait "$NYDUS_PID" 2>/dev/null || true

# --- 7. results -------------------------------------------------------------
log "RESULTS"
grep -E 'MOUNT_OK|MOUNT_FAILED|EXEC_OK' "$OUT/guest.log" || true
grep -E 'links=2|^prw-|^srwx' "$OUT/guest.log" || true
grep -E 'OBSERVED_CHANGE_AFTER|NEVER_OBSERVED|^size=' "$OUT/q2.log" || true
# Both flags appear in the negotiated out_opts, which is the load-bearing fact:
# data invalidation works over virtio-fs with no notification queue.
grep -oE 'out_opts:.*' "$OUT/ptlog" | grep -oE '(AUTO|EXPLICIT)_INVAL_DATA' | sort -u || true
cat <<'EXPECT'

Expected (2026-07-28 run):
  MOUNT_OK                                    Q1: transport works
  links=2 (x2), prw-, srwx                    Q1: hardlinks/FIFO/socket survive RAFS
  OBSERVED_CHANGE_AFTER_2_POLLS               Q2: new data visible in ~2s (1s poll)
  size=19 both before AND after the change    Q2: THE TEAR - fresh data, stale attrs
                                              (p0probe is 18 bytes + newline)
  AUTO_INVAL_DATA, EXPLICIT_INVAL_DATA        Q2: negotiated on
EXPECT

