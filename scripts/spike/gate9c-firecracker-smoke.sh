#!/usr/bin/env bash
# Gate 9c stage-1 smoke: boot a Firecracker microVM whose root filesystem is
# served over the NEW in-tree virtio-fs (vhost-user fs) device by the vendored
# nydusd with the AgentVfs backend, and verify guest reads/writes end-to-end.
#
# This is the Firecracker twin of scripts/gate2-readpath.sh (which boots QEMU
# with -device vhost-user-fs-pci): same nydusd launch recipe, same RAFS
# fixture, same guest checks, same marker conventions (MOUNT_OK, LISTING_*,
# WRITE_SMOKE_GUEST, <GATE>_DONE). The VMM under test is the submodule
# working tree at thirdparty/firecracker (branch virtio-fs-device):
#
#   PUT /machine-config {"vcpu_count": 1, "mem_size_mib": 512}
#   PUT /boot-source    {"kernel_image_path": ..., "initrd_path": ...,
#                        "boot_args": "console=ttyS0 reboot=k panic=1 pci=off"}
#   PUT /fs/agentvfs    {"fs_id": "agentvfs", "socket": "<vhost sock>",
#                        "tag": "agentvfs"}
#   PUT /actions        {"action_type": "InstanceStart"}
#
# Firecracker is MMIO-only here (no --enable-pci): pci=off on the cmdline and
# the VMM auto-appends virtio_mmio.device=... for the registered fs device.
# The vhost-user socket connect happens at PUT /fs time, so nydusd must be
# listening first. Fresh agentvfs pack store per run so the write smoke is
# observable host-side (payload greppable in data.pack), exactly like gate2.
#
# Reuses /tmp/p0 fixtures from the earlier gates: vmlinuz, boot.rafs + blobs,
# rootfs (host-side listing reference) and irfs2 (busybox + virtiofs.ko +
# xattr_probe). The initramfs is rebuilt from irfs2 with a gate9c init: the
# gate2 check sequence with renamed markers and `reboot -f` at the end —
# Firecracker has no ACPI S5 (guest `poweroff -f` just halts the kernel:
# "Power off not available"), but it exits cleanly on the i8042 reset that
# `reboot -f` triggers with reboot=k (that is why reboot=k is in the stock
# Firecracker cmdline). QEMU with -no-reboot exits on the same reboot.
#
# Listing assertion: the guest listing is compared against a QEMU reference
# boot of the SAME image + backend + initramfs (transport parity — the check
# that actually isolates the device under test). The host-listing delta is
# also asserted: the AgentVfs overlay readdir-merge bug that once dropped 4
# base entries here (one per READDIRPLUS page boundary per cold child — the
# opendir snapshot pinned nothing) was FIXED 2026-08-01 (vfs.rs open-handle
# pins; cargo test -p agentvfs 207/207, gate2 11/11). A residual 1-line delta
# was a serial-console printk interleave; extract_listing now strips those.
#
# Idempotent. Prints GATE9C_PASS / GATE9C_FAIL per check and one summary
# line; exit 0 only when every counted check passes. Artifacts under $OUT
# (/tmp/p9c): gate9c-guest.log (FC serial), gate9c-fc.log (VMM stderr),
# gate9c-nydusd.log, qemu-guest.log (reference boot), gate9c-*-listing.txt.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p9c}
P0=${P0:-/tmp/p0}
mkdir -p "$OUT/cache" "$OUT/cache-qemu"

FC_DIR=$ROOT/thirdparty/firecracker
FC=$FC_DIR/build/cargo_target/debug/firecracker
GLOG=$OUT/gate9c-guest.log
FCLOG=$OUT/gate9c-fc.log
NLOG=$OUT/gate9c-nydusd.log
FC_SOCK=$OUT/fc-api.sock
VSOCK=$OUT/vhost9c.sock
XATTR_VALUE=gate2-xattr-value
WRITE_PAYLOAD=GATE9C_WRITE_PAYLOAD_v1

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

