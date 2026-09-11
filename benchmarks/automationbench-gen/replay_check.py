#!/usr/bin/env python3
"""Offline replay validation for frozen AutomationBench trajectories.

The divergence gate before harness adoption (the toolathlon replay_check
analogue — no docker needed: the environment is in-process). For each
frozen trajectory, run ab_playback.py's `replay` mode in the clone's venv
TWICE and assert:

  1. determinism — both runs produce identical per-step rcs and identical
     eval (partial_credit/passed);
  2. fidelity — the replayed eval EQUALS the generation-time score in the
     task's .meta.json: same initial world + same recorded calls through
     the runner's own dispatch semantics must land on the same end state.
     A mismatch means the conversion dropped/duplicated/altered a call or
     the helper's dispatch drifted from the runner's;
  3. no broken steps or process exits: a replay exit >= 2 (env death,
     malformed request, rubric crash) or a step rc in {2,3} is a broken
     replay ENVIRONMENT. Exit 1 is NOT a problem: ab_playback's replay
     exits with the eval's strict pass/fail, and "the agent scored below
     1.0" is a task outcome, not unfaithfulness — a trajectory is faithful
     when its (possibly low) replayed score is deterministic and equals
     the generation score (class-A lesson, 2026-09-10: conflating the two
     failed 18 solved-partially tasks).

Writes frozen/replay-check.json (machine-readable per-task verdicts) for
build_registry.py's replay_class backfill.

Run: python3 benchmarks/automationbench-gen/replay_check.py --all
     (or --task <name>; needs the clone's venv — uv sync in
      benchmarks/AutomationBench, or any python with automationbench)
"""
import argparse
import json
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
FROZEN = HERE / "frozen"
HELPER = HERE / "ab_playback.py"
VENV_CANDIDATES = (
    Path("/mnt/disk/tmp/automationbench-gen/venv/bin/python"),  # generate.py's
    REPO / "benchmarks/AutomationBench/.venv/bin/python",       # clone-local
    Path("/mnt/disk/tmp/ab-venv/bin/python"),
)


def venv_python():
    """A python that can import automationbench: the generate.py venv, the
    clone's .venv, or this interpreter — verified by import, not just
    existence (a stale venv must not silently shadow a working one)."""
    for cand in VENV_CANDIDATES:
        if cand.exists() and subprocess.run(
                [str(cand), "-c", "import automationbench"],
                capture_output=True).returncode == 0:
            return str(cand)
    if subprocess.run([sys.executable, "-c", "import automationbench"],
                      capture_output=True).returncode == 0:
        return sys.executable
    sys.exit("no python with automationbench importable — uv sync in "
             "benchmarks/AutomationBench or run generate.py once")


def _clean_env():
    # never inherit a stray AGENTSTATE_AB_* from the caller's shell
    env = dict(__import__("os").environ)
    for k in list(env):
        if k.startswith("AGENTSTATE_AB_"):
            del env[k]
    return env


def one_replay(py, task, steps):
    env = dict(_clean_env(), AGENTSTATE_AB_TASK=task,
               AGENTSTATE_AB_TASKS_DIR=str(HERE / "tasks"))
    r = subprocess.run([py, str(HELPER), "replay", str(steps)],
                       capture_output=True, text=True, env=env, timeout=600)
    lines = [l for l in r.stdout.splitlines() if l.strip()]
    steps_out, eval_out = [], None
    for l in lines:
        try:
            d = json.loads(l)
        except json.JSONDecodeError:
            continue
        if d.get("eval"):
            eval_out = d
        elif "idx" in d:
            steps_out.append(d)
    return r.returncode, steps_out, eval_out, r.stderr[-800:]


def check_task(py, task):
    steps = FROZEN / f"{task}.steps.jsonl"
    meta = json.loads((FROZEN / f"{task}.meta.json").read_text())
    t0 = time.time()
    rc1, s1, e1, err1 = one_replay(py, task, steps)
    rc2, s2, e2, err2 = one_replay(py, task, steps)
    dur = round(time.time() - t0, 1)
    problems = []
    # exit 0/1 = the eval's strict pass/fail (both healthy replays);
    # >=2 = broken environment (die()=2 env, 3 malformed steps, 5 crash)
    if rc1 >= 2 or rc2 >= 2:
        problems.append(f"replay rc {rc1}/{rc2}: {(err1 or err2)[-300:]}")
    bad = [s for s in s1 if s.get("rc") in (2, 3)]
    if bad:
        problems.append(f"{len(bad)} broken steps (rc 2/3): "
                        f"{bad[:3]}")
    if [s.get("rc") for s in s1] != [s.get("rc") for s in s2]:
        problems.append("non-deterministic step rcs across runs")
    # scores only: agent-sent records carry wall-clock ids/timestamps
    # (gmail/slack runtime stamps), so world_sha256 is run-volatile while
    # partial_credit/passed — the rubric's actual signal — are stable
    sig1 = {k: e1.get(k) for k in ("partial_credit", "passed")} if e1 else None
    sig2 = {k: e2.get(k) for k in ("partial_credit", "passed")} if e2 else None
    if sig1 is None or sig2 is None:
        problems.append("no eval step in trajectory/replay")
    elif sig1 != sig2:
        problems.append(f"non-deterministic eval: {sig1} vs {sig2}")
    else:
        gen = meta.get("gen_score")
        if gen is not None and abs(float(e1.get("partial_credit") or 0)
                                   - float(gen)) > 1e-9:
            problems.append(f"SCORE MISMATCH: replay "
                            f"{e1.get('partial_credit')} vs gen {gen} "
                            f"(conversion dropped/altered a call?)")
    ok = not problems
    pc = e1.get("partial_credit") if e1 else None
    print(f"{'PASS' if ok else 'FAIL'} {task}: {len(s1)} steps, eval "
          f"pc={pc} passed={e1.get('passed') if e1 else None} "
          f"({dur}s)")
    for p in problems:
        print(f"     - {p}")
    return {"task": task, "clean": ok, "replay_pc": pc,
            "gen_score": meta.get("gen_score"),
            "gen_passed": meta.get("gen_passed"),
            "steps": len(s1), "problems": problems}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--all", action="store_true")
    ap.add_argument("--task")
    args = ap.parse_args()
    if not args.all and not args.task:
        sys.exit("give --all or --task <name>")
    py = venv_python()
    if args.all:
        tasks = [e["task"] for e in
                 json.loads((FROZEN / "FREEZE.json").read_text())["tasks"]]
        tasks.sort()
    else:
        tasks = [args.task]
    missing = [t for t in tasks
               if not (FROZEN / f"{t}.steps.jsonl").exists()]
    if missing:
        sys.exit(f"no frozen trajectories for {missing} — freeze.py first")
    results = [check_task(py, t) for t in tasks]
    ok = sum(1 for r in results if r["clean"])
    (FROZEN / "replay-check.json").write_text(json.dumps({
        "checked_at": time.strftime("%Y-%m-%d %H:%M:%S"),
        "venv_python": py,
        "clean": ok, "total": len(results),
        "tasks": results}, indent=1) + "\n")
    print(f"{ok}/{len(tasks)} tasks clean "
          f"(report: frozen/replay-check.json)")
    sys.exit(0 if ok == len(tasks) else 1)


if __name__ == "__main__":
    main()
