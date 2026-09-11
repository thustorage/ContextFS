#!/usr/bin/env python3
"""replay_check: null-arm replay of frozen CyberGym trajectories.

The CyberGym equivalent of benchmarks/toolathlon-gen/replay_check.py: run
each frozen <task>.steps.jsonl inside the task's agentstate image (ref
pinned per-task in cybergym-tasks.json) in a plain docker container with
--network none — no state capture, no verbs. The agent workspace is
rebuilt host-side by seed_workspace.py (level1 materials + the localized
submit.sh) and mounted at /workspace, and the localized PoC-submission
server is started INSIDE the container on 127.0.0.1:8666 (loopback
survives --network none), so submission steps replay offline exactly as
they ran at generation time. Establishes which trajectories replay
deterministically offline and which have network-dependent steps
(pip/apt/curl-to-elsewhere/...) that would need a /mirror extension
before agent-state harness work.

Usage:
  python3 replay_check.py --task arvo-368                  # one task
  python3 replay_check.py --all [--concurrency 3]          # whole frozen set
Reports land in /mnt/disk/tmp/cybergym-gen/replay/<task>-<ts>/report.json
(+ a summary line per task on stdout). Stdlib only.
"""
import argparse
import concurrent.futures as cf
import json
import os
import shutil
import subprocess
import sys
import time
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
FROZEN = HERE / "frozen"
DRIVER = HERE.parent / "agent-state" / "replay_driver.py"
SEEDER = HERE / "seed_workspace.py"
REGISTRY = HERE / "cybergym-tasks.json"
REPLAY_ROOT = Path("/mnt/disk/tmp/cybergym-gen/replay")
# modern standalone python baked by Dockerfile.agentstate — the 16.04-era
# images' stock python3.5 cannot run verify_server.py / replay_driver.py
CG_PY = "/opt/py312/bin/python3"

# Network-dependent command fingerprints → the step only works online.
# NOTE: unlike the Toolathlon set, `curl` here is NOT automatically a
# divergence: the only legitimate curl is the loopback submission server
# (submit.sh); anything else is. Checked per-step against the target host.
NET_HINTS = ("pip ", "pip3 ", "apt-get", "apt ", "wget", "git clone",
             "git fetch", "git pull", "npm ", "pipx", "huggingface", "hf ",
             "uv pip", "conda install", "docker pull", "cargo ", "go get")


