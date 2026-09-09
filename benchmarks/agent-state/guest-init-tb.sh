#!/bin/bash
# guest-init for the tb-agentvfs-fc adapter: terminal-bench variant of
# guest-init.sh. Differences from the SWE-bench original:
#   - workspace comes from /opt/agentstate/workspace (baked by
#     fc_fixture_tb.sh from the recorded pi-session cwd: /app, /task, ...)
#     instead of the hardcoded /testbed
#   - no conda (terminal-bench images have no /opt/miniconda3); the driver
#     gets AGENTSTATE_CONDA_ENV=/usr/bin (the OSWorld arm's value)
#   - /testbed is created empty: annotate.py probes write
#     /testbed/agentstate-probe.bin regardless of workspace (same choice as
#     the OSWorld arms — see adapters_osworld.py PROBE comment)
# Markers (ASRUN_*) and the serial transport are identical to guest-init.sh.
# PID 1 gets bash's compiled-in default PATH, which excludes /usr/local/bin —
# the official python:*-based TB images keep python3 ONLY there (observed:
# wal-recovery-ordering, "python3: command not found" -> ASRUN_DONE rc=127).
# The image's own ENV PATH (baked into the pack by fc_fixture_tb.sh) goes
# first: venvs like /opt/biped-env/bin and /opt/venv/bin exist only there
# (docker exec inherited them at generation time). Slim images also lack
# /sbin/reboot; the exit chain at the bottom covers it.
IMGPATH=$(cat /opt/agentstate/env-path 2>/dev/null)
export PATH="${IMGPATH:+$IMGPATH:}/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
# the rest of the image's ENV (PYTHONPATH, LD_LIBRARY_PATH, LANG, ...);
# harness overrides (HOME=/root) come later in this script
[ -f /opt/agentstate/env.sh ] && . /opt/agentstate/env.sh
echo ASRUN_BOOT
mount -t proc proc /proc 2>/dev/null
mount -t sysfs sysfs /sys 2>/dev/null
# /dev must be real devtmpfs, moved into the real root by the initrd (v5
# cause C). Verify loudly.
[ -c /dev/null ] || echo "ASRUN_FATAL: /dev/null is not a char device (store-served /dev)"
mkdir -p /dev/shm
mount -t tmpfs tmpfs /dev/shm || echo "ASRUN_FATAL: tmpfs /dev/shm mount failed"

# Pre-fault guest RAM (see guest-init.sh; skippable via asprefault=0).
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
if grep -q "ascensus=1" /proc/cmdline; then
    export AGENTVFS_CENSUS=1
fi
WORKSPACE=$(cat /opt/agentstate/workspace 2>/dev/null || echo /app)
export AGENTSTATE_MIRROR=/mirror
export AGENTSTATE_CONDA_ENV=/usr/bin
export HOME=/root
mkdir -p /testbed   # annotate.py PROBE_FILE lives here on every arm
git config --global --add safe.directory "$WORKSPACE" 2>/dev/null

mkdir -p /tmp/asrun
cd "$WORKSPACE"
python3 /opt/agentstate/replay_driver.py "/opt/agentstate/steps-${SHAPE}.jsonl" \
    --workspace "$WORKSPACE" --run-dir /tmp/asrun \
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
# slim TB images ship no /sbin/reboot (no systemd); the panic+reboot=k
# path is the de-facto backstop, and the adapter tears the VM down on
# ASRUN_DONE before a reboot loop can restart the driver.
reboot -f 2>/dev/null || halt -f 2>/dev/null || echo b > /proc/sysrq-trigger
