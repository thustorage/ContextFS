#!/usr/bin/env bash
# Gate 2: boot a QEMU guest on the VENDORED nydusd with the AgentVfs backend
# over vhost-user-fs, and verify the Phase 3 read path plus a mutation smoke
# end-to-end (docs/superpowers/specs/2026-07-29-agentvfs-phase3-filesystem-design.md,
# section "Gate 2").
#
# Daemon under test (built from src/vendor/nydus/nydusd):
#   target/debug/nydusd virtiofs \
#       --sock $OUT/vhost2.sock --rlimit-nofile 0 \
#       --apisock $OUT/api2.sock --log-file $OUT/gate2-nydusd.log \
#       --config $OUT/nydusd-agentvfs.json --bootstrap $OUT/boot.rafs
# The AgentVfs backend is selected because the config JSON carries the
# "agentvfs" side key (see "AgentVfs backend selection" in
# src/vendor/nydus/nydusd/src/main.rs); ConfigV2 ignores that key, the
# fs_backend_factory double-parses it as AgentVfsConfigDoc.
#
# Modeled on scripts/spike/gate0-virtiofs.sh: same kernel-from-deb, busybox
# initramfs with insmod virtiofs.ko, -enable-kvm, memory-backend-memfd
# share=on, vhost-user-fs-pci. Reuses the gate0 ubuntu:24.04 RAFS fixture in
# $OUT (/tmp/p0) — rootfs + blobs + boot.rafs + vmlinuz — rebuilding it with
# the same recipe (incl. the p0fix hardlink/fifo/socket/symlink probes) when
# absent or stale, plus one user.* xattr probe.
#
# Guest checks: MOUNT_OK; full-tree listing matches the host rootfs;
# links=2 on the hardlink pair; symlink resolves; prw-/srwx types; loader
# exec; sha256 equals host original; user.* xattr reads back; mutation smoke
# (guest writes a file, re-reads it after drop_caches; host then asserts the
# pack store picked it up -> WRITE_SMOKE_OK).
#
# Prints GATE2_PASS / GATE2_FAIL per check and one summary line; exit 0 only
# when every check passes. Logs: $OUT/gate2-guest.log, $OUT/gate2-nydusd.log.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
KVER=$(uname -r)
NYDUS=$ROOT/thirdparty/nydus
mkdir -p "$OUT"/{blobs,cache2,irfs2}

GLOG=$OUT/gate2-guest.log
NLOG=$OUT/gate2-nydusd.log
XATTR_VALUE=gate2-xattr-value
WRITE_PAYLOAD=GATE2_WRITE_PAYLOAD_v1

log() { printf '\n=== %s\n' "$*" >&2; }

# --- 1. vendored nydusd (+ upstream nydus-image for fixture rebuilds) -------
# Always build: cargo is a sub-second no-op when the tree is fresh, and this
# guarantees the daemon under test matches the current sources.
log "building vendored nydusd"
cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml"
nydusd=$ROOT/target/debug/nydusd

nydus_image=$NYDUS/target/debug/nydus-image
if [[ ! -x $nydus_image ]]; then
  log "building nydus-image (fixture tool)"
  cargo build --bin nydus-image --manifest-path "$NYDUS/Cargo.toml"
fi

# --- 2. guest kernel (gate0 recipe: matching linux-image .deb) --------------
if [[ ! -f $OUT/vmlinuz ]]; then
  log "fetching linux-image-$KVER"
  mkdir -p "$OUT/deb/x"
  ( cd "$OUT/deb" && apt-get download "linux-image-$KVER" )
  dpkg-deb -x "$OUT"/deb/linux-image-"$KVER"_*.deb "$OUT/deb/x"
  cp "$OUT/deb/x/boot/vmlinuz-$KVER" "$OUT/vmlinuz"
fi

# --- 3. RAFS fixture (reuse gate0's; rebuild when absent/stale) -------------
# The p0fix probes match the recorded gate0 run: hardlink pair, symlink,
# fifo, unix socket. Gate 2 adds one user.* xattr probe file.
need_rafs=0
if [[ ! -d $OUT/rootfs/usr ]]; then
  log "building rootfs from ubuntu:24.04"
  docker export "$(docker create --rm ubuntu:24.04 true)" > "$OUT/rootfs.tar"
  mkdir -p "$OUT/rootfs"
  # tar MUST carry --xattrs or the extractor silently drops them.
  tar -C "$OUT/rootfs" --xattrs --xattrs-include='*' -xf "$OUT/rootfs.tar"
  need_rafs=1
