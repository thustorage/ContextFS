#!/usr/bin/env python3
"""trace_watcher: sidecar that runs the fs/exec tracer inside harbor's
terminal-bench task containers during generation.

Harbor bind-mounts the trial's agent dir into the task container at
/logs/agent (that is how pi sessions reach the host), so the tracer writes
its events there (OSW_TRACE_DIR=/logs/agent/trace) — they land on the host
live, and container teardown between agent/verifier phases loses nothing
(the tracer flushes aggregates every second).

Per compose `main` container the watcher: copies osw_trace.py in and starts
it detached, once (pgrep-guarded, so a watcher restart is safe). The run ends
when no main containers remain after having seen some. Trace status lands in
<jobs>/<job>/trace-watcher.json.

Requires cap_add SYS_ADMIN on main (the host-network.yaml overlay carries it).
Stdlib only.

Usage:
  trace_watcher.py --jobs-dir /mnt/disk/tmp/tbgen/jobs --job tb40-v2-traced
  trace_watcher.py --once   # single pass (test)
"""
import argparse
import json
import subprocess
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
TRACER = HERE.parent / "osworld-gen" / "guest" / "osw_trace.py"
TRACE_DIR = "/logs/agent/trace"  # host: <trial>/agent/trace (bind-mounted)

TRACER_PY = (
    "PY=python3; [ -x /opt/py312/bin/python3 ] && PY=/opt/py312/bin/python3; "
    "exec $PY /opt/osw_trace.py"
)


def log(msg):
    print(f"[trace_watcher {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def main_containers():
    r = subprocess.run(
        ["docker", "ps", "--format", "{{.Names}}",
         "--filter", "label=com.docker.compose.service=main"],
        capture_output=True, text=True)
    # verifier-phase containers share the trial's /logs/agent mount — tracing
    # them would pollute the agent-phase trace with verifier effects
    return sorted(n for n in r.stdout.split() if "__verifier__" not in n)


def tracer_running(cname):
    return subprocess.run(
        ["docker", "exec", cname, "pgrep", "-f", "osw_trace.py"],
        check=False, capture_output=True).returncode == 0


def start_tracer(cname):
    subprocess.run(["docker", "cp", str(TRACER), f"{cname}:/opt/osw_trace.py"],
                   check=True, capture_output=True)
    if tracer_running(cname):
        return False  # a previous watcher already started it
    subprocess.run(
        ["docker", "exec", "-d", "-e", f"OSW_TRACE_DIR={TRACE_DIR}", cname,
         "sh", "-c",
         f"{TRACER_PY} run --include /app --include /root --include /home "
         f"--include /usr/local --include /opt --include /etc "
         f"--exclude {TRACE_DIR} --shadow-max-bytes {16 << 20} "
         f"--shadow-budget-bytes {4 << 30}"],
        check=True, capture_output=True)
    subprocess.run(["docker", "exec", cname, "sh", "-c",
                    f"{TRACER_PY} mark agent_start"],
                   check=False, capture_output=True)
    return True


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--jobs-dir", required=True)
    ap.add_argument("--job", required=True)
    ap.add_argument("--poll", type=float, default=3.0)
    ap.add_argument("--once", action="store_true")
    args = ap.parse_args()
    status_path = Path(args.jobs_dir) / args.job / "trace-watcher.json"

    state = {}  # container name -> {"tracer": "started"|"already-running"|"failed"}
    log(f"watching job {args.job} under {args.jobs_dir}")
    while True:
        containers = main_containers()
        for name in containers:
            if name in state and state[name].get("tracer") != "failed":
                continue
            try:
                started = start_tracer(name)
                state[name] = {"tracer": "started" if started else "already-running"}
                log(f"{name}: tracer {'started' if started else 'already running'}")
            except subprocess.CalledProcessError as e:
                state[name] = {"tracer": "failed", "error": str(e)[:200]}
                log(f"{name}: tracer start FAILED: {e}")
        try:
            status_path.parent.mkdir(parents=True, exist_ok=True)
            status_path.write_text(json.dumps(state, indent=1) + "\n")
        except OSError:
            pass
        if args.once:
            return
        if not containers and state:
            log("no main containers left; exiting")
            return
        time.sleep(args.poll)


if __name__ == "__main__":
    main()
