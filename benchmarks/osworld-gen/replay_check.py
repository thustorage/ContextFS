#!/usr/bin/env python3
"""replay_check: replay a frozen osworld-gen trajectory inside the OSWorld VM
(docker provider) with NO state capture — the null-arm validation that the
extended replay_driver (marker/gui/read/edit-unified_diff) actually drives a
real desktop to completion before any FC adapter work.

The driver is launched in-guest via nohup (not a blocking run_bash_script —
a long synchronous call is what wedged the guest agent during generation)
and polled via short commands. Verbs are absent from frozen trajectories, so
no atverb/go servicing is needed here.

Usage:
  python3 benchmarks/osworld-gen/replay_check.py \
      --config benchmarks/osworld-gen/gen-config.json --task 023
      [--think-cap 0] [--gui-mode exec|skip] [--max-steps N] [--verify]
"""
import argparse
import base64
import json
import os
import sys
import tarfile
import tempfile
import time
from pathlib import Path

import requests

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import generate  # noqa: E402  (config loading, task loading, env building)
import trace_remote  # noqa: E402

REPLAY_DRIVER = HERE.parent / "agent-state" / "replay_driver.py"
GUEST_DIR = "/tmp/oswreplay"


def log(msg):
    print(f"[replay_check {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def upload(controller, local_path, guest_path, timeout=(10, 600)):
    """Multipart upload via the osworld-server /setup/upload endpoint."""
    with open(local_path, "rb") as fp:
        r = requests.post(controller.http_server + "/setup/upload",
                          data={"file_path": guest_path},
                          files={"file_data": fp}, timeout=timeout)
    if r.status_code != 200:
        raise RuntimeError(f"upload {local_path} -> {guest_path}: "
                           f"{r.status_code} {r.text[:200]}")


def guest_bash(controller, script, timeout=60):
    res = controller.run_bash_script(script, timeout=timeout)
    if res is None:
        return ""
    return str(res.get("output", ""))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--config", required=True)
    ap.add_argument("--task", required=True)
    ap.add_argument("--think-cap", type=float, default=0.0)
    ap.add_argument("--gui-mode", choices=["exec", "skip"], default="exec")
    ap.add_argument("--max-steps", type=int, help="truncate the trajectory")
    ap.add_argument("--verify", action="store_true",
                    help="also upload recorded screenshots for GUI-VERIFY")
    ap.add_argument("--timeout", type=int, default=5400,
                    help="guest replay wall-clock cap (s)")
    args = ap.parse_args()

    cfg = generate.load_config(args.config)
    for k, v in (cfg.get("extra_env") or {}).items():
        os.environ[k] = v
    osworld_repo = Path(cfg["osworld_repo"])
    if not osworld_repo.is_absolute():
        osworld_repo = (HERE / osworld_repo).resolve()

    frozen = HERE / "frozen"
    steps_src = frozen / f"{args.task}.steps.jsonl"
    if not steps_src.exists():
        raise SystemExit(f"no frozen trajectory for task {args.task}")

    tasks = [t for t in generate.load_tasks(cfg, osworld_repo)
             if t[1] == args.task]
    if not tasks:
        raise SystemExit(f"task {args.task} not found in task set")
    domain, task_id, example = tasks[0]

    # docker provider and cache paths are CWD-relative upstream (same as
    # generate.py) — chdir so the VM image resolves under the repo, not CWD
    os.chdir(str(osworld_repo))

    run_dir = HERE / "out" / f"replay-{task_id}-{time.strftime('%Y%m%d-%H%M%S')}"
    run_dir.mkdir(parents=True, exist_ok=True)

    # stage the steps file (optionally truncated at a step-count cap)
    steps = [l for l in steps_src.read_text().splitlines() if l.strip()]
    if args.max_steps:
        kept, n_gui = [], 0
        for line in steps:
            s = json.loads(line)
            if s.get("kind") == "gui":
                n_gui += 1
            if n_gui > args.max_steps:
                break
            kept.append(line)
        steps = kept
        log(f"truncated to first {args.max_steps} gui steps "
            f"({len(steps)} lines)")
    staged = run_dir / "steps.jsonl"
    staged.write_text("\n".join(steps) + "\n")

    env, _agent = generate.build_env_and_agent(cfg, osworld_repo)
    try:
        log(f"reset to task {task_id} (setup runs; no agent)")
        env.reset(task_config=example)
        controller = env.controller
        trace_remote.wait_ready(controller)

        guest = GUEST_DIR
        guest_bash(controller, f"rm -rf {guest} && mkdir -p {guest}/run")
        log("uploading replay_driver.py + steps.jsonl")
        upload(controller, REPLAY_DRIVER, f"{guest}/replay_driver.py")
        upload(controller, staged, f"{guest}/steps.jsonl")
        if args.verify:
            shots_dir = _find_screenshots(task_id)
            if shots_dir:
                log(f"uploading screenshots from {shots_dir}")
                with tempfile.NamedTemporaryFile(suffix=".tar.gz") as tf:
                    with tarfile.open(tf.name, "w:gz") as tar:
                        tar.add(shots_dir, arcname="shots")
                    upload(controller, tf.name, f"{guest}/shots.tar.gz")
                    guest_bash(controller,
                               f"cd {guest} && tar xzf shots.tar.gz")

        driver_cmd = (
            # idempotent + fully detached: the osworld-server kills the bash
            # call at 60s and its client retries 3x — without the pgrep guard
            # each retry spawned ANOTHER driver (measured live, run 041741)
            f"pgrep -f '[r]eplay_driver.py' >/dev/null && echo ALREADY-RUNNING && exit 0; "
            f"cd {guest} && AGENTSTATE_CONDA_ENV=/usr/bin "
            f"setsid nohup python3 replay_driver.py steps.jsonl "
            f"--workspace /home/user --run-dir run "
            f"--think-cap {args.think_cap} --gui-mode {args.gui_mode} "
            f"{'--gui-verify-dir ' + guest + '/shots ' if args.verify else ''}"
            f"> driver.log 2>&1 < /dev/null & echo DRIVER_PID=$!")
        log("launching in-guest driver (gui-mode " + args.gui_mode + ")")
        out = guest_bash(controller, driver_cmd)
        log(out.strip())

        t0 = time.time()
        while True:
            time.sleep(30)
            status = guest_bash(
                controller,
                f"test -f {guest}/run/steps-log.csv && echo FINISHED || "
                f"tail -1 {guest}/driver.log 2>/dev/null")
            if "FINISHED" in status:
                break
            if time.time() - t0 > args.timeout:
                guest_bash(controller, "pkill -f '[r]eplay_driver.py' || true")
                raise SystemExit(f"replay timed out after {args.timeout}s")
            log("  " + status.strip().splitlines()[-1][:140]
                if status.strip() else "  (no driver.log yet)")

        for name in ("driver.log", "run/steps-log.csv"):
            data = controller.get_file(f"{guest}/{name}")
            if data:
                (run_dir / Path(name).name).write_bytes(data)
        _report(run_dir)
    finally:
        env.close()
    return 0


def _find_screenshots(task_id):
    """Locate the raw/<task> dir (with step_*.png) of the latest run."""
    out = HERE / "out"
    for run in sorted(out.iterdir(), reverse=True):
        d = run / "raw" / task_id
        if d.is_dir() and any(d.glob("step_*.png")):
            return d
    return None


def _report(run_dir):
    csv_path = run_dir / "steps-log.csv"
    if not csv_path.exists():
        print("no steps-log.csv fetched — replay failed early")
        return
    rows = [l.split(",") for l in csv_path.read_text().splitlines()[1:]]
    from collections import Counter
    kinds = Counter(r[3] for r in rows)
    rcs = Counter(r[-1] for r in rows)
    print(f"\n== replay report ({run_dir.name}) ==")
    print(f"steps: {len(rows)}  kinds: {dict(kinds)}")
    print(f"rc histogram: {dict(rcs)}")
    log_lines = (run_dir / "driver.log").read_text().splitlines() \
        if (run_dir / "driver.log").exists() else []
    verify = [l for l in log_lines if "GUI-VERIFY" in l]
    if verify:
        diffs = []
        for l in verify:
            try:
                diffs.append(float(l.split("mean_abs_diff=")[1]))
            except (IndexError, ValueError):
                pass
        if diffs:
            print(f"GUI-VERIFY: n={len(diffs)} mean={sum(diffs)/len(diffs):.1f} "
                  f"max={max(diffs):.1f} (0=identical, 255=totally different)")
    print(f"artifacts: {run_dir}")


if __name__ == "__main__":
    raise SystemExit(main())
