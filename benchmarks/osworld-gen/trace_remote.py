#!/usr/bin/env python3
"""trace_remote: host-side control of the in-guest osw_trace daemon.

Drives the OSWorld guest through the OSWorld-V2 PythonController HTTP channel
(run_bash_script / get_file); no ssh, no extra guest access needed.
"""
import base64
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
GUEST_DIR = HERE / "guest"

TARBALL = "/tmp/oswtrace.tar.gz"


def _sudo(script, password):
    if password:
        return f"echo {password!r} | sudo -S bash -c {script!r}"
    return f"sudo -n bash -c {script!r}"


def _run(controller, script, timeout=120, retries=3):
    last = None
    for attempt in range(retries):
        res = controller.run_bash_script(script, timeout=timeout)
        if res is None:
            raise RuntimeError("guest run_bash_script returned None")
        status = res.get("status")
        if status in (None, "success", 0, "0"):
            return res
        last = res
        transient = (res.get("returncode") in (143, -1, None)
                     or "Terminated" in str(res.get("output", "")))
        if not transient or attempt == retries - 1:
            break
        time.sleep(5 * (attempt + 1))
    raise RuntimeError(f"guest command failed: {last}")


def wait_ready(controller, timeout_s=180):
    """Poll until the guest agent channel answers commands."""
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        try:
            res = controller.run_bash_script("echo osw_ready", timeout=10)
            if res and "osw_ready" in str(res.get("output", "")):
                return
        except Exception:
            pass
        time.sleep(3)
    raise RuntimeError("guest did not become ready")


def install_tracer(controller, password="", include=None, exclude=None,
                   shadow_max_bytes=None, record_reads=True,
                   shadow_budget_bytes=None):
    """Upload guest/ into the VM and (re)run install.sh. Always re-installs:
    cheap (~2s) and guarantees the guest runs the current tracer code even if
    the VM was not reverted to the snapshot between tasks."""
    args = []
    for p in include or []:
        args += ["--include", p]
    for p in exclude or []:
        args += ["--exclude", p]
    if shadow_max_bytes:
        args += ["--shadow-max-bytes", str(shadow_max_bytes)]
    if shadow_budget_bytes:
        args += ["--shadow-budget-bytes", str(shadow_budget_bytes)]
    if not record_reads:
        args += ["--no-reads"]
    argstr = " ".join(f"'{a}'" for a in args)

    _run(controller, _sudo("systemctl stop osw-trace.service 2>/dev/null || "
                           "pkill -f '[o]sw_trace.py' || true", password))
    for f in ("osw_trace.py", "install.sh"):
        blob = base64.b64encode((GUEST_DIR / f).read_bytes()).decode()
        _run(controller,
             f"echo {blob} | base64 -d > /tmp/{f} && chmod +x /tmp/{f}")
    _run(controller, _sudo(f"/tmp/install.sh {argstr}", password), timeout=180)
    return True


def start_trace(controller, password=""):
    _run(controller, _sudo(
        "systemctl start osw-trace.service 2>/dev/null || "
        "(nohup /usr/bin/python3 /usr/local/sbin/osw_trace.py run "
        ">/var/log/oswtrace/daemon.log 2>&1 &)", password))
    time.sleep(1)


def stop_trace(controller, password=""):
    _run(controller, _sudo(
        "systemctl stop osw-trace.service 2>/dev/null || "
        "pkill -f '[o]sw_trace.py' || true", password))
    time.sleep(1)


def mark(controller, label):
    """Append a phase mark. Returns (host_ts,) — pair with the guest-ts mark
    event to compute the clock offset in the converter."""
    host_ts = time.time()
    _run(controller, f"/usr/local/sbin/osw_trace.py mark {label!r}")
    return host_ts


def clear_trace(controller, password=""):
    _run(controller, _sudo(
        "rm -rf /var/log/oswtrace && mkdir -p /var/log/oswtrace/shadow && "
        "chmod 0777 /var/log/oswtrace /var/log/oswtrace/shadow",
        password))


def fetch_trace(controller, dest_dir, password=""):
    """Pull /var/log/oswtrace out of the guest into dest_dir/trace/.

    events.jsonl is fetched directly (small, critical). The shadow store can
    be GBs after package installs, so it is tarred WITHOUT gzip (gzip CPU was
    killing the guest agent) and fetched separately; shadow failure degrades
    write steps to content_ref=null instead of losing the whole trajectory.
    """
    dest_dir = Path(dest_dir)
    trace_dir = dest_dir / "trace"
    trace_dir.mkdir(parents=True, exist_ok=True)
    _run(controller, _sudo("chmod -R a+r /var/log/oswtrace", password))

    data = controller.get_file("/var/log/oswtrace/events.jsonl")
    if data is None:
        raise RuntimeError("failed to download events.jsonl from guest")
    (trace_dir / "events.jsonl").write_bytes(data)

    try:
        _run(controller, _sudo(
            "tar cf /tmp/oswtrace-shadow.tar -C /var/log/oswtrace shadow && "
            "chmod 644 /tmp/oswtrace-shadow.tar", password), timeout=1800)
        blob = controller.get_file("/tmp/oswtrace-shadow.tar")
        if blob is None:
            raise RuntimeError("shadow tarball download returned None")
        (dest_dir / "oswtrace-shadow.tar").write_bytes(blob)
    except Exception as e:
        print(f"[trace_remote] WARNING: shadow fetch failed: {e}")
    return trace_dir
