#!/usr/bin/env python3
"""replay_check: null-arm replay of frozen terminal-bench trajectories.

The terminal-bench equivalent of benchmarks/osworld-gen/replay_check.py and
the agent-state harness's NullAdapter (benchmarks/agent-state/harness.py):
run each frozen <task>.steps.jsonl inside the task's own prebuilt image
(digest-pinned in the harbor task package's task.toml) in a plain docker
container with --network none — no state capture, no verbs. Establishes
which trajectories replay deterministically offline and which have
network-dependent steps (pip/apt/curl/...) that would need a /mirror
extension before agent-state harness work.

Usage:
  python3 replay_check.py --task data-anonymization          # one task
  python3 replay_check.py --all [--concurrency 4]            # whole frozen set
Reports land in /mnt/disk/tmp/tbgen/replay/<task>-<ts>/report.json (+ a
summary line per task on stdout). Stdlib only.
"""
import argparse
import concurrent.futures as cf
import json
import os
import shutil
import subprocess
import sys
import time
import tomllib
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
FROZEN = HERE / "frozen"
DRIVER = HERE.parent / "agent-state" / "replay_driver.py"
PKG_CACHE = Path("/mnt/disk/tmp/tbgen/harbor-cache/tasks/packages/terminal-bench")
JOBS = Path("/mnt/disk/tmp/tbgen/jobs")
REPLAY_ROOT = Path("/mnt/disk/tmp/tbgen/replay")

# Network-dependent command fingerprints → the step only works online.
NET_HINTS = ("pip ", "pip3 ", "apt-get", "apt ", "curl", "wget", "git clone",
             "git fetch", "git pull", "npm ", "pipx", "huggingface", "hf ",
             "uv pip", "conda install", "docker pull", "cargo ", "go get")


def log(msg):
    print(f"[replay_check {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def env_image(task):
    """Digest-pinned environment image from the cached harbor task package."""
    for pkg in sorted(PKG_CACHE.glob(f"{task}/*/task.toml")):
        d = tomllib.load(open(pkg, "rb"))
        img = (d.get("environment") or {}).get("docker_image")
        if img:
            return img
    return None


def session_cwd(task, job):
    """cwd the agent actually ran in, from the raw pi session header."""
    for s in sorted(JOBS.glob(f"{job}/{task}__*/agent/pi/sessions/*.jsonl")):
        try:
            with open(s) as f:
                cwd = json.loads(f.readline()).get("cwd")
            if cwd:
                return cwd
        except (json.JSONDecodeError, OSError):
            pass
    return None


def sh(cmd, **kw):
    return subprocess.run(cmd, check=True, **kw)


def run_task(task, args):
    t0 = time.time()
    res = {"task": task, "status": "failed"}
    steps_src = FROZEN / f"{task}.steps.jsonl"
    if not steps_src.exists():
        res["error"] = "no frozen steps"
        return res
    image = env_image(task)
    if not image:
        res["error"] = f"no task package under {PKG_CACHE}"
        return res
    ws = session_cwd(task, args.job) or "/"
    res["image"] = image.split("@")[0].rsplit(":", 1)[-1]
    res["workspace"] = ws

    run_dir = REPLAY_ROOT / f"{task}-{time.strftime('%Y%m%d-%H%M%S')}"
    (run_dir / "run").mkdir(parents=True)
    shutil.copy2(DRIVER, run_dir / "replay_driver.py")
    lines = [l for l in steps_src.read_text().splitlines() if l.strip()]
    if args.max_steps:
        lines = lines[: args.max_steps]
    (run_dir / "steps.jsonl").write_text("\n".join(lines) + "\n")
    # the driver runs as the image's default user (generation-time fidelity);
    # non-root images (e.g. USER nobody) must be able to write /work/run
    os.chmod(run_dir / "run", 0o777)

    cname = f"rcheck-{task[:40]}-{os.getpid()}"
    try:
        sh(["docker", "run", "-d", "--name", cname,
            "--network", "none",               # replay is network-off
            "-v", f"{run_dir}:/work",
            image, "sleep", "infinity"],
           capture_output=True)
        # some minimal TB images have no python3 at all — the driver can't run
        if subprocess.run(["docker", "exec", cname, "python3", "--version"],
                          capture_output=True).returncode != 0:
            res["status"] = "no-python3"
            res["error"] = "image has no python3 (replay_driver unrunnable)"
            return res
        sh(["docker", "exec", "-d",
            "-e", "AGENTSTATE_CONDA_ENV=/usr/bin",   # no conda in TB images
            cname, "sh", "-c",
            f"python3 /work/replay_driver.py /work/steps.jsonl "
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
        log_path = run_dir / "run" / "steps-log.csv"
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
                    res["error"] = "driver died: " + (
                        tail.read_text()[-300:] if tail.exists() else "no log")
                    return res
                gone_once = True
                time.sleep(8)
                continue
            gone_once = False
            time.sleep(5)
        else:
            res["error"] = f"timeout after {args.timeout}s"
            return res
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
            failing.append({"idx": r[0], "kind": r[3], "rc": r[-1],
                            "net_hint": net, "detail": detail[:100]})
    res.update({
        "status": "ok",
        "steps": len(rows),
        "rc_histogram": dict(rcs),
        "n_failing": len(failing),
        "n_failing_net": sum(f["net_hint"] for f in failing),
        "failing": failing[:40],
        "wall_s": round(time.time() - t0, 1),
        "run_dir": str(run_dir),
    })
    (run_dir / "report.json").write_text(json.dumps(res, indent=2) + "\n")
    return res


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--task", help="single task name")
    ap.add_argument("--all", action="store_true", help="all frozen tasks")
    ap.add_argument("--job", default="tb40-full", help="job dir for session cwd")
    ap.add_argument("--concurrency", type=int, default=4)
    ap.add_argument("--think-cap", type=float, default=0.0)
    ap.add_argument("--max-steps", type=int, help="truncate trajectory (smoke)")
    ap.add_argument("--timeout", type=int, default=3600, help="per-task cap (s)")
    args = ap.parse_args()

    if not args.all and not args.task:
        ap.error("--task or --all required")
    tasks = ([args.task] if args.task
             else sorted(p.name[:-len(".steps.jsonl")]
                         for p in FROZEN.glob("*.steps.jsonl")))
    log(f"replaying {len(tasks)} task(s), concurrency {args.concurrency}")

    results = []
    with cf.ThreadPoolExecutor(max_workers=args.concurrency) as ex:
        futs = {ex.submit(run_task, t, args): t for t in tasks}
        for fut in cf.as_completed(futs):
            res = fut.result()
            results.append(res)
            if res["status"] == "ok":
                log(f"{res['task']:40s} steps={res['steps']:4d} "
                    f"failing={res['n_failing']:3d} (net {res['n_failing_net']:3d}) "
                    f"wall={res['wall_s']}s")
            else:
                log(f"{res['task']:40s} FAILED: {res.get('error', '?')[:120]}")

    summary = REPLAY_ROOT / f"summary-{time.strftime('%Y%m%d-%H%M%S')}.json"
    summary.parent.mkdir(parents=True, exist_ok=True)
    summary.write_text(json.dumps(results, indent=2) + "\n")
    clean = sum(1 for r in results if r.get("n_failing") == 0)
    log(f"done: {clean}/{len(results)} tasks replay with zero failing steps; "
        f"summary -> {summary}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