# --- 0. daemons under test ----------------------------------------------------
# Always build: cargo is a no-op when the tree is fresh, and this guarantees
# the binaries match the current sources (same convention as gate2).
log "building vendored nydusd"
cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml"
nydusd=$ROOT/target/debug/nydusd

# The host lacks the libseccomp.so dev symlink; link against a shim inside the
# firecracker tree (ignored build/ dir) via LIBRARY_PATH.
if [[ ! -e $FC_DIR/build/seccomp-shim/libseccomp.so ]]; then
  mkdir -p "$FC_DIR/build/seccomp-shim"
  ln -s /lib/x86_64-linux-gnu/libseccomp.so.2 "$FC_DIR/build/seccomp-shim/libseccomp.so"
fi
log "building firecracker (debug, musl-target toolchain via rust-toolchain.toml)"
# Must build from inside the tree: cargo discovers .cargo/config.toml (which
# sets target-dir=build/cargo_target and required env) from the cwd upward,
# NOT from --manifest-path. Building from elsewhere silently lands the binary
# in a different target dir than $FC below.
( cd "$FC_DIR" && LIBRARY_PATH="$FC_DIR/build/seccomp-shim${LIBRARY_PATH:+:$LIBRARY_PATH}" \
    cargo build )

command -v qemu-system-x86_64 > /dev/null \
  || { echo "qemu-system-x86_64 required for the reference boot" >&2; exit 1; }

# --- 1. fixtures from /tmp/p0 ---------------------------------------------------
for f in "$P0/vmlinuz" "$P0/boot.rafs" "$P0/rootfs/p0fix/orig"; do
  [[ -e $f ]] || { echo "missing fixture $f — run scripts/gate2-readpath.sh first" >&2; exit 1; }
done
[[ -n $(ls -A "$P0/blobs" 2>/dev/null) ]] || { echo "$P0/blobs is empty" >&2; exit 1; }

# --- 2. nydusd configs with the "agentvfs" side key (gate2 shape) ----------------
# Fresh pack store per run: first boot mounts an empty tree over the RAFS
# base, and the write-smoke assertion greps a clean data.pack.
write_config() { # write_config <store> <cache> <dest>
  cat > "$3" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$P0/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$2" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$1",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0
  }
}
JSON
}
rm -rf "$OUT/store" "$OUT/store-qemu"
write_config "$OUT/store" "$OUT/cache" "$OUT/nydusd-agentvfs.json"
write_config "$OUT/store-qemu" "$OUT/cache-qemu" "$OUT/nydusd-qemu.json"

# --- 3. initramfs: gate2 check sequence, gate9c markers, reboot -f ----------------
# Reuses irfs2's contents (busybox + applet symlinks, virtiofs.ko decompressed
# on the host, static xattr_probe). Rebuilds them from the gate2 recipe when
# irfs2 is absent.
if [[ -x $P0/irfs2/bin/busybox && -f $P0/irfs2/lib/modules/virtiofs.ko \
   && -x $P0/irfs2/bin/xattr_probe ]]; then
  rm -rf "$OUT/irfs"; cp -a "$P0/irfs2" "$OUT/irfs"
else
  log "rebuilding initramfs contents from the gate2 recipe"
  KVER=$(uname -r)
  rm -rf "$OUT/irfs"; mkdir -p "$OUT/irfs"/{bin,proc,sys,dev,mnt,lib/modules}
  cp "$(command -v busybox)" "$OUT/irfs/bin/busybox"
  ( cd "$OUT/irfs/bin" && for f in $(./busybox --list); do
      [[ $f = busybox ]] && continue
      ln -sf busybox "$f"
    done )
  gcc -static -O2 -o "$OUT/irfs/bin/xattr_probe" "$P0/xattr_probe.c"
  ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
  case "$ko" in
    *.zst) zstd -dq -c "$ko" > "$OUT/irfs/lib/modules/virtiofs.ko" ;;
    *.xz)  xz -dc "$ko" > "$OUT/irfs/lib/modules/virtiofs.ko" ;;
    *.gz)  gzip -dc "$ko" > "$OUT/irfs/lib/modules/virtiofs.ko" ;;
    *)     cp "$ko" "$OUT/irfs/lib/modules/virtiofs.ko" ;;
  esac
