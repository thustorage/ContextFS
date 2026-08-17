#!/usr/bin/env bash
# page-cache census spike (measurement-only; explore.md "Guest page-cache
# elision from the RAM image" open item — census run 2026-08-17).
#
# No existing gate run leaves the corpus the census needs: the mechanism
# gates (13/21/23) boot initramfs probe guests whose stores hold a handful
# of files, and gate9e's parent store holds 0.03 MiB of markers — their
# snap.mem is initramfs RAM, not a page-cache-populated agent workload.
# This spike boots the real agent-state shape (fsdig8__pytest-5631: FC +
# nydusd agentvfs over the 2.6 GB RAFS pack, 2 vcpu / 4096 MiB, NON-DAX —
# the default configuration), warms the page cache with a bounded
# realistic read set (python startup, pytest --collect-only over /testbed,
# git status/log), dumps /proc/meminfo pre/post, then takes a Full
# snapshot and exits. The census itself is offline:
#   cargo build --release -p agentvfs --example page_census
#   ./target/release/examples/page_census \
#       /mnt/disk/agentstate/fc-fixture/fsdig8__pytest-5631/rootfs \
#       $OUT/run/snap.mem
#
# Usage: OUT=<dir> bash scripts/spike/page-cache-census.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p24-census}"
FIX=/mnt/disk/agentstate/fc-fixture
IID=fsdig8__pytest-5631
NYDUSD=${AGENTVFS_NYDUSD_BIN:-$ROOT/target/release/nydusd}
FC=${AGENTVFS_FC_BIN:-$ROOT/thirdparty/firecracker/build/cargo_target/release/firecracker}
[[ -x $FC ]] || FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
[[ -f $FIX/$IID/boot.rafs && -f $FIX/vmlinuz && -f $FIX/irfs.cpio.gz ]] \
  || { echo "fixture incomplete under $FIX/$IID (boot.rafs / vmlinuz / irfs.cpio.gz)" >&2; exit 1; }

mkdir -p "$OUT/run"
R=$OUT/run
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT

log() { echo "[$(date +%H:%M:%S)] $*"; }

# --- spike initramfs: the fixture irfs with /init replaced -----------------
# Same busybox + kernel-matched virtiofs.ko (module match is the 7.0-host
# lesson in fc_fixture.sh); only the init differs — instead of the replay
# driver it chroots into the store-served root and runs the bounded warmup.
log "building spike initramfs"
SPIKE_IRFS=$OUT/irfs-spike
rm -rf "$SPIKE_IRFS"; mkdir -p "$SPIKE_IRFS"
( cd "$SPIKE_IRFS" && zcat "$FIX/irfs.cpio.gz" | cpio -idm --quiet )
cat > "$SPIKE_IRFS/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
ip link set lo up 2>/dev/null || true
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /newroot
mount -t virtiofs agentvfs /newroot || echo "ASRUN_FATAL: virtiofs mount failed"
mkdir -p /newroot/dev
mount -o move /dev /newroot/dev || echo "ASRUN_FATAL: mount -o move /dev failed"
[ -c /newroot/dev/null ] || echo "ASRUN_FATAL: /newroot/dev/null not a char device post-move"
mount -t proc proc /newroot/proc
mount -t sysfs sysfs /newroot/sys
# chroot, not switch_root: identical page-cache effect, no INIT-file-in-rootfs
# needed. bash -s reads the warmup from stdin (the heredoc); the trailing
# sleep loop keeps PID 1 alive so the host can snapshot at leisure.
chroot /newroot /bin/bash -s <<'WARM'
mount -t tmpfs tmpfs /dev/shm 2>/dev/null || true
ENVNAME=$(cat /opt/agentstate/conda-env-name 2>/dev/null || echo testbed)
export PATH="/opt/miniconda3/bin:/opt/miniconda3/envs/${ENVNAME}/bin:$PATH"
export HOME=/root
git config --global --add safe.directory /testbed 2>/dev/null
echo CENSUS_BOOT_OK
echo CENSUS_MEMINFO_PRE_BEGIN; cat /proc/meminfo; echo CENSUS_MEMINFO_PRE_END
# the trajectory's own opening shape (pytest-5631 steps 1-8): git ops, a
# grep sweep over the tree, conda env activation, python -m pytest
cd /testbed || echo "ASRUN_FATAL: no /testbed"
git log --oneline -5
python --version
grep -rn "num_mock_patch_args" --include="*.py" . 2>/dev/null | head -5
ls changelog/ 2>/dev/null | wc -l
source activate "$ENVNAME" 2>/dev/null || conda activate "$ENVNAME" 2>/dev/null || true
echo CENSUS_ENV_PYTHON=$(command -v python)
python -c 'import numpy' 2>/dev/null && echo CENSUS_NUMPY_OK || echo CENSUS_NUMPY_ABSENT
mkdir -p /tmp/repro && printf 'def test_x():\n    assert sum(range(4)) == 6\n' > /tmp/repro/test_probe.py
python -m pytest /tmp/repro/test_probe.py --collect-only -q 2>&1 | tail -3
# the bulk read set an agent drive touches: the testbed package + tests
python -c 'import sys; sys.path.insert(0, "src"); import pytest; print("CENSUS_INTREE", pytest.__file__)' 2>&1 | tail -1
find /testbed/src /testbed/testing -name '*.py' -exec cat {} + > /dev/null 2>&1
echo CENSUS_SWEEP_DONE
# heavier dig shape: the full in-tree suite collect (the dig step's read
# set — every test module + conftest imported) and the mirror wheels read
# (the trajectory's pip-install path)
python -m pytest testing/ --collect-only -q -p no:cacheprovider 2>&1 | tail -2
echo CENSUS_FULLCOLLECT_DONE
find /mirror -type f -exec cat {} + > /dev/null 2>&1
echo CENSUS_MIRROR_DONE
sync
echo CENSUS_MEMINFO_POST_BEGIN; cat /proc/meminfo; echo CENSUS_MEMINFO_POST_END
echo CENSUS_WARM_DONE
while :; do sleep 60; done
WARM
EOF
chmod +x "$SPIKE_IRFS/init"
( cd "$SPIKE_IRFS" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-spike.cpio.gz"

# --- nydusd over the instance pack (plain, non-DAX — the default config) ---
log "starting nydusd ($IID pack)"
cat > "$R/cfg.json" <<EOF
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$FIX/$IID/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$R/cache" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$R/store",
    "branch": "main",
    "dax": false,
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0
  }
}
EOF
rm -f "$R/vhost.sock" "$R/api.sock"; : > "$R/nydusd.log"
"$NYDUSD" virtiofs --sock "$R/vhost.sock" --rlimit-nofile 0 \
  --apisock "$R/api.sock" --log-file "$R/nydusd.log" \
  --config "$R/cfg.json" --bootstrap "$FIX/$IID/boot.rafs" \
  < /dev/null > /dev/null 2> "$R/nydusd.err" &