fi
if [[ ! -f $OUT/rootfs/p0probe ]]; then
  echo "VERSION_1_ORIGINAL" > "$OUT/rootfs/p0probe"
  need_rafs=1
fi
if [[ ! -e $OUT/rootfs/p0fix/orig || ! -e $OUT/rootfs/p0fix/hardlink \
   || ! -L $OUT/rootfs/p0fix/symlink || ! -p $OUT/rootfs/p0fix/fifo \
   || ! -S $OUT/rootfs/p0fix/sock ]]; then
  log "(re)creating p0fix probes"
  rm -rf "$OUT/rootfs/p0fix"; mkdir -p "$OUT/rootfs/p0fix"
  ( cd "$OUT/rootfs/p0fix" && printf 'payload\n' > orig && ln orig hardlink \
      && ln -s orig symlink && mkfifo fifo \
      && python3 -c 'import socket;socket.socket(socket.AF_UNIX).bind("sock")' )
  need_rafs=1
fi
xattr_now=$(python3 -c 'import os,sys
try: sys.stdout.write(os.getxattr(sys.argv[1], "user.gate2").decode())
except OSError: pass' "$OUT/rootfs/p0fix/xattrprobe" 2>/dev/null || true)
if [[ $xattr_now != "$XATTR_VALUE" ]]; then
  log "adding user.* xattr probe"
  printf 'xattr probe content\n' > "$OUT/rootfs/p0fix/xattrprobe"
  python3 -c 'import os,sys; os.setxattr(sys.argv[1], "user.gate2", sys.argv[2].encode())' \
    "$OUT/rootfs/p0fix/xattrprobe" "$XATTR_VALUE"
  need_rafs=1
fi
if [[ ! -f $OUT/boot.rafs || -z $(ls -A "$OUT/blobs" 2>/dev/null) \
   || $need_rafs = 1 || $OUT/rootfs/p0fix/xattrprobe -nt $OUT/boot.rafs ]]; then
  log "packing RAFS image (dir-rafs)"
  "$nydus_image" create -t dir-rafs -B "$OUT/boot.rafs" -D "$OUT/blobs" "$OUT/rootfs"
fi

# --- 4. nydusd config with the "agentvfs" side key --------------------------
# Fresh pack store per run: first boot mounts an empty tree over the RAFS
# base, and the write-smoke assertion greps a clean data.pack.
rm -rf "$OUT/store2"
cat > "$OUT/nydusd-agentvfs.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache2" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$OUT/store2",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0
  }
}
JSON

# --- 5. xattr probe helper (busybox has no getfattr applet) -----------------
log "building static xattr_probe"
cat > "$OUT/xattr_probe.c" <<'C'
#include <stdio.h>
#include <sys/xattr.h>
int main(int argc, char **argv) {
    char buf[4096];
    if (argc != 3) return 2;
    ssize_t n = getxattr(argv[1], argv[2], buf, sizeof(buf) - 1);
    if (n < 0) { perror("getxattr"); return 1; }
    buf[n] = 0;
    printf("%s=%s\n", argv[2], buf);
    return 0;
}
C
gcc -static -O2 -o "$OUT/xattr_probe" "$OUT/xattr_probe.c"

# --- 6. initramfs -----------------------------------------------------------
build_initramfs() {
  rm -rf "$OUT/irfs2"; mkdir -p "$OUT/irfs2"/{bin,proc,sys,dev,mnt,lib/modules}
  cp "$(command -v busybox)" "$OUT/irfs2/bin/busybox"
  # Symlink every applet to "busybox" RELATIVE: busybox --install -s links to
  # /proc/self/exe's absolute host path, which dangles inside the guest and
  # makes execve("/init") fail with ENOENT (error -2) at boot.
  ( cd "$OUT/irfs2/bin" && for f in $(./busybox --list); do
      [[ $f = busybox ]] && continue
      ln -sf busybox "$f"
    done )
  cp "$OUT/xattr_probe" "$OUT/irfs2/bin/xattr_probe"
  # The module tree may ship only a compressed virtiofs.ko.*; the guest's
  # busybox insmod cannot decompress it ("invalid module format"), so
  # decompress on the host to a plain virtiofs.ko.
  ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
  case "$ko" in
    *.zst) zstd -dq -c "$ko" > "$OUT/irfs2/lib/modules/virtiofs.ko" ;;
    *.xz)  xz -dc "$ko" > "$OUT/irfs2/lib/modules/virtiofs.ko" ;;
    *.gz)  gzip -dc "$ko" > "$OUT/irfs2/lib/modules/virtiofs.ko" ;;
    *)     cp "$ko" "$OUT/irfs2/lib/modules/virtiofs.ko" ;;
  esac
  cat > "$OUT/irfs2/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo MOUNT_FAILED; exec /bin/sh; }