fi
cat > "$OUT/irfs/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo MOUNT_FAILED; reboot -f; exec /bin/sh; }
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
echo "GATE9C_WRITE_PAYLOAD_v1" > /mnt/vfs/gate9cwrite
sync
echo 3 > /proc/sys/vm/drop_caches
echo "WRITE_SMOKE_GUEST content=$(cat /mnt/vfs/gate9cwrite)"
echo "GATE9C_DONE"
reboot -f
exec /bin/sh
INIT
chmod +x "$OUT/irfs/init"
( cd "$OUT/irfs" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs9c.cpio.gz" )

# start_nydusd <config> <vhost-sock> <api-sock> <log> -> echoes pid
start_nydusd() {
  rm -f "$2" "$3"
  # NOTE: the daemon MUST NOT inherit this function's stdout — it runs inside
  # $(...) and a background process holding the pipe open blocks the capture
  # (and the whole script) forever. It logs to --log-file anyway.
  "$nydusd" virtiofs --sock "$2" --rlimit-nofile 0 \
    --apisock "$3" --log-file "$4" \
    --config "$1" --bootstrap "$P0/boot.rafs" < /dev/null > /dev/null 2>&1 &
  local pid=$!
  for _ in $(seq 100); do [[ -S $2 ]] && break; sleep 0.1; done
  if [[ ! -S $2 ]]; then
    echo "nydusd never created $2; see $4" >&2
    tail -20 "$4" >&2 || true
    exit 1
  fi
  echo "$pid"
}

# extract_listing <serial-log> <dest>
extract_listing() {
  # Sanitize serial-console printk interleaves: a kernel printk can land
  # mid-line in the Firecracker serial log, appending ` [   0.912345] …` to a
  # path line. Strip the fragment before sorting (the pattern cannot appear in
  # a real fixture path).
  tr -d '\r' < "$1" | sed -n '/^LISTING_BEGIN$/,/^LISTING_END$/p' | sed '1d;$d' \
    | sed 's/ *\[ *[0-9][0-9.]*\] .*$//' \
    | grep '^\.' | LC_ALL=C sort > "$2" || true
}

# --- 4. firecracker boot (device under test) ---------------------------------------
log "starting vendored nydusd (AgentVfs backend, fresh store $OUT/store)"
NYDUS_PID=$(start_nydusd "$OUT/nydusd-agentvfs.json" "$VSOCK" "$OUT/api9c.sock" "$NLOG")
PIDS+=("$NYDUS_PID")

# Serial console is stdio by default: guest ttyS0 lands on stdout -> $GLOG,
# the VMM's own log stays on stderr -> $FCLOG.
rm -f "$FC_SOCK"
log "starting firecracker"
"$FC" --api-sock "$FC_SOCK" --id gate9c \
  < /dev/null > "$GLOG" 2> "$FCLOG" &
FC_PID=$!; PIDS+=("$FC_PID")
for _ in $(seq 100); do [[ -S $FC_SOCK ]] && break; sleep 0.1; done
if [[ ! -S $FC_SOCK ]]; then
  echo "firecracker never created $FC_SOCK; see $FCLOG" >&2
  tail -20 "$FCLOG" >&2 || true
  exit 1
fi

# fc_api <METHOD> <path> [json-body]; fails the script on transport or
# non-2xx (firecracker error responses carry {"fault_message": ...}).
fc_api() {
  local method=$1 path=$2 body=${3:-} resp code
  local args=(-sS --unix-socket "$FC_SOCK" -X "$method"
              -H 'Content-Type: application/json')
  [[ -n $body ]] && args+=(--data-raw "$body")
  if ! resp=$(curl "${args[@]}" -w $'\n%{http_code}' "http://localhost$path" 2>&1); then
    echo "fc_api $method $path: curl transport error: $resp" >&2
    return 1
  fi
  code=${resp##*$'\n'}
  if [[ $code != 2* ]]; then
    echo "fc_api $method $path -> HTTP $code: ${resp%$'\n'*}" >&2
    return 1
  fi
}

log "configuring microVM (machine-config, boot-source, fs device)"
fc_api PUT /machine-config '{"vcpu_count": 1, "mem_size_mib": 512}'
fc_api PUT /boot-source "{
  \"kernel_image_path\": \"$P0/vmlinuz\",
  \"initrd_path\": \"$OUT/initramfs9c.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
}"
fc_api PUT /fs/agentvfs "{
  \"fs_id\": \"agentvfs\",
  \"socket\": \"$VSOCK\",
  \"tag\": \"agentvfs\"
}"

