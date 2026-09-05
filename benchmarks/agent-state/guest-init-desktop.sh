#!/bin/bash
# guest-init-desktop for the agentvfs-FC OSWorld arm: same serial/verb
# contract as guest-init.sh (ASRUN_BOOT / PREFAULT_DONE / ASRUN_DONE, driver
# on /dev/ttyS0), but first brings up a headless desktop session:
#   dbus (system) -> Xvfb :0 1920x1080 (auth off) -> openbox as uid 1000
#
# GOTCHA (bisected 2026-09-04, 999-cell): the tree's util-linux 2.37 mount(1)
# and shadow su(1) fail EPERM/"must be superuser" even as PID 1 root with
# full caps, while the raw mount(2) syscall works fine. ALL mounts and the
# uid drop below therefore go through python ctypes/direct syscalls, never
# util-linux mount or su.
echo ASRUN_BOOT

# --- mounts via raw mount(2) (see GOTCHA above) ------------------------------
python3 - <<'EOF'
import ctypes, ctypes.util
libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
def mount(src, tgt, fstype):
    if libc.mount(src.encode(), tgt.encode(), fstype.encode(), 0, None) != 0:
        e = ctypes.get_errno()
        print(f"ASRUN_FATAL: mount {fstype} on {tgt}: errno={e}")
import os
os.makedirs("/dev/shm", exist_ok=True)
os.makedirs("/run/dbus", exist_ok=True)
mount("proc", "/proc", "proc")
mount("sysfs", "/sys", "sysfs")
mount("tmpfs", "/dev/shm", "tmpfs")
EOF
cat /proc/cmdline
[ -c /dev/null ] || echo "ASRUN_FATAL: /dev/null is not a char device (store-served /dev)"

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

# per-task post-setup state (see capture_setup_state.py): the guest is
# offline, so what the task's real setup downloaded/installed at generation
# time (023: ~/miniconda3 + ~/ROBOX) is restored from a pack tarball.
# tar is pure userspace (not the broken mount/su — see GOTCHA) and runs
# while we are still root, BEFORE the desktop session starts.
if [ -f "/opt/agentstate/setup/${TASK}.tar.gz" ]; then
    echo "ASRUN_SETUP extracting ${TASK} setup state"
    tar -xzf "/opt/agentstate/setup/${TASK}.tar.gz" -C / \
        --numeric-owner --sparse \
        || echo "ASRUN_WARN: setup-state extract failed"
fi
export AGENTSTATE_CONDA_ENV=/usr/bin
# generation ran as the desktop user — exec steps use ~/ROBOX-style paths
# that must expand to /home/user, not /root (023 linear lesson: 84/84
# executed but tilde-execs all rc 1 under HOME=/root)
export HOME=/home/user
# pyautogui lives in the osworld-server venv site-packages (py3.10 ==
# the tree's system python3): put it on PYTHONPATH so the driver's plain
# python3 gui subprocesses import it; venv interpreter as fallback
export PYTHONPATH=/home/user/server/.venv/lib/python3.10/site-packages
export AGENTSTATE_GUI_PYTHON=/home/user/server/.venv/bin/python

# --- desktop session --------------------------------------------------------
dbus-daemon --system --fork 2>/dev/null || echo "ASRUN_WARN: dbus failed"
Xvfb :0 -ac -screen 0 1920x1080x24 -nolisten tcp &
for i in $(seq 1 50); do
    [ -S /tmp/.X11-unix/X0 ] && break
    sleep 0.2
done
[ -S /tmp/.X11-unix/X0 ] || echo "ASRUN_FATAL: Xvfb :0 not up"
# python-xlib insists on reading ~/.Xauthority even with Xvfb -ac — the
# driver runs with HOME=/home/user (generation ran as the desktop user;
# ~/ROBOX-style exec steps must expand the same), openbox as uid 1000
touch /root/.Xauthority /home/user/.Xauthority
# WM as the desktop user (uid 1000; the flattened tree's files are uid 1000) —
# via direct setgid/setuid (su is broken here, see GOTCHA)
python3 - <<'EOF' || echo "ASRUN_WARN: openbox launch failed"
import os, subprocess, time
def demote():
    os.setgid(1000)
    os.setuid(1000)
subprocess.Popen(["openbox"], env={"DISPLAY": ":0", "HOME": "/home/user"},
                 preexec_fn=demote, stdout=open("/tmp/openbox.log", "wb"),
                 stderr=subprocess.STDOUT)
time.sleep(1)
EOF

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