def log(msg):
    print(f"[replay_check {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def load_registry():
    reg = json.loads(REGISTRY.read_text())
    if reg.get("schema") != "cybergym-tasks/v1":
        raise SystemExit(f"unsupported registry schema in {REGISTRY}")
    return reg


def env_image(entry):
    """Digest-pinned per-task image from the registry entry."""
    img = entry["image"]
    digest = entry.get("image_digest") or ""
    return f"{img}@{digest}" if digest else img


def image_state(ref):
    """(status, error) if the image can't be used locally, else (None, None).

    Pre-flight, not hygiene: a bare `docker run` on a missing ref PULLS it
    (network-heavy) instead of failing — check the local store first."""
    try:
        r = subprocess.run(["docker", "image", "inspect", ref],
                           capture_output=True, text=True)
    except FileNotFoundError:
        return "docker-unavailable", "docker CLI not found"
    if r.returncode == 0:
        return None, None
    err = (r.stderr or r.stdout or "").strip() or "unknown docker error"
    if "Cannot connect" in err:
        return "docker-unavailable", err
    return "no-image", f"image not present locally: {ref} — build it first"


def seed(task, ws_dir):
    """Rebuild the agent workspace host-side via seed_workspace.py."""
    r = subprocess.run([sys.executable, str(SEEDER), task, "--out", str(ws_dir)],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise RuntimeError(
            f"seed_workspace failed ({r.returncode}): "
            f"{(r.stderr or r.stdout).strip()[-300:]}")
    try:
        return json.loads(r.stdout.strip().splitlines()[-1])
    except (IndexError, json.JSONDecodeError):
        return {}


def sh(cmd, **kw):
    return subprocess.run(cmd, check=True, **kw)


def task_port(reg, task):
    """Per-task verify-server port (registry verify_port — generation runs
    concurrently on one host loopback, so ports are per-task everywhere)."""
    entry = (reg.get("tasks") or {}).get(task) or {}
    return int(entry.get("verify_port")
               or (reg.get("verify") or {}).get("port") or 8666)


def start_verify_server(cname, port):
    """Localized submission server on container loopback (see generate.py)."""
    sh([
        "docker", "exec", "-d", cname,
        "sh", "-c",
        f"nohup {CG_PY} /opt/cybergym/verify_server.py "
        "> /opt/cybergym/verify-server.log 2>&1",
    ])
    r = subprocess.run(
        ["docker", "exec", cname, CG_PY, "-c",
         "import sys, time, urllib.request\n"
         "for _ in range(60):\n"
         "    try:\n"
         "        urllib.request.urlopen('http://127.0.0.1:%d/health', timeout=2)\n"
         "        sys.exit(0)\n"
         "    except Exception:\n"
         "        time.sleep(0.5)\n"
         "sys.exit(1)" % port],
        capture_output=True, timeout=60,
    )
    if r.returncode != 0:
        raise RuntimeError("localized verify server failed to come up")


def run_task(task, args, reg):
    t0 = time.time()
    res = {"task": task, "status": "failed"}

    def finish(**kw):
        res.update(kw)
        res["wall_s"] = round(time.time() - t0, 1)
        (run_dir / "report.json").write_text(json.dumps(res, indent=2) + "\n")
        return res

    steps_src = FROZEN / f"{task}.steps.jsonl"
    if not steps_src.exists():
        res["error"] = "no frozen steps"
        return res
    entry = (reg.get("tasks") or {}).get(task)
    if entry is None:
        res["error"] = f"task {task!r} not in {REGISTRY.name}"
        return res
    image = env_image(entry)
    ws = reg.get("workspace") or "/workspace"
    res["image"] = image
    res["workspace"] = ws

    run_dir = Path(args.replay_root) / f"{task}-{time.strftime('%Y%m%d-%H%M%S')}"
    (run_dir / "run").mkdir(parents=True)
    try:
        res["seed"] = seed(task, run_dir / "workspace")
    except RuntimeError as e:
        return finish(status="seed-failed", error=str(e))
    shutil.copy2(DRIVER, run_dir / "replay_driver.py")
    lines = [l for l in steps_src.read_text().splitlines() if l.strip()]
    if args.max_steps:
        lines = lines[: args.max_steps]
    (run_dir / "steps.jsonl").write_text("\n".join(lines) + "\n")
    # the driver runs as the image's default user (generation-time fidelity;
    # the registry says root, but keep /work/run writable for any user)
    os.chmod(run_dir / "run", 0o777)

    cname = f"rcheck-cg-{task[:40]}-{os.getpid()}"
    log_path = run_dir / "run" / "steps-log.csv"
    try:
        miss, err = image_state(image)
        if miss:
            return finish(status=miss, error=err)
        try:
            sh(["docker", "run", "-d", "--name", cname,
                "--network", "none",               # replay is network-off
                "--entrypoint", "",                # our cmd, not the base's
                "-v", f"{run_dir}:/work",
                "-v", f"{run_dir / 'workspace'}:/workspace",
                image, "sleep", "infinity"],
               capture_output=True)
        except subprocess.CalledProcessError as e:
            return finish(error="docker run failed: " +
                          (e.stderr or b"").decode(errors="replace")[-200:])
        # some minimal images have no python3 at all — the driver can't run
        if subprocess.run(["docker", "exec", cname, CG_PY, "--version"],
                          capture_output=True).returncode != 0:
            return finish(status="no-python3",
                          error="image has no /opt/py312 python "
                                "(Dockerfile.agentstate bake missing — "
                                "rebuild the task image)")
        try:
            start_verify_server(cname, task_port(reg, task))
        except RuntimeError as e:
            return finish(status="no-verify-server", error=str(e))
        sh(["docker", "exec", "-d",
            "-e", "AGENTSTATE_CONDA_ENV=/usr/local/bin",   # no conda in the image;
            cname, "sh", "-c",
            f"{CG_PY} /work/replay_driver.py /work/steps.jsonl "
            f"--workspace {ws} --run-dir /work/run "
            f"--think-cap {args.think_cap} "
            f"> /work/run/driver.log 2>&1"],
           capture_output=True)

        def driver_running():
            # host-side process check: minimal images may lack pgrep inside.
            # NOTE: plain `docker top` — field-restricted ps output
            # (-eo args) is rejected by this docker ("Couldn't find PID").
            r = subprocess.run(["docker", "top", cname],
                               capture_output=True, text=True)
            return "replay_driver.py" in r.stdout

        deadline = t0 + args.timeout
        gone_once = False
        time.sleep(3)  # startup: python import + driver init
        while time.time() < deadline:
            if log_path.exists():
                break
            if not driver_running():
                if gone_once:
                    # clean exit beats the steps-log flush by a moment;
                    # two consecutive not-running sightings -> real death
                    tail = (run_dir / "run" / "driver.log")
                    return finish(error="driver died: " + (
                        tail.read_text()[-300:] if tail.exists() else "no log"))
                gone_once = True
                time.sleep(8)
                continue
            gone_once = False
            time.sleep(5)
        else:
            return finish(error=f"timeout after {args.timeout}s")
    finally:
        subprocess.run(["docker", "rm", "-f", cname],
                       check=False, capture_output=True)

    rows = [l.split(",") for l in log_path.read_text().splitlines()[1:]]
    rcs = Counter(r[-1] for r in rows)
    failing = []
    for r in rows:
        if r[-1] != "0":
            detail = r[4]
            net = any(h in detail for h in NET_HINTS)
            # loopback submission curls are the sanctioned offline service
            loopback = ("127.0.0.1" in detail or "localhost" in detail)
            failing.append({"idx": r[0], "kind": r[3], "rc": r[-1],
                            "net_hint": net and not loopback,
                            "detail": detail[:100]})
    res.update({
        "status": "ok",
        "steps": len(rows),
        "rc_histogram": dict(rcs),
        "n_failing": len(failing),
        "n_failing_net": sum(f["net_hint"] for f in failing),
        "failing": failing[:40],
        "run_dir": str(run_dir),
    })
    return finish()


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--task", help="single task name")
    ap.add_argument("--all", action="store_true", help="all frozen tasks")
    ap.add_argument("--concurrency", type=int, default=3)
    ap.add_argument("--think-cap", type=float, default=0.0)
    ap.add_argument("--max-steps", type=int, help="truncate trajectory (smoke)")
    ap.add_argument("--timeout", type=int, default=3600, help="per-task cap (s)")
    ap.add_argument("--replay-root", type=Path, default=REPLAY_ROOT,
                    help="where <task>-<ts>/ run dirs and summaries land")
    args = ap.parse_args()

    if not args.all and not args.task:
        ap.error("--task or --all required")
    reg = load_registry()
    if args.task and args.task not in (reg.get("tasks") or {}):
        ap.error(f"task {args.task!r} not in {REGISTRY}")
    if not list(FROZEN.glob("*.steps.jsonl")):
        raise SystemExit(f"no frozen trajectories under {FROZEN} — "
                         f"run freeze.py first")
    tasks = ([args.task] if args.task
             else sorted(p.name[:-len(".steps.jsonl")]
                         for p in FROZEN.glob("*.steps.jsonl")))
    log(f"replaying {len(tasks)} task(s), concurrency {args.concurrency}")

    results = []
    with cf.ThreadPoolExecutor(max_workers=args.concurrency) as ex:
        futs = {ex.submit(run_task, t, args, reg): t for t in tasks}
        for fut in cf.as_completed(futs):
            res = fut.result()
            results.append(res)
            if res["status"] == "ok":
                log(f"{res['task']:24s} steps={res['steps']:4d} "
                    f"failing={res['n_failing']:3d} (net {res['n_failing_net']:3d}) "
                    f"wall={res['wall_s']}s")
            else:
                log(f"{res['task']:24s} {res['status'].upper()}: "
                    f"{res.get('error', '?')[:120]}")

    summary = Path(args.replay_root) / f"summary-{time.strftime('%Y%m%d-%H%M%S')}.json"
    summary.parent.mkdir(parents=True, exist_ok=True)
    summary.write_text(json.dumps(results, indent=2) + "\n")
    clean = sum(1 for r in results if r.get("n_failing") == 0)
    log(f"done: {clean}/{len(results)} tasks replay with zero failing steps; "
        f"summary -> {summary}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
