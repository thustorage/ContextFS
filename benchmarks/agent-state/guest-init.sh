#!/bin/bash
# guest-init for the agentvfs-FC adapter: runs the replay driver inside the
# Firecracker guest (root = AgentVFS layer over RAFS) with the serial
# transport. Shape comes from the kernel cmdline (asshape=...).
echo ASRUN_BOOT
mount -t proc proc /proc 2>/dev/null
mount -t sysfs sysfs /sys 2>/dev/null
# /dev must be real devtmpfs, moved into the real root by the initrd (v5
# cause C: the repacked rootfs carries flattened device nodes; a
# store-served /dev put pylint's POSIX-semaphore traffic into the
# committed store and let the workload delete /dev/null mid-run). Verify
# loudly — the old silent `mount ... 2>/dev/null` here wrote stderr into
# the store's /dev/null regular file and hid the failure.
[ -c /dev/null ] || echo "ASRUN_FATAL: /dev/null is not a char device (store-served /dev)"
mkdir -p /dev/shm
mount -t tmpfs tmpfs /dev/shm || echo "ASRUN_FATAL: tmpfs /dev/shm mount failed"

# Pre-fault guest RAM (the §10 fix): FC demand-maps guest memory, so every
# first touch of a guest page is an NPF exit to KVM (~2-4 us/page) — a
# footprint-growing workload pays ~1 s per fresh GiB, mid-run. Touch every
# page once HERE, off the verb path: ~2.8 GiB leaves headroom under the
# 4 GiB envelope and costs ~3 s at boot; all later guest-physical reuse is
# NPT-warm. Skippable via asprefault=0 on the cmdline: with 2M hugetlbfs
# backing (the memserve granule path, §11) the first-touch tax drops 512x
# (~1.4k faults per GiB) and the pre-fault's only effect left is forcing
# the whole working set resident — which fattens every mincore Diff.
if ! grep -q "asprefault=0" /proc/cmdline; then
python3 - <<'EOF' || echo "ASRUN_WARN: RAM pre-fault failed (continuing)"
b = bytearray(2800*1024*1024)
for o in range(0, len(b), 4096):
    b[o] = 1
del b
print("PREFAULT_DONE")
EOF
fi

SHAPE=$(sed -n 's/.*asshape=\([a-z]*\).*/\1/p' /proc/cmdline)
SHAPE=${SHAPE:-linear}
# Phase 16 census: host asked for step markers (adapters_fc.py ascensus=1)
if grep -q "ascensus=1" /proc/cmdline; then
    export AGENTVFS_CENSUS=1
fi
ENVNAME=$(cat /opt/agentstate/conda-env-name 2>/dev/null || echo testbed)
export AGENTSTATE_MIRROR=/mirror
export AGENTSTATE_CONDA_ENV="/opt/miniconda3/envs/${ENVNAME}/bin"
# match the container arms' environment: full conda PATH (activate/pip live
# in miniconda3/bin, not the env dir) and git safe.directory (RAFS preserves
# host uids; guest root would otherwise hit "dubious ownership", rc=128).
# HOME: PID 1 inherits HOME=/ from the kernel, so ${HOME:-/root} never
# fires — force it (v5 cause G: matplotlib's font cache and django's
# manage.py fail with HOME=/).
export PATH="/opt/miniconda3/bin:${AGENTSTATE_CONDA_ENV}:$PATH"
export HOME=/root
git config --global --add safe.directory /testbed 2>/dev/null
# NOTE: loopback (lo) is brought up by the initrd /init (fc_fixture.sh,
# busybox ip) before switch_root — an in-guest ioctl here was tried and
# perturbed /dev state on this kernel; keep it in the initrd.

mkdir -p /tmp/asrun
cd /testbed
python3 /opt/agentstate/replay_driver.py "/opt/agentstate/steps-${SHAPE}.jsonl" \
    --workspace /testbed --run-dir /tmp/asrun \
    --transport serial --think-cap 0 < /dev/ttyS0
RC=$?

echo ASRUN_LOG_BEGIN
cat /tmp/asrun/steps-log.csv 2>/dev/null
echo ASRUN_LOG_END
echo ASRUN_EXECLOG_BEGIN
cat /tmp/asrun/exec.log 2>/dev/null
echo ASRUN_EXECLOG_END
echo ASRUN_DONE rc=$RC
sync
reboot -f
