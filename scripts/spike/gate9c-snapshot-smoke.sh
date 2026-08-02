#!/usr/bin/env bash
# Gate 9c stage-2 smoke: snapshot/restore of a Firecracker microVM with the
# in-tree virtio-fs (vhost-user fs) device backed by the vendored nydusd
# with the AgentVfs backend, exercising the vhost-user DEVICE_STATE
# transfer both ways.
#
# Flow (the Firecracker twin of the Gate 6 fork semantics):
#   1. boot FC #1 + nydusd #1 (fresh store); guest mounts the fs device,
#      writes a pre-snapshot marker file, syncs, prints READY_FOR_SNAPSHOT
#      and sleeps briefly (the sleep only advances while the vCPU runs).
#   2. host: PUT /vm Paused, PUT /snapshot/create (mem + vmstate, the fs
#      device state carries the nydusd DEVICE_STATE SAVE blob inline).
#   3. kill FC #1 and nydusd #1. Start nydusd #2 (SAME store dir, SAME
#      bootstrap, SAME vhost socket path — the device state inside the
#      snapshot names that socket; new process, new apisock).
#   4. boot FC #2, PUT /snapshot/load (File mem backend, resume_vm=true).
#      The fs device reconnects, re-negotiates DEVICE_STATE and LOADs the
#      blob into the fresh backend before the vrings are enabled; guest
#      memory is restored MAP_SHARED on a private memfd copy so the backend
#      can share it.
#   5. guest wakes, drops caches (so reads must be served by the RESTORED
#      backend, not guest page cache), reads the pre-snapshot marker back
#      (proves the inode-table blob LOAD), writes a post-restore marker,
#      prints GATE9C_SNAP_DONE and reboots (FC exits).
#
# Host assertions: parent boot markers, snapshot files, child read-back
# content, both payloads in the store's data.pack, clean child shutdown.
# Artifacts under $OUT (/tmp/p9c-snap): snap-guest-parent.log,
# snap-guest-child.log, snap-fc{1,2}.log, snap-nydusd{1,2}.log,
# snap.vmstate, snap.mem.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p9c-snap}
P0=${P0:-/tmp/p0}
mkdir -p "$OUT/cache"

FC_DIR=$ROOT/thirdparty/firecracker
FC=$FC_DIR/build/cargo_target/debug/firecracker
PLOG=$OUT/snap-guest-parent.log
CLOG=$OUT/snap-guest-child.log
FC1_SOCK=$OUT/fc1-api.sock
FC2_SOCK=$OUT/fc2-api.sock
VSOCK=$OUT/vhost9c-snap.sock
SNAP_STATE=$OUT/snap.vmstate
SNAP_MEM=$OUT/snap.mem
PRESNAP_PAYLOAD=PRESNAP_PAYLOAD_v1
POSTSNAP_PAYLOAD=POSTSNAP_PAYLOAD_v1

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

# --- 1. fixtures from /tmp/p0 ---------------------------------------------------
for f in "$P0/vmlinuz" "$P0/boot.rafs"; do
  [[ -e $f ]] || { echo "missing fixture $f — run scripts/gate2-readpath.sh first" >&2; exit 1; }
done
[[ -n $(ls -A "$P0/blobs" 2>/dev/null) ]] || { echo "$P0/blobs is empty" >&2; exit 1; }

# --- 2. nydusd config with the "agentvfs" side key (gate2 shape) ----------------
# One store, used by both nydusd processes (sequentially, never concurrently).
rm -rf "$OUT/store"
cat > "$OUT/nydusd-agentvfs.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$P0/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$OUT/store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0
  }
}
JSON

