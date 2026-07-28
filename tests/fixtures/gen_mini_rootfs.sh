#!/usr/bin/env bash
# Mini rootfs with the features v1 could not represent: hardlinks, xattrs,
# fifo, socket (created on demand by the test), ownership variety via chmod.
# Optional with sudo: a char device and a security.capability xattr.
set -euo pipefail
OUT=$1
rm -rf "$OUT"
mkdir -p "$OUT"/{usr/bin,etc,run,dev}
printf '#!/bin/sh\nexit 0\n' > "$OUT/usr/bin/git"; chmod 755 "$OUT/usr/bin/git"
ln "$OUT/usr/bin/git" "$OUT/usr/bin/git-receive-pack"
ln "$OUT/usr/bin/git" "$OUT/usr/bin/git-upload-pack"
echo 'rootfs' > "$OUT/etc/hostname"; chmod 644 "$OUT/etc/hostname"
ln -s /usr/bin/git "$OUT/usr/bin/g"
mkfifo "$OUT/run/pipe"
setfattr -n user.agentvfs -v mini "$OUT/usr/bin/git" 2>/dev/null || \
  { echo "setfattr missing" >&2; exit 1; }
# unprivileged hardlink with identical content but DISJOINT inode (must not merge)
printf '#!/bin/sh\nexit 0\n' > "$OUT/usr/bin/git-copy"
if [[ ${AGENTVFS_FIXTURE_SUDO:-0} == 1 ]]; then
  sudo mknod "$OUT/dev/null" c 1 3
  sudo setcap cap_net_raw+ep "$OUT/usr/bin/git-copy" || true
fi
echo "mini rootfs at $OUT"
