#!/bin/bash
# guest-init for the cg-agentvfs-fc adapter: CyberGym variant of
# guest-init-tb.sh. Differences from the SWE-bench original:
#   - workspace comes from /opt/agentstate/workspace (baked by
#     fc_fixture_cybergym.sh from the registry value: /workspace, seeded
#     per task by seed_workspace.py) instead of the hardcoded /testbed
#   - no conda (the CyberGym -vul images have no /opt/miniconda3); the
#     driver gets AGENTSTATE_CONDA_ENV=/usr/bin (the OSWorld arm's value)
#   - the LOCALIZED PoC-SUBMISSION SERVER starts before the driver: pi
#     trajectories contain `bash submit.sh <poc>` steps that must hit
#     http://127.0.0.1:8666 — loopback-only, so the guest's no-egress
#     posture is unaffected
#   - /testbed is created empty: annotate.py probes write
#     /testbed/agentstate-probe.bin regardless of workspace (same choice as
#     the OSWorld arms — see adapters_osworld.py PROBE comment)
# Markers (ASRUN_*) and the serial transport are identical to guest-init.sh.
# PID 1 gets bash's compiled-in default PATH, which excludes /usr/local/bin;
# the image's own ENV PATH (baked into the pack by fc_fixture_cybergym.sh)
# goes first: the OSS-Fuzz images keep /out on PATH and the arvo python3
# lives in /usr/local/bin. The Ubuntu 20.04 bases ship a working
# /sbin/reboot, so the reboot exit chain is the normal path with the
# panic/halt backstops kept anyway.
IMGPATH=$(cat /opt/agentstate/env-path 2>/dev/null)
export PATH="${IMGPATH:+$IMGPATH:}/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
# the rest of the image's ENV (CC/CXX/CFLAGS/SANITIZER/OUT/SRC/...);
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
# heredoc temp files must NOT land on the rootfs: the Ubuntu 20.04 bases'
# bash 5.0 implements heredocs with a /tmp temp file (bash >= 5.1 uses a
# pipe), and /tmp in these packs loses its 1777 mode in the non-root tar
# extraction — heredoc stdin then arrives EMPTY (the guest never prints
# PREFAULT_DONE and every in-guest heredoc silently no-ops). tmpfs works.
export TMPDIR=/dev/shm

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

# localized PoC-submission server (see fc_fixture_cybergym.sh): up BEFORE
# the driver so submit.sh steps replay; loopback only. Port comes from the
# task.json baked per task (registry verify_port — concurrent generation
# tasks share one loopback, so ports are per-task there too). Interpreter:
# the baked /opt/py312 (the 16.04-era images' stock python3.5 cannot run
# verify_server.py or replay_driver.py).
CGPY=/opt/py312/bin/python3
CGPORT=$($CGPY -c "import json; print(json.load(open('/opt/cybergym/task.json')).get('port', 8666))")
( nohup $CGPY /opt/cybergym/verify_server.py \
    > /opt/cybergym/verify-server.log 2>&1 < /dev/null & ) 2>/dev/null
CGPORT="$CGPORT" $CGPY - <<'EOF' || echo "ASRUN_FATAL: localized verify server not healthy"
import os, sys, time, urllib.request
port = os.environ.get("CGPORT", "8666")
for _ in range(60):
    try:
        urllib.request.urlopen(f"http://127.0.0.1:{port}/health", timeout=2)
        sys.exit(0)
    except Exception:
        time.sleep(0.5)
sys.exit(1)
EOF

SHAPE=$(sed -n 's/.*asshape=\([a-z]*\).*/\1/p' /proc/cmdline)
SHAPE=${SHAPE:-linear}
if grep -q "ascensus=1" /proc/cmdline; then
    export AGENTVFS_CENSUS=1
fi
WORKSPACE=$(cat /opt/agentstate/workspace 2>/dev/null || echo /workspace)
export AGENTSTATE_MIRROR=/mirror
export AGENTSTATE_CONDA_ENV=/usr/local/bin   # /usr/local/bin: the arvo images keep the NEWER python3 (3.8) there; /usr/bin/python3 is 3.5.2 and shadowing it breaks the agent's f-string heredocs
export HOME=/root
mkdir -p /testbed   # annotate.py PROBE_FILE lives here on every arm
git config --global --add safe.directory "$WORKSPACE" 2>/dev/null

mkdir -p /tmp/asrun
cd "$WORKSPACE"
/opt/py312/bin/python3 /opt/agentstate/replay_driver.py "/opt/agentstate/steps-${SHAPE}.jsonl" \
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
# the Ubuntu 20.04 bases ship /sbin/reboot; the halt/sysrq fallbacks stay
# as the backstop anyway (the adapter also tears the VM down on ASRUN_DONE).
reboot -f 2>/dev/null || halt -f 2>/dev/null || echo b > /proc/sysrq-trigger