echo "MOUNT_OK"
echo "=== full-tree listing ==="
echo "LISTING_BEGIN"
( cd /mnt/vfs && find . | sort )
echo "LISTING_END"
echo "=== hardlink pair ==="
stat -c 'links=%h path=/p0fix/orig' /mnt/vfs/p0fix/orig
stat -c 'links=%h path=/p0fix/hardlink' /mnt/vfs/p0fix/hardlink
echo "=== symlink ==="
echo "readlink=$(readlink /mnt/vfs/p0fix/symlink)"
echo "symlink_content=$(cat /mnt/vfs/p0fix/symlink)"
echo "=== special types ==="
ls -la /mnt/vfs/p0fix
echo "=== loader exec test ==="
/mnt/vfs/lib64/ld-linux-x86-64.so.2 --library-path /mnt/vfs/lib/x86_64-linux-gnu /mnt/vfs/bin/echo "EXEC_OK from agentvfs" 2>&1
echo "=== sha256 ==="
sha256sum /mnt/vfs/p0probe
sha256sum /mnt/vfs/usr/bin/env
echo "=== user.* xattr ==="
xattr_probe /mnt/vfs/p0fix/xattrprobe user.gate2
echo "=== write smoke ==="
echo "GATE2_WRITE_PAYLOAD_v1" > /mnt/vfs/gate2write
sync
echo 3 > /proc/sys/vm/drop_caches
echo "WRITE_SMOKE_GUEST content=$(cat /mnt/vfs/gate2write)"
echo "GATE2_DONE"
exec /bin/sh
INIT
  chmod +x "$OUT/irfs2/init"
  ( cd "$OUT/irfs2" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs2.cpio.gz" )
}
log "building initramfs"; build_initramfs

# --- 7. boot on the vendored nydusd with the AgentVfs backend ---------------
SOCK=$OUT/vhost2.sock
rm -f "$SOCK" "$OUT/api2.sock"
log "starting vendored nydusd (AgentVfs backend)"
"$nydusd" virtiofs --sock "$SOCK" --rlimit-nofile 0 \
  --apisock "$OUT/api2.sock" --log-file "$NLOG" \
  --config "$OUT/nydusd-agentvfs.json" --bootstrap "$OUT/boot.rafs" &
NYDUS_PID=$!
for _ in $(seq 100); do [[ -S $SOCK ]] && break; sleep 0.1; done
if [[ ! -S $SOCK ]]; then
  echo "nydusd never created $SOCK; see $NLOG" >&2
  tail -20 "$NLOG" >&2 || true
  kill "$NYDUS_PID" 2>/dev/null || true
  exit 1
fi

log "booting guest"
qemu-system-x86_64 -m 1024 -smp 2 -nographic -no-reboot \
  -enable-kvm -cpu host \
  -object memory-backend-memfd,id=mem,size=1024M,share=on \
  -numa node,memdev=mem \
  -chardev socket,id=vfs,path="$SOCK" \
  -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs \
  -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs2.cpio.gz" \
  -append "console=ttyS0 rdinit=/init" > "$GLOG" 2>&1 &
QPID=$!
for _ in $(seq 300); do
  grep -q GATE2_DONE "$GLOG" 2>/dev/null && break
  kill -0 "$QPID" 2>/dev/null || break
  sleep 0.5
done
kill "$QPID" 2>/dev/null || true; wait "$QPID" 2>/dev/null || true
kill "$NYDUS_PID" 2>/dev/null || true; wait "$NYDUS_PID" 2>/dev/null || true

# --- 8. results -------------------------------------------------------------
pass=0; fail=0
ok()   { pass=$((pass+1)); echo "GATE2_PASS $1"; }
bad()  { fail=$((fail+1)); echo "GATE2_FAIL $1"; }

log "RESULTS (guest log: $GLOG, nydusd log: $NLOG)"

