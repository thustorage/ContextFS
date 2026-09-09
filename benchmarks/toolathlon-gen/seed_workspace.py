#!/usr/bin/env python3
"""Build the seeded agent workspace for a Toolathlon task (host-side).

Shared by generate.py (trajectory generation), replay_check.py (null-arm
replay), and future fixture builds: given a task name from
toolathlon-tasks.json, produce the exact directory tree the agent starts
with:

  1. copy the task's initial_workspace/ contents into the destination
     (this mirrors the Toolathlon harness, which copies initial_workspace
     into the agent workspace before preprocessing),
  2. run the task's own preprocess/main.py against the destination if it
     exists (faithful seeding — scripts are stdlib-only; PYTHONPATH points
     at the Toolathlon repo root so `utils.*` imports resolve),
  3. apply the registry's seed_extra, materializing MCP information
     sources as plain files:
       - howtocook_recipes: groundtruth_workspace/dishes -> <dest>/recipes
       - howtocook_json:    seed-assets/howtocook/all_recipes.json -> <dest>
                            (build it once with fetch_howtocook_assets.sh)

Usage:
  python3 seed_workspace.py <task> --out <dir> [--registry toolathlon-tasks.json]

Prints a JSON summary {"task", "files", "bytes", "seed_extra"} on stdout;
exits non-zero on failure. Stdlib only.
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
TOOLATHLON = HERE.parent / "Toolathlon"
TASKS_ROOT = TOOLATHLON / "tasks" / "finalpool"
SEED_ASSETS = HERE / "seed-assets"

IGNORE = shutil.ignore_patterns("__MACOSX", ".DS_Store", "._*")


def load_registry(path):
    reg = json.loads(Path(path).read_text())
    if reg.get("schema") != "toolathlon-tasks/v1":
        raise SystemExit(f"unsupported registry schema in {path}")
    return reg


def run_preprocess(task_dir, dest, scratch):
    script = task_dir / "preprocess" / "main.py"
    if not script.exists():
        return False
    scratch.mkdir(parents=True, exist_ok=True)
    env = dict(
        os.environ,
        PYTHONPATH=str(TOOLATHLON) + os.pathsep + os.environ.get("PYTHONPATH", ""),
        TMPDIR=str(scratch),
    )
    r = subprocess.run(
        [sys.executable, str(script), "--agent_workspace", str(dest),
         "--launch_time", time.strftime("%Y-%m-%d %H:%M:%S")],
        cwd=task_dir, env=env, capture_output=True, text=True, timeout=300,
    )
    if r.returncode != 0:
        raise RuntimeError(
            f"preprocess failed ({r.returncode}): {(r.stderr or r.stdout)[-500:]}"
        )
    return True


def apply_seed_extra(name, task_dir, dest):
    if not name:
        return
    if name == "howtocook_recipes":
        src = task_dir / "groundtruth_workspace" / "dishes"
        if not src.is_dir():
            raise RuntimeError(f"missing recipe data source {src}")
        shutil.copytree(src, dest / "recipes", ignore=IGNORE)
    elif name == "howtocook_json":
        src = SEED_ASSETS / "howtocook" / "all_recipes.json"
        if not src.is_file():
            raise RuntimeError(
                f"missing {src} — run fetch_howtocook_assets.sh once first"
            )
        shutil.copy2(src, dest / "all_recipes.json")
    else:
        raise RuntimeError(f"unknown seed_extra {name!r}")


def seed(task, reg, out):
    entry = (reg.get("tasks") or {}).get(task)
    if not entry:
        raise SystemExit(f"task {task!r} not in registry")
    task_dir = TOOLATHLON / "tasks" / entry["task_dir"]
    initial = task_dir / "initial_workspace"
    if not initial.is_dir():
        raise RuntimeError(f"no initial_workspace/ in {task_dir}")
    if out.exists() and any(out.iterdir()):
        raise SystemExit(f"--out {out} must be empty or not exist")
    out.mkdir(parents=True, exist_ok=True)

    shutil.copytree(initial, out, dirs_exist_ok=True, ignore=IGNORE)
    scratch = out.parent / f".seed-tmp-{task}"
    try:
        preprocessed = run_preprocess(task_dir, out, scratch)
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    apply_seed_extra(entry.get("seed_extra") or "", task_dir, out)

    files = bytes_ = 0
    for p in out.rglob("*"):
        if p.is_file():
            files += 1
            bytes_ += p.stat().st_size
    return {"task": task, "files": files, "bytes": bytes_,
            "preprocess": preprocessed,
            "seed_extra": entry.get("seed_extra") or ""}


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("task")
    ap.add_argument("--out", type=Path, required=True,
                    help="destination dir (must be empty or not exist)")
    ap.add_argument("--registry", type=Path, default=HERE / "toolathlon-tasks.json")
    args = ap.parse_args()
    try:
        summary = seed(args.task, load_registry(args.registry), args.out)
    except (RuntimeError, subprocess.TimeoutExpired) as e:
        print(f"seed_workspace: {e}", file=sys.stderr)
        sys.exit(1)
    print(json.dumps(summary))


if __name__ == "__main__":
    main()
