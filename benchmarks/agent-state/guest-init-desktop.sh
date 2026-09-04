#!/bin/bash
# guest-init-desktop for the agentvfs-FC OSWorld arm: same serial/verb
# contract as guest-init.sh (ASRUN_BOOT / PREFAULT_DONE / ASRUN_DONE, driver
# on /dev/ttyS0), but first brings up a headless desktop session:
#   dbus (system) -> Xvfb :0 1920x1080 (auth off) -> openbox as uid 1000
# The recorded trajectories assume 1920x1080 (osworld-gen meta). GUI steps
# replay via pyautogui/XTEST against Xvfb; divergence is measured with
# GUI-VERIFY lines when the adapter passes --gui-verify-dir.
#
# Task + shape come from the kernel cmdline: astask=001 asshape=linear
# (steps baked at /opt/agentstate/tasks/steps-<task>-<shape>.jsonl by
# fc_fixture_osworld.sh).
echo ASRUN_BOOT
mount -t proc proc /proc 2>/dev/null
mount -t sysfs sysfs /sys 2>/dev/null
[ -c /dev/null ] || echo "ASRUN_FATAL: /dev/null is not a char device (store-served /dev)"
mkdir -p /dev/shm
mount -t tmpfs tmpfs /dev/shm || echo "ASRUN_FATAL: tmpfs /dev/shm mount failed"
mkdir -p /tmp /var/tmp /run/dbus
chmod 1777 /tmp /var/tmp

# smaller prefault than the CLI arms: the desktop session (Xvfb + apps)
# already faults in hundreds of MiB; keep NPT-warmth without OOM risk under
# the 4 GiB envelope. asprefault=0 on the cmdline skips entirely.
if ! grep -q "asprefault=0" /proc/cmdline; then
python3 - <<'EOF' || echo "ASRUN_WARN: RAM pre-fault failed (continuing)"
b = bytearray(1536*1024*1024)
for o in range(0, len(b), 4096):
    b[o] = 1
del b
print("PREFAULT_DONE")
EOF
fi

TASK=$(sed -n 's/.*astask=\([0-9a-zA-Z_-]*\).*/\1/p' /proc/cmdline)
SHAPE=$(sed -n 's/.*asshape=\([a-z]*\).*/\1/p' /proc/cmdline)
TASK=${TASK:-001}
SHAPE=${SHAPE:-linear}
if grep -q "ascensus=1" /proc/cmdline; then
    export AGENTVFS_CENSUS=1
fi
export AGENTSTATE_CONDA_ENV=/usr/bin
export HOME=/root

# --- desktop session --------------------------------------------------------
dbus-daemon --system --fork 2>/dev/null || echo "ASRUN_WARN: dbus failed"
Xvfb :0 -ac -screen 0 1920x1080x24 -nolisten tcp &
for i in $(seq 1 50); do
    [ -S /tmp/.X11-unix/X0 ] && break
    sleep 0.2
done
[ -S /tmp/.X11-unix/X0 ] || echo "ASRUN_FATAL: Xvfb :0 not up"
# WM as the desktop user (uid 1000; the flattened tree's files are uid 1000)
su -s /bin/bash user -c 'DISPLAY=:0 HOME=/home/user openbox >/tmp/openbox.log 2>&1 &'
sleep 1

mkdir -p /tmp/asrun
cd /home/user
DISPLAY=:0 python3 /opt/agentstate/replay_driver.py \
    "/opt/agentstate/tasks/steps-${TASK}-${SHAPE}.jsonl" \
    --workspace /home/user --run-dir /tmp/asrun \
    --transport serial --think-cap 0 --gui-mode exec < /dev/ttyS0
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