# backend selection actually happened
if grep -q "AgentVfs filesystem imported" "$NLOG" 2>/dev/null; then
  ok "backend_agentvfs"
else
  bad "backend_agentvfs (no 'AgentVfs filesystem imported' in $NLOG)"
fi

# MOUNT_OK
if grep -q '^MOUNT_OK' "$GLOG"; then ok "mount (MOUNT_OK)"; else bad "mount (MOUNT_OK missing)"; fi

# full-tree listing matches the host rootfs (strip CR first: the serial
# console log is CRLF; sort both sides under LC_ALL=C)
tr -d '\r' < "$GLOG" | sed -n '/^LISTING_BEGIN$/,/^LISTING_END$/p' | sed '1d;$d' \
  | grep '^\.' | LC_ALL=C sort > "$OUT/gate2-guest-listing.txt" || true
( cd "$OUT/rootfs" && find . | LC_ALL=C sort ) > "$OUT/gate2-host-listing.txt"
if cmp -s "$OUT/gate2-host-listing.txt" "$OUT/gate2-guest-listing.txt"; then
  ok "listing ($(wc -l < "$OUT/gate2-guest-listing.txt") entries match)"
else
  bad "listing (diff host vs guest:)"
  diff "$OUT/gate2-host-listing.txt" "$OUT/gate2-guest-listing.txt" | head -20
fi

# hardlink pair: links=2 on both
if grep -q 'links=2 path=/p0fix/orig' "$GLOG" && grep -q 'links=2 path=/p0fix/hardlink' "$GLOG"; then
  ok "hardlinks (links=2 x2)"
else
  bad "hardlinks"; grep -E 'links=' "$GLOG" || true
fi

# symlink resolves
if grep -q 'readlink=orig' "$GLOG" && grep -q 'symlink_content=payload' "$GLOG"; then
  ok "symlink"
else
  bad "symlink"; grep -E 'readlink=|symlink_content=' "$GLOG" || true
fi

# fifo + socket types
if grep -qE '^prw-' "$GLOG" && grep -qE '^srwx' "$GLOG"; then
  ok "special_types (prw-, srwx)"
else
  bad "special_types"; grep -E '^[ps]' "$GLOG" || true
fi

# loader exec
if grep -q 'EXEC_OK from agentvfs' "$GLOG"; then ok "exec (loader)"; else bad "exec (loader)"; fi

# sha256 equals host original
sha_ok=1
for f in p0probe usr/bin/env; do
  h=$(sha256sum "$OUT/rootfs/$f" | cut -d' ' -f1)
  g=$(grep "sha256.* /mnt/vfs/$f\|/mnt/vfs/$f\$" "$GLOG" | grep -oE '^[0-9a-f]{64}' | head -1 || true)
  if [[ -z $g ]]; then
    g=$(grep -F "/mnt/vfs/$f" "$GLOG" | grep -oE '[0-9a-f]{64}' | head -1 || true)
  fi
  if [[ $h != "$g" || -z $g ]]; then
    echo "  sha256 mismatch on $f: host=$h guest=$g"
    sha_ok=0
  fi
done
if [[ $sha_ok = 1 ]]; then ok "sha256 (p0probe, usr/bin/env)"; else bad "sha256"; fi

# user.* xattr reads back
if grep -q "user.gate2=$XATTR_VALUE" "$GLOG"; then
  ok "xattr (user.gate2)"
else
  bad "xattr"; grep -i 'xattr' "$GLOG" || true
fi

# mutation smoke: guest re-read it, host store picked it up
if grep -q "WRITE_SMOKE_GUEST content=$WRITE_PAYLOAD" "$GLOG" \
   && grep -aq "$WRITE_PAYLOAD" "$OUT/store2/data.pack" 2>/dev/null; then
  echo "WRITE_SMOKE_OK"
  ok "write_smoke"
else
  bad "write_smoke (guest marker or store payload missing)"
  grep 'WRITE_SMOKE' "$GLOG" || true
  ls -la "$OUT/store2" 2>/dev/null || true
fi

# guest ran to completion
if grep -q '^GATE2_DONE' "$GLOG"; then ok "guest_completed"; else bad "guest_completed"; fi

echo
if [[ $fail = 0 && $pass -gt 0 ]]; then
  echo "GATE2_PASS ($pass checks)"
  exit 0
else
  echo "GATE2_FAIL ($pass passed, $fail failed) — guest log: $GLOG"
  exit 1
fi