# --- 3. initramfs: snapshot check sequence --------------------------------------
# Reuses irfs2's contents (busybox + applet symlinks, virtiofs.ko decompressed
# on the host). Rebuilds them from the gate2 recipe when irfs2 is absent.
if [[ -x $P0/irfs2/bin/busybox && -f $P0/irfs2/lib/modules/virtiofs.ko ]]; then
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
echo "PRESNAP_PAYLOAD_v1" > /mnt/vfs/presnap_marker
sync
echo "READY_FOR_SNAPSHOT"
# The host pauses the VM, snapshots it and restores a child here; the sleep
# only advances while the vCPU runs, so everything below executes in the
# resumed child.
sleep 6
# Drop guest page cache: the read below must be served by the RESTORED
# backend through the re-LOOKUP'd inode table (the DEVICE_STATE LOAD).
echo 3 > /proc/sys/vm/drop_caches
echo "POSTRESTORE_READ content=$(cat /mnt/vfs/presnap_marker)"
echo "POSTSNAP_PAYLOAD_v1" > /mnt/vfs/postsnap_marker
sync
echo "GATE9C_SNAP_DONE"
reboot -f
exec /bin/sh
INIT
chmod +x "$OUT/irfs/init"
( cd "$OUT/irfs" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs9c-snap.cpio.gz" )

# start_nydusd <vhost-sock> <api-sock> <log> -> echoes pid
start_nydusd() {
  rm -f "$1" "$2"
  # NOTE: the daemon MUST NOT inherit this function's stdout — it runs inside
  # $(...) and a background process holding the pipe open blocks the capture
  # (and the whole script) forever. It logs to --log-file anyway.
  "$nydusd" virtiofs --sock "$1" --rlimit-nofile 0 \
    --apisock "$2" --log-file "$3" \
    --config "$OUT/nydusd-agentvfs.json" --bootstrap "$P0/boot.rafs" \
    < /dev/null > /dev/null 2>&1 &
  local pid=$!
  for _ in $(seq 100); do [[ -S $1 ]] && break; sleep 0.1; done
  if [[ ! -S $1 ]]; then
    echo "nydusd never created $1; see $3" >&2
    tail -20 "$3" >&2 || true
    exit 1
  fi
  echo "$pid"
}

# start_fc <api-sock> <serial-log> <fc-log> -> echoes pid
start_fc() {
  rm -f "$1"
  "$FC" --api-sock "$1" --id gate9c-snap < /dev/null > "$2" 2> "$3" &
  local pid=$!
  for _ in $(seq 100); do [[ -S $1 ]] && break; sleep 0.1; done
  if [[ ! -S $1 ]]; then
    echo "firecracker never created $1; see $3" >&2
    tail -20 "$3" >&2 || true
    exit 1
  fi
  echo "$pid"
}

# fc_api <api-sock> <METHOD> <path> [json-body]; fails the script on transport
# or non-2xx (firecracker error responses carry {"fault_message": ...}).
fc_api() {
  local sock=$1 method=$2 path=$3 body=${4:-} resp code
  local args=(-sS --unix-socket "$sock" -X "$method"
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

# wait_for <marker> <log> <pid> <tenths-of-seconds>
wait_for() {
  for _ in $(seq "$4"); do
    grep -q "$1" "$2" 2>/dev/null && return 0
    kill -0 "$3" 2>/dev/null || return 1
    sleep 0.1
  done
  return 1
}

# --- 4. parent boot ---------------------------------------------------------------
log "starting nydusd #1 (AgentVfs backend, fresh store $OUT/store)"
NYDUS1_PID=$(start_nydusd "$VSOCK" "$OUT/api1.sock" "$OUT/snap-nydusd1.log")
PIDS+=("$NYDUS1_PID")

log "starting firecracker #1 (parent)"
FC1_PID=$(start_fc "$FC1_SOCK" "$PLOG" "$OUT/snap-fc1.log")
PIDS+=("$FC1_PID")

log "configuring parent microVM (machine-config, boot-source, fs device)"
fc_api "$FC1_SOCK" PUT /machine-config '{"vcpu_count": 1, "mem_size_mib": 512}'
fc_api "$FC1_SOCK" PUT /boot-source "{
  \"kernel_image_path\": \"$P0/vmlinuz\",
  \"initrd_path\": \"$OUT/initramfs9c-snap.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
}"
fc_api "$FC1_SOCK" PUT /fs/agentvfs "{
  \"fs_id\": \"agentvfs\",
  \"socket\": \"$VSOCK\",
  \"tag\": \"agentvfs\"
}"

log "InstanceStart (parent)"
fc_api "$FC1_SOCK" PUT /actions '{"action_type": "InstanceStart"}'

log "waiting for READY_FOR_SNAPSHOT in the parent guest"
if ! wait_for READY_FOR_SNAPSHOT "$PLOG" "$FC1_PID" 1200; then
  echo "parent guest never reached READY_FOR_SNAPSHOT; see $PLOG / $OUT/snap-fc1.log" >&2
  tail -20 "$OUT/snap-fc1.log" >&2 || true
  exit 1
fi

# --- 5. pause + snapshot ------------------------------------------------------------
log "pausing the parent"
fc_api "$FC1_SOCK" PATCH /vm '{"state": "Paused"}'

log "creating snapshot (mem + vmstate + embedded backend DEVICE_STATE blob)"
rm -f "$SNAP_STATE" "$SNAP_MEM"
fc_api "$FC1_SOCK" PUT /snapshot/create "{
  \"snapshot_path\": \"$SNAP_STATE\",
  \"mem_file_path\": \"$SNAP_MEM\",
  \"snapshot_type\": \"Full\"
}"
[[ -s $SNAP_STATE && -s $SNAP_MEM ]] || {
  echo "snapshot files missing or empty ($SNAP_STATE, $SNAP_MEM)" >&2
  exit 1
}

log "stopping parent firecracker and nydusd #1"
kill_pid "$FC1_PID";   PIDS=("${PIDS[@]/$FC1_PID}")
kill_pid "$NYDUS1_PID"; PIDS=("${PIDS[@]/$NYDUS1_PID}")

