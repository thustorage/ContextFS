#!/bin/bash
# guest-init for the ab-agentvfs-fc adapter: AutomationBench variant of
# guest-init-toolathlon.sh. Differences from the Toolathlon one:
#   - heap-state workload: /workspace stays EMPTY (the episode world is
#     the ab_playback process heap, not the fs); the task def + helper are
#     baked under /opt/agentstate/{ab-tasks,ab_playback.py}
#   - AGENTSTATE_AB_TASK names the episode (from /opt/agentstate/ab-task)
#     and AGENTSTATE_AB_PYTHON the fixture venv interpreter (automationbench
#     needs py3.13 + pydantic + verifiers; the driver itself stays stdlib
#     system python)
#   - no conda; AGENTSTATE_CONDA_ENV=/usr/bin (same as every non-SWE arm)
#   - /testbed is created empty: annotate.py probes write
#     /testbed/agentstate-probe.bin regardless of workspace
# Markers (ASRUN_*) and the serial transport are identical to guest-init.sh.
# PID 1 gets bash's compiled-in default PATH, which excludes /usr/local/bin;
# the image's own ENV PATH (baked into the pack by
# fc_fixture_automationbench.sh) goes first so the venv bin resolves.
# python:3.13-slim has no /sbin/reboot — the halt/sysrq fallback chain at
# the bottom is the normal exit path here.
IMGPATH=$(cat /opt/agentstate/env-path 2>/dev/null)
export PATH="${IMGPATH:+$IMGPATH:}/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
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
WORKSPACE=$(cat /opt/agentstate/workspace 2>/dev/null || echo /workspace)
export AGENTSTATE_MIRROR=/mirror
export AGENTSTATE_CONDA_ENV=/usr/bin
export HOME=/root
# the heap-state family's plumbing: episode id + task-def dir + the venv
# interpreter for the ab_playback helper (fail loudly if the bake missed)
AB_TASK=$(cat /opt/agentstate/ab-task 2>/dev/null) \
  || echo "ASRUN_FATAL: /opt/agentstate/ab-task missing (fixture bake error)"
AB_PYTHON=$(cat /opt/agentstate/ab-python 2>/dev/null \
  || echo /opt/automationbench/.venv/bin/python)
[ -n "$AB_TASK" ] || echo "ASRUN_FATAL: empty ab-task"
[ -f "/opt/agentstate/ab-tasks/${AB_TASK}.json" ] \
  || echo "ASRUN_FATAL: task def /opt/agentstate/ab-tasks/${AB_TASK}.json missing"
[ -x "$AB_PYTHON" ] || echo "ASRUN_WARN: AB python $AB_PYTHON not executable"
export AGENTSTATE_AB_TASK="$AB_TASK"
export AGENTSTATE_AB_TASKS_DIR=/opt/agentstate/ab-tasks
export AGENTSTATE_AB_HELPER=/opt/agentstate/ab_playback.py
export AGENTSTATE_AB_PYTHON="$AB_PYTHON"

mkdir -p /testbed /workspace   # probe dir + registry workspace (both empty)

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
echo ASRUN_TOOLLOG_BEGIN
cat /tmp/asrun/tool.log 2>/dev/null
echo ASRUN_TOOLLOG_END
echo ASRUN_DONE rc=$RC
sync
# slim image: no /sbin/reboot — halt/sysrq are the exit chain (the adapter
# also tears the VM down on ASRUN_DONE).
reboot -f 2>/dev/null || halt -f 2>/dev/null || echo b > /proc/sysrq-trigger
