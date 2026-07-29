#!/usr/bin/env bash
# Mini rootfs with the features v1 could not represent: hardlinks, xattrs,
# FIFO, and a Unix socket. With AGENTVFS_FIXTURE_SUDO=1 it also creates
# character/block devices plus a security.capability xattr; nightly uses that
# mode to augment a real container rootfs with deterministic acceptance probes.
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
python3 - "$OUT/run/socket" <<'PY'
import socket
import sys

sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.bind(sys.argv[1])
sock.close()
PY
setfattr -n user.agentvfs -v mini "$OUT/usr/bin/git" 2>/dev/null || \
  { echo "setfattr missing" >&2; exit 1; }
# unprivileged hardlink with identical content but DISJOINT inode (must not merge)
printf '#!/bin/sh\nexit 0\n' > "$OUT/usr/bin/git-copy"
if [[ ${AGENTVFS_FIXTURE_SUDO:-0} == 1 ]]; then
  if [[ $(id -u) == 0 ]]; then
    PRIV=()
  else
    PRIV=(sudo -n)
  fi
  "${PRIV[@]}" mknod "$OUT/dev/null" c 1 3
  "${PRIV[@]}" mknod "$OUT/dev/loop0" b 7 0
  "${PRIV[@]}" setcap cap_net_raw+ep "$OUT/usr/bin/git-copy"
fi
echo "mini rootfs at $OUT"