# --- 6. child: fresh backend + restore ----------------------------------------------
# The fresh nydusd must listen on the SAME vhost socket path: the restored
# device state names it. New process, new apisock.
log "starting nydusd #2 (fresh process, same store + bootstrap + socket path)"
NYDUS2_PID=$(start_nydusd "$VSOCK" "$OUT/api2.sock" "$OUT/snap-nydusd2.log")
PIDS+=("$NYDUS2_PID")

log "starting firecracker #2 (child)"
FC2_PID=$(start_fc "$FC2_SOCK" "$CLOG" "$OUT/snap-fc2.log")
PIDS+=("$FC2_PID")

log "loading snapshot into the child (File mem backend, resume_vm=true)"
fc_api "$FC2_SOCK" PUT /snapshot/load "{
  \"snapshot_path\": \"$SNAP_STATE\",
  \"mem_backend\": { \"backend_path\": \"$SNAP_MEM\", \"backend_type\": \"File\" },
  \"resume_vm\": true
}"

log "waiting for GATE9C_SNAP_DONE in the child guest"
snap_done=0
if wait_for GATE9C_SNAP_DONE "$CLOG" "$FC2_PID" 1200; then snap_done=1; fi

# `reboot -f` (reboot=k) makes firecracker exit on its own; give it 10 s.
fc2_exited=0
if [[ $snap_done = 1 ]]; then
  for _ in $(seq 50); do
    kill -0 "$FC2_PID" 2>/dev/null || { fc2_exited=1; break; }
    sleep 0.2
  done
fi
if [[ $fc2_exited = 1 ]]; then
  wait "$FC2_PID" 2>/dev/null || true
  PIDS=("${PIDS[@]/$FC2_PID}")
fi

# --- 7. results ----------------------------------------------------------------------
pass=0; fail=0
ok()  { pass=$((pass+1)); echo "GATE9C_SNAP_PASS $1"; }
bad() { fail=$((fail+1)); echo "GATE9C_SNAP_FAIL $1"; }

log "RESULTS (parent guest: $PLOG, child guest: $CLOG)"

# parent booted and mounted the fs device
if grep -q '^MOUNT_OK' "$PLOG"; then
  ok "parent_mount (MOUNT_OK)"
else
  bad "parent_mount (MOUNT_OK missing in $PLOG)"
fi

# parent reached the snapshot point
if grep -q '^READY_FOR_SNAPSHOT' "$PLOG"; then
  ok "parent_ready (READY_FOR_SNAPSHOT)"
else
  bad "parent_ready"
fi

# snapshot files exist and are non-trivial (asserted earlier, re-report)
ok "snapshot_created ($(stat -c%s "$SNAP_STATE") + $(stat -c%s "$SNAP_MEM") bytes)"

# the backend's SAVE transfer committed the pre-snapshot write to the store
# (agentvfs_device_state_save does flush_all_dirty + commit before writing
# the blob)
if grep -aq "$PRESNAP_PAYLOAD" "$OUT/store/data.pack" 2>/dev/null; then
  ok "presnap_payload_in_store"
else
  bad "presnap_payload_in_store (payload missing in $OUT/store/data.pack)"
fi

# child read the pre-snapshot file back through the RESTORED backend after
# dropping guest page cache — the proof that the inode-table blob LOADed
if grep -q "POSTRESTORE_READ content=$PRESNAP_PAYLOAD" "$CLOG"; then
  ok "child_readback (POSTRESTORE_READ content=$PRESNAP_PAYLOAD)"
else
  bad "child_readback"; grep 'POSTRESTORE_READ' "$CLOG" 2>/dev/null || true
fi

# post-restore writes went through the restored backend into the store
if grep -q '^GATE9C_SNAP_DONE' "$CLOG" \
   && grep -aq "$POSTSNAP_PAYLOAD" "$OUT/store/data.pack" 2>/dev/null; then
  ok "child_write_to_store"
else
  bad "child_write_to_store"
fi

# child ran to completion and the VMM exited on its own
if [[ $snap_done = 1 ]]; then ok "child_completed"; else bad "child_completed (no GATE9C_SNAP_DONE in $CLOG)"; fi
if [[ $fc2_exited = 1 ]]; then
  ok "child_clean_shutdown"
else
  bad "child_clean_shutdown (child firecracker still alive; host killed it)"
fi

echo
if [[ $fail = 0 && $pass -gt 0 ]]; then
  echo "GATE9C_SNAP_SMOKE_PASS ($pass checks)"
  exit 0
else
  echo "GATE9C_SNAP_SMOKE_FAIL ($pass passed, $fail failed) — child log: $CLOG, fc2 log: $OUT/snap-fc2.log"
  exit 1
fi