PIDS+=($!)
for _ in $(seq 100); do [[ -S $R/vhost.sock && -S $R/api.sock ]] && break; sleep 0.1; done
[[ -S $R/vhost.sock ]] || { tail -n 20 "$R/nydusd.log" "$R/nydusd.err" >&2 || true; echo "nydusd never came up" >&2; exit 1; }

# --- Firecracker: the agent-state cell shape, pre-fault OFF ----------------
# asprefault=0: untouched guest pages stay all-zero in snap.mem — the census
# gets a clean three-way split (zero / fs-reconstructible / other) instead of
# the §10 pre-fault pattern polluting the free pool.
log "starting firecracker"
rm -f "$R/fc.sock" "$R/fifo"; : > "$R/guest.log"; : > "$R/fc.log"
mkfifo "$R/fifo"
exec {FCFD}<>"$R/fifo"
( cd "$R" && exec "$FC" --api-sock "$R/fc.sock" --id "p24-census-$$" ) \
  <&"$FCFD" > "$R/guest.log" 2> "$R/fc.log" &
PIDS+=($!)
for _ in $(seq 100); do [[ -S $R/fc.sock ]] && break; sleep 0.1; done
[[ -S $R/fc.sock ]] || { tail -n 20 "$R/fc.log" >&2 || true; echo "FC never created its socket" >&2; exit 1; }

fc_must() { # <method> <path> <json>
  local code
  code=$(curl -sS --unix-socket "$R/fc.sock" -X "$1" -H 'Content-Type: application/json' \
           --data-raw "$3" -o /dev/null -w '%{http_code}' "http://localhost$2")
  [[ $code == 2* ]] || { echo "fc $1 $2 -> $code" >&2; exit 1; }
}
fc_must PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 4096}'
fc_must PUT /boot-source "{
  \"kernel_image_path\": \"$FIX/vmlinuz\",
  \"initrd_path\": \"$OUT/irfs-spike.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off asprefault=0\"
}"
fc_must PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"$R/vhost.sock\", \"tag\": \"agentvfs\"}"
fc_must PUT /actions '{"action_type": "InstanceStart"}'

log "waiting for the warmup (boot + pytest --collect-only; capped 420 s)"
t0=$SECONDS
until grep -q CENSUS_WARM_DONE "$R/guest.log" 2>/dev/null; do
  if (( SECONDS - t0 > 420 )); then
    tail -n 40 "$R/guest.log" >&2 || true
    echo "CENSUS_WARM_DONE never appeared" >&2; exit 1
  fi
  grep -q 'ASRUN_FATAL' "$R/guest.log" && { tail -n 20 "$R/guest.log" >&2; echo "fatal in guest" >&2; exit 1; }
  sleep 2
done
log "warmup done in $((SECONDS - t0)) s — pausing + snapshotting"

fc_must PATCH /vm '{"state": "Paused"}'
fc_must PUT /snapshot/create "{
  \"snapshot_path\": \"$R/snap.vmstate\",
  \"mem_file_path\": \"$R/snap.mem\",
  \"snapshot_type\": \"Full\"
}"
[[ -s $R/snap.vmstate && -s $R/snap.mem ]] || { echo "snapshot files missing" >&2; exit 1; }
log "snapshot: $(stat -c %s "$R/snap.mem") bytes -> $R/snap.mem"

echo
echo "=== guest meminfo (post-warm) ==="
sed -n '/CENSUS_MEMINFO_POST_BEGIN/,/CENSUS_MEMINFO_POST_END/p' "$R/guest.log" \
  | grep -E 'MemTotal|MemFree|Cached|Buffers|AnonPages|Slab|Mapped' || true
echo
log "done. Next: ./target/release/examples/page_census $FIX/$IID/rootfs $R/snap.mem"