log "InstanceStart"
fc_api PUT /actions '{"action_type": "InstanceStart"}'

# --- 5. wait for the guest, then for the VMM to exit on `reboot -f` ---------------
done_seen=0
for _ in $(seq 240); do   # up to 120 s for GATE9C_DONE
  if grep -q GATE9C_DONE "$GLOG" 2>/dev/null; then done_seen=1; break; fi
  kill -0 "$FC_PID" 2>/dev/null || break
  sleep 0.5
done

# `reboot -f` (reboot=k) makes firecracker exit on its own; give it 10 s.
fc_exited=0
if [[ $done_seen = 1 ]]; then
  for _ in $(seq 50); do
    kill -0 "$FC_PID" 2>/dev/null || { fc_exited=1; break; }
    sleep 0.2
  done
fi
if [[ $fc_exited = 1 ]]; then
  wait "$FC_PID" 2>/dev/null || true
  PIDS=("${PIDS[@]/$FC_PID}")
fi
extract_listing "$GLOG" "$OUT/gate9c-guest-listing.txt"

# --- 6. QEMU reference boot (same image, same backend, same initramfs) -------------
# Isolates the device under test: any listing difference between the two
# transports is a device bug; any difference vs the host rootfs that BOTH
# share is a nydusd-side issue (see KNOWN_ISSUE in the results).
log "QEMU reference boot (fresh store $OUT/store-qemu)"
QNYDUS_PID=$(start_nydusd "$OUT/nydusd-qemu.json" "$OUT/vhost-qemu.sock" \
                          "$OUT/api-qemu.sock" "$OUT/qemu-nydusd.log")
PIDS+=("$QNYDUS_PID")
qemu-system-x86_64 -m 1024 -smp 2 -nographic -no-reboot \
  -enable-kvm -cpu host \
  -object memory-backend-memfd,id=mem,size=1024M,share=on \
  -numa node,memdev=mem \
  -chardev socket,id=vfs,path="$OUT/vhost-qemu.sock" \
  -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs \
  -kernel "$P0/vmlinuz" -initrd "$OUT/initramfs9c.cpio.gz" \
  -append "console=ttyS0 rdinit=/init" > "$OUT/qemu-guest.log" 2>&1 &
QPID=$!; PIDS+=("$QPID")
for _ in $(seq 240); do
  grep -q GATE9C_DONE "$OUT/qemu-guest.log" 2>/dev/null && break
  kill -0 "$QPID" 2>/dev/null || break
  sleep 0.5
done
kill_pid "$QPID"; PIDS=("${PIDS[@]/$QPID}")
kill_pid "$QNYDUS_PID"; PIDS=("${PIDS[@]/$QNYDUS_PID}")
extract_listing "$OUT/qemu-guest.log" "$OUT/qemu-guest-listing.txt"

