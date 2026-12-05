#!/usr/bin/env python3
"""OSWorld trajectory generation driver: run an LLM agent on OSWorld-V2 tasks
while an in-guest tracer captures FS reads/writes/exec, then convert to the
extended replay format (<task_id>.steps.jsonl).

One-time, online step (LLM API + VM image). The OSWorld counterpart of
trajectory-gen/generate.py — same contract: measured evaluation replays the
frozen artifact offline and never calls this.

Prereqs (see README.md):
  - OSWorld-V2 python env (benchmarks/OSWorld-V2/requirements.txt)
  - v2 task set: python3 benchmarks/OSWorld-V2/scripts/tools/download_osworld_v2_tasks.py
  - VM image for the configured vm_provider (docker provider pulls the
    osworld-v2 ubuntu qcow2 itself)

Run:
  python3 benchmarks/osworld-gen/generate.py --config benchmarks/osworld-gen/gen-config.json
  python3 benchmarks/osworld-gen/generate.py --config ... --only 001 --dry-run
"""
import argparse
import datetime
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tarfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import trace_remote  # noqa: E402
from osw_trace_to_replay import convert  # noqa: E402
from openai_compat_agent import make_agent  # noqa: E402


def log(msg):
    print(f"[oswgen {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def load_config(path):
    cfg = json.loads(Path(path).read_text())
    api_key = cfg.get("api_key") or ""
    if not api_key and cfg.get("api_key_env"):
        api_key = os.environ.get(cfg["api_key_env"], "")
    if not api_key or api_key.startswith("REPLACE"):
        raise SystemExit(
            "no API key: set api_key in the config or the env var named by api_key_env"
        )
    cfg["_api_key"] = api_key
    cfg.setdefault("tmp_root", "/mnt/disk/tmp/oswgen")
    cfg.setdefault("workdir", "out")
    cfg.setdefault("min_free_gb", 20)
    cfg.setdefault("max_steps", 150)
    cfg.setdefault("max_minutes_per_task", 60)
    cfg.setdefault("sleep_after_execution", 1.0)
    cfg.setdefault("ready_wait_s", 60)
    cfg.setdefault("snapshot_name", "init_state")
    cfg.setdefault("vm_provider", "docker")
    cfg.setdefault("osworld_repo", str(HERE.parent / "OSWorld-V2"))
    cfg.setdefault("test_config_base_dir", "evaluation_examples")
    cfg.setdefault("eval_version", "v2")
    cfg.setdefault("client_password", "osworld-public-evaluation")
    cfg.setdefault("record_reads", True)
    return cfg


def export_api_env(cfg):
    """Mirror trajectory-gen: the agent calls an external LLM API. OSWorld-V2
    mm_agents read keys from the environment; map config onto those names."""
    provider = cfg.get("provider", "openai")
    if provider in ("openai", "openai-compatible", "custom"):
        os.environ["OPENAI_API_KEY"] = cfg["_api_key"]
        if cfg.get("base_url"):
            os.environ["OPENAI_BASE_URL"] = cfg["base_url"]
    elif provider == "anthropic":
        os.environ["ANTHROPIC_API_KEY"] = cfg["_api_key"]
        if cfg.get("base_url"):
            os.environ["ANTHROPIC_BASE_URL"] = cfg["base_url"]
    else:
        raise SystemExit(f"unknown provider: {provider}")
    for k, v in (cfg.get("extra_env") or {}).items():
        os.environ[k] = v


def check_disk(cfg):
    free = shutil.disk_usage(cfg["tmp_root"]).free / (1 << 30)
    if free < cfg["min_free_gb"]:
        raise SystemExit(f"disk guard: {free:.1f} GiB free under "
                         f"{cfg['tmp_root']}, need {cfg['min_free_gb']}")


def load_tasks(cfg, osworld_repo):
    sys.path.insert(0, str(osworld_repo))
    from task_loader import load_task_config, resolve_task_json_path  # noqa

    base_dir = cfg["test_config_base_dir"]
    if not os.path.isabs(base_dir):
        base_dir = str(osworld_repo / base_dir)

    tasks = []  # (domain, task_id, example_dict)
    if cfg.get("tasks_meta"):
        meta_path = Path(cfg["tasks_meta"])
        if not meta_path.is_absolute() and not meta_path.exists():
            meta_path = osworld_repo / meta_path
        meta = json.loads(meta_path.read_text())
        pairs = [(d, t) for d, ids in meta.items() for t in ids]
    else:
        pairs = [((t.get("domain") or cfg.get("domain", "all")), t["id"])
                 if isinstance(t, dict)
                 else (cfg.get("domain", "all"), t) for t in cfg.get("tasks", [])]
    for domain, task_id in pairs:
        try:
            config_file = resolve_task_json_path(
                task_id=task_id, base_dir=base_dir,
                domain=domain, eval_version=cfg["eval_version"])
            example = load_task_config(
                config_file, task_id=task_id, base_dir=base_dir,
                domain=domain, eval_version=cfg["eval_version"])
        except Exception as e:
            # e.g. gitlab tasks need GITLAB_URL/GITLAB_PRIVATE_TOKEN at import
            log(f"[{task_id}] skipped at load: {e}")
            continue
        tasks.append((domain, task_id, example))
    return tasks


def find_completed(workdir):
    """Task ids that already have a non-empty <id>.steps.jsonl in any run dir."""
    done = set()
    if workdir.exists():
        for p in workdir.glob("*/[0-9]*.steps.jsonl"):
            try:
                if p.stat().st_size > 0:
                    done.add(p.name.split(".steps.jsonl")[0])
            except OSError:
                pass
    return done


def build_env_and_agent(cfg, osworld_repo):
    sys.path.insert(0, str(osworld_repo))
    from desktop_env.desktop_env import DesktopEnv
    from mm_agents.agent import PromptAgent

    agent_kwargs = dict(
        model=cfg["model"],
        max_tokens=cfg.get("max_tokens", 16384),
        top_p=cfg.get("top_p", 0.9),
        temperature=cfg.get("temperature", 0.5),
        action_space=cfg.get("action_space", "pyautogui"),
        observation_type=cfg.get("observation_type", "screenshot"),
        max_trajectory_length=cfg.get("max_trajectory_length", 3),
        client_password=cfg["client_password"],
    )
    if cfg.get("provider", "openai") == "anthropic":
        agent = PromptAgent(**agent_kwargs)
    else:
        if cfg.get("extra_body"):
            os.environ["OSW_EXTRA_BODY"] = json.dumps(cfg["extra_body"])
        agent = make_agent(PromptAgent, **agent_kwargs)
    env = DesktopEnv(
        provider_name=cfg["vm_provider"],
        path_to_vm=cfg.get("path_to_vm") or None,
        snapshot_name=cfg["snapshot_name"],
        volume_size=cfg.get("volume_size"),
        action_space=agent.action_space,
        screen_size=(cfg.get("screen_width", 1920), cfg.get("screen_height", 1080)),
        headless=cfg.get("headless", True),
        os_type=cfg.get("os_type", "Ubuntu"),
        require_a11y_tree=agent.observation_type
        in ("a11y_tree", "screenshot_a11y_tree", "som"),
        client_password=cfg["client_password"],
    )
    return env, agent


def _save_screenshot(task_dir, name, obs):
    """Persist a step screenshot; returns (filename, sha256) or (None, None)."""
    data = (obs or {}).get("screenshot")
    if not data:
        return None, None
    (task_dir / name).write_bytes(data)
    return name, hashlib.sha256(data).hexdigest()


def run_task(cfg, env, agent, domain, task_id, example, run_dir):
    """One task: trace + agent loop + evaluate + convert."""
    task_dir = run_dir / "raw" / task_id
    task_dir.mkdir(parents=True, exist_ok=True)
    traj_path = task_dir / "traj.jsonl"
    sync_marks = []
    t0 = time.time()
    timed_out = False
    score = None

    log(f"[{task_id}] reset + setup")
    env.reset(task_config=example)
    controller = env.controller
    trace_remote.wait_ready(controller)

    installed = trace_remote.install_tracer(
        controller, password=cfg["client_password"],
        include=cfg.get("trace_include"), exclude=cfg.get("trace_exclude"),
        shadow_max_bytes=cfg.get("shadow_max_bytes"),
        shadow_budget_bytes=cfg.get("shadow_budget_bytes"),
        record_reads=cfg.get("record_reads", True))
    log(f"[{task_id}] tracer {'installed' if installed else 'already present'}")
    trace_remote.stop_trace(controller, password=cfg["client_password"])
    trace_remote.clear_trace(controller, password=cfg["client_password"])
    trace_remote.start_trace(controller, password=cfg["client_password"])

    log(f"[{task_id}] waiting {cfg['ready_wait_s']}s for the desktop to settle")
    time.sleep(cfg["ready_wait_s"])
    obs = env._get_obs()
    _save_screenshot(task_dir, "step_0_initial.png", obs)
    sync_marks.append({"label": "agent_start",
                       "host_ts": trace_remote.mark(controller, "agent_start")})

    instruction = example["instruction"]
    done = False
    step_idx = 0
    max_minutes = cfg["max_minutes_per_task"]
    with open(traj_path, "a") as traj:
        while not done and step_idx < cfg["max_steps"]:
            if time.time() - t0 > max_minutes * 60:
                timed_out = True
                log(f"[{task_id}] TIMEOUT after {max_minutes}min")
                break
            t_predict = time.monotonic()
            response, actions = agent.predict(instruction, obs)
            think_s = time.monotonic() - t_predict
            if not actions:
                actions = ["WAIT"]
            for j, action in enumerate(actions):
                host_ts = time.time()
                t_act = time.monotonic()
                obs, reward, done, info = env.step(
                    action, pause=cfg["sleep_after_execution"])
                act_s = time.monotonic() - t_act
                shot_name = f"step_{step_idx + 1:04d}_{j}.png"
                shot_file, shot_sha = _save_screenshot(task_dir, shot_name, obs)
                traj.write(json.dumps({
                    "step_num": step_idx + 1,
                    "action_timestamp": datetime.datetime.now().strftime(
                        "%Y%m%d@%H%M%S%f"),
                    "host_ts": host_ts,
                    "action": action,
                    "response": response,
                    "reward": reward,
                    "done": done,
                    "info": info,
                    "screenshot_file": shot_file,
                    "screenshot_sha256": shot_sha,
                    "think_s": round(think_s, 3) if j == 0 else None,
                    "act_s": round(act_s, 3),
                }, ensure_ascii=False) + "\n")
                traj.flush()
                if done:
                    break
            step_idx += 1
            log(f"[{task_id}] step {step_idx}/{cfg['max_steps']} "
                f"think={think_s:.1f}s act={act_s:.1f}s done={done}")

    sync_marks.append({"label": "eval_start",
                       "host_ts": trace_remote.mark(controller, "eval_start")})
    try:
        score = env.evaluate()
    except Exception as e:  # eval must never lose the trajectory
        log(f"[{task_id}] evaluate failed: {e}")
    (task_dir / "result.txt").write_text(
        "" if score is None else str(round(score, 4) if isinstance(score, float) else score))
    log(f"[{task_id}] score={score}")

    trace_remote.stop_trace(controller, password=cfg["client_password"])
    trace_dir = trace_remote.fetch_trace(controller, task_dir,
                                         password=cfg["client_password"])
    shadow_tar = task_dir / "oswtrace-shadow.tar"
    if shadow_tar.exists():
        with tarfile.open(shadow_tar) as tf:
            try:
                tf.extractall(trace_dir, filter="data")
            except TypeError:  # python < 3.12
                tf.extractall(trace_dir)
    (task_dir / "sync.json").write_text(json.dumps({"marks": sync_marks}))

    steps, stats = convert(task_dir)
    steps_path = run_dir / f"{task_id}.steps.jsonl"
    with open(steps_path, "w") as f:
        for st in steps:
            f.write(json.dumps(st, ensure_ascii=False) + "\n")
    meta = {
        "task_id": task_id,
        "domain": domain,
        "instruction": instruction,
        "snapshot": example.get("snapshot", cfg["snapshot_name"]),
        "related_apps": example.get("related_apps"),
        "model": cfg["model"],
        "provider": cfg.get("provider"),
        "base_url": cfg.get("base_url") or None,
        "vm_provider": cfg["vm_provider"],
        "os_type": cfg.get("os_type", "Ubuntu"),
        "screen": [cfg.get("screen_width", 1920), cfg.get("screen_height", 1080)],
        "max_steps": cfg["max_steps"],
        "result": score,
        "timed_out": timed_out,
        "generation_seconds": round(time.time() - t0, 1),
        "steps_stats": stats,
        "osworld_v2_commit": _git_head(cfg["osworld_repo"]),
        "generator": "osworld-gen",
    }
    (run_dir / f"{task_id}.meta.json").write_text(json.dumps(meta, indent=2))
    log(f"[{task_id}] wrote {steps_path.name} ({stats['n_steps']} steps)")


def _git_head(repo):
    try:
        return subprocess.run(["git", "-C", str(repo), "rev-parse", "HEAD"],
                              capture_output=True, text=True).stdout.strip()
    except OSError:
        return None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--config", required=True)
    ap.add_argument("--only", help="single task id (smoke test)")
    ap.add_argument("--tasks-meta", help="override tasks_meta path")
    ap.add_argument("--max-steps", type=int,
                    help="override max_steps (short verification runs)")
    ap.add_argument("--overwrite", action="store_true",
                    help="regenerate tasks that already have a steps.jsonl")
    ap.add_argument("--dry-run", action="store_true",
                    help="list tasks, check config/disk; no VM, no API calls")
    args = ap.parse_args()

    cfg = load_config(args.config)
    if args.tasks_meta:
        cfg["tasks_meta"] = args.tasks_meta
        cfg["tasks"] = []
    if args.max_steps:
        cfg["max_steps"] = args.max_steps
    # non-secret env (WEBSITE_HOST_SUFFIX, OSWORLD_FILE_BASE_URL, ...) must be
    # set before task classes are imported — website.py reads them at import
    for k, v in (cfg.get("extra_env") or {}).items():
        os.environ[k] = v
    Path(cfg["tmp_root"]).mkdir(parents=True, exist_ok=True)
    check_disk(cfg)
    osworld_repo = Path(cfg["osworld_repo"])
    if not osworld_repo.is_absolute():
        osworld_repo = (HERE / osworld_repo).resolve()
    if not (osworld_repo / "desktop_env").is_dir():
        raise SystemExit(f"OSWorld-V2 repo not found at {osworld_repo}")

    tasks = load_tasks(cfg, osworld_repo)
    if args.only:
        tasks = [t for t in tasks if t[1] == args.only]
        if not tasks:
            raise SystemExit(f"--only {args.only}: no such task")
    if not args.overwrite and not args.only:
        completed = find_completed(HERE / cfg["workdir"])
        if completed:
            before = len(tasks)
            tasks = [t for t in tasks if t[1] not in completed]
            log(f"skip-existing: {before - len(tasks)} task(s) already have "
                f"trajectories ({sorted(completed)})")
    log(f"{len(tasks)} task(s) selected")
    for domain, task_id, ex in tasks:
        log(f"  {domain}/{task_id}: {ex['instruction'][:80]}...")
    if args.dry_run:
        return 0

    export_api_env(cfg)
    # docker provider and cache paths are CWD-relative upstream
    os.chdir(str(osworld_repo))
    run_id = cfg.get("run_id") or datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    run_dir = HERE / cfg["workdir"] / run_id
    run_dir.mkdir(parents=True, exist_ok=True)
    (run_dir / "gen-config.snapshot.json").write_text(json.dumps(
        {k: ("***" if "key" in k else v) for k, v in cfg.items()}, indent=2))

    env, agent = build_env_and_agent(cfg, osworld_repo)
    try:
        for domain, task_id, example in tasks:
            try:
                run_task(cfg, env, agent, domain, task_id, example, run_dir)
            except Exception as e:
                log(f"[{task_id}] FAILED: {e}")
    finally:
        env.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