# --- 7. results ----------------------------------------------------------------------
pass=0; fail=0
ok()  { pass=$((pass+1)); echo "GATE9C_PASS $1"; }
bad() { fail=$((fail+1)); echo "GATE9C_FAIL $1"; }

log "RESULTS (guest log: $GLOG, firecracker log: $FCLOG, nydusd log: $NLOG)"

# backend selection actually happened
if grep -q "AgentVfs filesystem imported" "$NLOG" 2>/dev/null; then
  ok "backend_agentvfs"
else
  bad "backend_agentvfs (no 'AgentVfs filesystem imported' in $NLOG)"
fi

# MOUNT_OK
if grep -q '^MOUNT_OK' "$GLOG"; then ok "mount (MOUNT_OK)"; else bad "mount (MOUNT_OK missing)"; fi

# listing: transport parity with the QEMU reference boot
( cd "$P0/rootfs" && find . | LC_ALL=C sort ) > "$OUT/gate9c-host-listing.txt"
if [[ -s $OUT/gate9c-guest-listing.txt && -s $OUT/qemu-guest-listing.txt ]] \
   && cmp -s "$OUT/qemu-guest-listing.txt" "$OUT/gate9c-guest-listing.txt"; then
  ok "listing_parity ($(wc -l < "$OUT/gate9c-guest-listing.txt") entries, firecracker == qemu)"
else
  bad "listing_parity (firecracker vs qemu diff:)"
  diff "$OUT/qemu-guest-listing.txt" "$OUT/gate9c-guest-listing.txt" | head -20 || true
fi

# host-rootfs delta. This is a HARD check: the AgentVfs overlay readdir-merge
# bug that once dropped 4 base entries here was fixed 2026-08-01 (vfs.rs
# open-handle pins for the opendir snapshot), and serial printk interleaves
# are stripped by extract_listing — any remaining delta is a real regression.
if cmp -s "$OUT/gate9c-host-listing.txt" "$OUT/gate9c-guest-listing.txt"; then
  ok "listing_vs_host ($(wc -l < "$OUT/gate9c-guest-listing.txt") entries match host rootfs)"
else
  bad "listing_vs_host (host vs firecracker diff:)"
  diff "$OUT/gate9c-host-listing.txt" "$OUT/gate9c-guest-listing.txt" | head -20 || true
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
  h=$(sha256sum "$P0/rootfs/$f" | cut -d' ' -f1)
  g=$(grep -F "/mnt/vfs/$f" "$GLOG" | grep -oE '[0-9a-f]{64}' | head -1 || true)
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
   && grep -aq "$WRITE_PAYLOAD" "$OUT/store/data.pack" 2>/dev/null; then
  echo "WRITE_SMOKE_OK"
  ok "write_smoke"
else
  bad "write_smoke (guest marker or store payload missing)"
  grep 'WRITE_SMOKE' "$GLOG" || true
  ls -la "$OUT/store" 2>/dev/null || true
fi

# guest ran to completion
if grep -q '^GATE9C_DONE' "$GLOG"; then ok "guest_completed"; else bad "guest_completed"; fi

# guest `reboot -f` made the VMM exit cleanly on its own (reboot=k -> i8042
# reset -> firecracker shutdown; no ACPI S5 exists for poweroff)
if [[ $fc_exited = 1 ]]; then
  ok "clean_shutdown (firecracker exited after guest reboot -f)"
else
  bad "clean_shutdown (firecracker still alive after GATE9C_DONE; host killed it)"
fi

echo
if [[ $fail = 0 && $pass -gt 0 ]]; then
  echo "GATE9C_SMOKE_PASS ($pass checks)"
  exit 0
else
  echo "GATE9C_SMOKE_FAIL ($pass passed, $fail failed) — guest log: $GLOG, fc log: $FCLOG"
  exit 1
fi
