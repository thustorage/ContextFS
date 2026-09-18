#!/usr/bin/env python3
"""AutomationBench trajectory generation driver.

One-time, online step (LLM API only — the environment is in-process, no
docker, no fs effects): runs the upstream runner (`auto-bench`) once per
registry task and converts the exported trajectory into the agent-state
replay schema.

    python3 benchmarks/automationbench-gen/generate.py \
        --config benchmarks/automationbench-gen/gen-config.json

Per task:
  1. `<venv>/auto-bench --model M --base-url U --api-key-var VAR
     --tasks <task> --toolset limited_zapier --reasoning-effort E
     --export-json out/<run>/<task>/export.json` — the runner rebuilds the
     task's WorldState in-process (seeded noise, deterministic), the model
     works it with the task's granted zapier tools (direct tool calls, the
     names/info.zapier_tools surface), and the export carries the full
     message log incl. every tool call + observation.
  2. the export converts to <task>.steps.jsonl: one {"kind":"think"} per
     assistant turn (per-turn latency = model_time_s / num_model_calls —
     the export records no per-turn timestamps; labeled in meta), one
     {"kind":"toolcall","tool":NAME,"args":{...},"observation":...} per
     recorded call (argument JSON parsed at convert time; calls whose
     arguments do not parse are KEPT as _bad_arguments steps with the raw
     text and their error observation — the full-I/O record), and a
     trailing {"kind":"toolcall","tool":"__ab_eval__"} step that replays
     the task's rubric in-guest (the osworld-gen phase-marker analogue).
  3. <task>.meta.json records model/toolset/score provenance (the gen-time
     partial_credit IS the replay expectation: same initial world + same
     calls ⇒ same end state — replay_check.py asserts it).

Host rules: NOTHING touches /tmp (tmp_root, default /mnt/disk/tmp/
automationbench-gen, carries the uv venv + per-task TMPDIR); the clone's
venv is created once via `uv sync --locked` (digest-pinned deps).
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
REGISTRY = HERE / "automationbench-tasks.json"
CLONE = REPO / "benchmarks/AutomationBench"
TASK_DEFS = HERE / "tasks"
EVAL_TOOL = "__ab_eval__"

# the runtime-id shapes/filter live in ONE place: the helper re-mints the
# ids the converter records here (ab_playback is stdlib-only at import —
# safe from system python)
sys.path.insert(0, str(HERE))
from ab_playback import minted_ids  # noqa: E402


def log(msg):
    print(f"[ab-gen {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def load_config(path):
    cfg = json.loads(Path(path).read_text())
    api_key = cfg.get("api_key") or ""
    if not api_key and cfg.get("api_key_env"):
        api_key = os.environ.get(cfg["api_key_env"], "")
    if not api_key or api_key.startswith("REPLACE"):
        raise SystemExit(
            f"no API key: set api_key in {path} or the env var named by "
            f"api_key_env ({cfg.get('api_key_env')}) — the REPLACE_ "
            f"placeholder must be replaced before running")
    model = cfg.get("model") or ""
    if not model or model.startswith("REPLACE"):
        raise SystemExit(f"no model: replace the model field in {path}")
    if not cfg.get("base_url"):
        raise SystemExit("no base_url: the runner needs the OpenAI-"
                         "compatible endpoint URL")
    cfg["_api_key"] = api_key
    cfg.setdefault("tmp_root", "/mnt/disk/tmp/automationbench-gen")
    cfg.setdefault("toolset", "limited_zapier")
    cfg.setdefault("max_minutes_per_task", 30)
    cfg.setdefault("concurrency", 2)
    return cfg


def load_registry():
    reg = json.loads(REGISTRY.read_text())
    if reg.get("schema") != "automationbench-tasks/v1":
        raise SystemExit(f"unsupported registry schema in {REGISTRY}")
    return reg


def load_tasks(cfg, reg):
    all_tasks = reg["tasks"]
    wanted = list(cfg.get("tasks") or [])
    if not wanted:
        wanted = sorted(all_tasks)
    missing = [t for t in wanted if t not in all_tasks]
    if missing:
        raise SystemExit(f"tasks not in registry: {missing}")
    return wanted


def ensure_venv(cfg):
    """The clone's uv venv (python 3.13 + automationbench + deps, locked).
    Created once under tmp_root — never inside the repo, never /tmp."""
    venv = Path(cfg["tmp_root"]) / "venv"
    py = venv / "bin" / "python"
    if py.exists():
        return venv
    if not CLONE.exists():
        raise SystemExit(f"AutomationBench clone missing at {CLONE}")
    venv.parent.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, UV_PROJECT_ENVIRONMENT=str(venv),
               TMPDIR=str(cfg["tmp_root"]))
    log(f"creating the AutomationBench venv under {venv} (uv sync --locked)")
    subprocess.run(
        ["uv", "sync", "--project", str(CLONE), "--locked", "--no-dev"],
        check=True, env=env)
    return venv


def auto_bench_cmd(cfg, venv, task, export_path):
    cmd = [
        str(venv / "bin" / "auto-bench"),
        "--model", cfg["model"],
        "--base-url", cfg["base_url"],
        "--api-key-var", cfg.get("api_key_env") or "OPENAI_API_KEY",
        "--tasks", task,
        "--toolset", cfg.get("toolset", "limited_zapier"),
        "--max-concurrent", "1",
        "--no-ensure-complete",  # --tasks slices are partial by design
        "--export-json", str(export_path),
    ]
    if cfg.get("reasoning_effort"):
        cmd += ["--reasoning-effort", cfg["reasoning_effort"]]
    if cfg.get("max_tokens"):
        # the chat-completions path takes token caps via the request body
        cmd += ["--extra-body", json.dumps({"max_tokens": int(cfg["max_tokens"])})]
    return cmd


def convert_export(export, task, initial_state_text=""):
    """Exported message log -> replay steps + stats. Returns (steps, stats).

    initial_state_text (json.dumps of the task def's info.initial_state)
    feeds the runtime-id filter: per toolcall step, "gen_ids" records the
    observation-minted id-shaped tokens ABSENT from the initial_state, in
    first-appearance order — ab_playback re-mints those ids against a
    fresh world and rewrites later args through its gen->replay id map
    (the zendesk_intercom fidelity class; see ab_playback's docstring).
    """
    t = next((x for x in export.get("tasks", [])
              if x.get("name") == task), None)
    if t is None:
        raise RuntimeError(f"task {task} absent from the export")
    messages = t.get("messages") or []
    n_calls = int(t.get("num_model_calls") or 0)
    model_s = float(t.get("model_time_s") or 0.0)
    think_s = round(model_s / n_calls, 3) if n_calls else None
    steps, tool_calls, bad_args = [], 0, 0
    id_coupled = 0
    obs_gaps = 0
    i = 0
    while i < len(messages):
        m = messages[i]
        if m.get("role") != "assistant":
            i += 1
            continue  # system/user = the trigger; tool = handled below
        if think_s:
            steps.append({"kind": "think", "seconds": think_s})
        # parse EVERY call in the turn first (bad ones too — the runner
        # answered them with an error observation, so they hold a slot in
        # the turn's tool-message run and dropping them silently would
        # shift the pairing for the good ones that follow). Bad-argument
        # calls are KEPT as flagged steps (full-I/O record; replay skips
        # their dispatch — the runner never executed them, so skipping
        # reproduces the gen-time world exactly).
        parsed = []
        for tc in m.get("tool_calls") or []:
            # the runner export serializes each call as a JSON STRING in
            # the flat verifiers shape {"id", "name", "arguments":
            # "<json>"}; tolerate the nested OpenAI dict shape too
            # (synthetic exports)
            if isinstance(tc, str):
                try:
                    tc = json.loads(tc)
                except json.JSONDecodeError:
                    parsed.append({"kind": "toolcall", "tool": None,
                                   "args": {}, "_bad_arguments": True,
                                   "args_raw": tc[:4000]})
                    continue
            if not isinstance(tc, dict):
                parsed.append({"kind": "toolcall", "tool": None,
                               "args": {}, "_bad_arguments": True,
                               "args_raw": repr(tc)[:4000]})
                continue
            fn = tc.get("function") or tc
            raw = fn.get("arguments") or "{}"
            if isinstance(raw, dict):
                args = raw
            else:
                try:
                    args = json.loads(raw)
                except (json.JSONDecodeError, TypeError):
                    parsed.append({"kind": "toolcall",
                                   "tool": fn.get("name"),
                                   "args": {}, "_bad_arguments": True,
                                   "args_raw": str(raw)[:4000]})
                    continue
            if not isinstance(args, dict):
                parsed.append({"kind": "toolcall",
                               "tool": fn.get("name"),
                               "args": {}, "_bad_arguments": True,
                               "args_raw": str(raw)[:4000]})
                continue
            parsed.append({"kind": "toolcall", "tool": fn.get("name"),
                           "args": args})
        # the turn's tool messages directly follow the assistant message,
        # one per call in call order (verifiers env_response appends them
        # sequentially) — consume exactly len(parsed) of them
        obs_list = []
        j = i + 1
        while (j < len(messages) and messages[j].get("role") == "tool"
               and len(obs_list) < len(parsed)):
            obs_list.append(str(messages[j].get("content")))
            j += 1
        for k, step in enumerate(parsed):
            # every call's observation is part of the full-I/O record
            obs = obs_list[k] if k < len(obs_list) else ""
            if not obs:
                obs_gaps += 1
            step["observation"] = obs
            if step.get("_bad_arguments"):
                bad_args += 1
                steps.append(step)
                continue
            # record the runtime ids this call's GEN observation minted —
            # ab_playback re-mints them against a fresh world and
            # rewrites later args through its gen->replay id map
            gen_ids = minted_ids(obs, initial_state_text)
            if gen_ids:
                step["gen_ids"] = gen_ids
                id_coupled += 1
            steps.append(step)
            tool_calls += 1
        i = j
    steps.append({"kind": "toolcall", "tool": EVAL_TOOL, "args": {}})
    stats = {
        "n_steps": len(steps),
        "n_toolcall": tool_calls,
        "n_think": sum(1 for s in steps if s["kind"] == "think"),
        "think_seconds_total": round(
            sum(s["seconds"] for s in steps if s["kind"] == "think"), 1),
        "think_source": ("model_time_s/num_model_calls (per-turn average — "
                         "the export records no per-turn timestamps)"
                         if think_s else "none (no model latency recorded)"),
        "bad_argument_calls": bad_args,
        "bad_argument_note": ("kept as _bad_arguments steps (full-I/O "
                              "record); replay skips their dispatch — the "
                              "runner never executed them"),
        "id_coupled_steps": id_coupled,
        "observation_gaps": obs_gaps,
    }
    return steps, stats


def _initial_state_text(task):
    defp = TASK_DEFS / f"{task}.json"
    if not defp.exists():
        return ""
    info = (json.loads(defp.read_text()).get("info") or {})
    return json.dumps(info.get("initial_state") or {})


def finalize_export(meta, cfg, task, out_dir, export_path):
    """Shared post-processing: export.json -> steps + scored meta.

    Used by run_task (fresh episode) and --convert-only (offline rebuild
    from a saved export). Mutates and returns meta.
    """
    export = json.loads(export_path.read_text())
    t = next((x for x in export.get("tasks", [])
              if x.get("name") == task), {})
    meta["gen_score"] = t.get("score")
    meta["gen_passed"] = t.get("passed")
    meta["gen_assertions"] = {"total": t.get("assertions_total"),
                              "passed": t.get("assertions_passed")}
    meta["input_tokens"] = t.get("input_tokens")
    meta["output_tokens"] = t.get("output_tokens")

    steps, stats = convert_export(export, task, _initial_state_text(task))
    meta["steps_stats"] = stats
    if stats["n_toolcall"] == 0:
        meta["error"] = (f"empty trajectory (runner "
                         f"rc={meta.get('runner_exit_code')})")
        return meta
    steps_file = out_dir / f"{task}.steps.jsonl"
    steps_file.write_text(
        "\n".join(json.dumps(s, ensure_ascii=False)
                  for s in steps) + "\n")
    meta["steps_file"] = steps_file.name
    meta.pop("error", None)
    meta["status"] = "ok" if not meta.get("timed_out") else "timed_out"
    return meta


def run_task(cfg, task, out_dir, venv):
    meta = {
        "task": task,
        "provider": cfg.get("provider", "custom"),
        "model": cfg["model"],
        "base_url": cfg["base_url"],
        "reasoning_effort": cfg.get("reasoning_effort"),
        "toolset": cfg.get("toolset", "limited_zapier"),
        "status": "failed",
    }
    tdir = out_dir / task
    tdir.mkdir(parents=True, exist_ok=True)
    export_path = tdir / "export.json"
    started = time.time()
    env = dict(os.environ,
               **{cfg.get("api_key_env") or "OPENAI_API_KEY": cfg["_api_key"]},
               TMPDIR=str(Path(cfg["tmp_root"])))
    try:
        cmd = auto_bench_cmd(cfg, venv, task, export_path)
        log(f"[{task}] running auto-bench ({cfg['model']})")
        t0 = time.time()
        timed_out = False
        try:
            r = subprocess.run(
                cmd, capture_output=True, text=True, env=env, cwd=str(CLONE),
                timeout=int(cfg["max_minutes_per_task"]) * 60)
            rc, tail = r.returncode, (r.stdout + r.stderr)[-2000:]
        except subprocess.TimeoutExpired as e:
            timed_out = True
            rc = 124
            out = e.stdout or ""
            err = e.stderr or ""
            if isinstance(out, bytes):
                out = out.decode(errors="replace")
            if isinstance(err, bytes):
                err = err.decode(errors="replace")
            tail = (out + err)[-2000:]
        meta["generation_seconds"] = round(time.time() - t0, 1)
        meta["timed_out"] = timed_out
        meta["runner_exit_code"] = rc
        if rc != 0 or not export_path.exists():
            meta["error"] = f"auto-bench rc={rc}: {tail[-800:]}"
            (tdir / "runner-tail.log").write_text(str(tail))
            return meta
        return finalize_export(meta, cfg, task, out_dir, export_path)
    except Exception as e:  # noqa: BLE001 — per-task failure never kills the run
        meta["error"] = f"{type(e).__name__}: {e}"
        return meta
    finally:
        meta["wall_seconds_total"] = round(time.time() - started, 1)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--config", required=True)
    ap.add_argument("--only", help="comma-separated task names to run")
    ap.add_argument("--dry-run", action="store_true",
                    help="list tasks + registry stats; no venv, no API")
    ap.add_argument("--convert-only", metavar="RUN_DIR",
                    help="rebuild steps+metas from RUN_DIR's saved "
                         "export.json files (no venv, no API)")
    args = ap.parse_args()

    if args.dry_run or args.convert_only:
        # offline paths: read the config without the API-key gate (the key
        # is only needed to talk to the model)
        cfg = json.loads(Path(args.config).read_text())
    else:
        cfg = load_config(args.config)
    Path(cfg["tmp_root"]).mkdir(parents=True, exist_ok=True)
    os.environ["TMPDIR"] = cfg["tmp_root"]

    reg = load_registry()
    tasks = load_tasks(cfg, reg)
    if args.only:
        keep = set(args.only.split(","))
        tasks = [t for t in tasks if t in keep]
    img = reg["image"]
    if args.dry_run:
        for t in tasks:
            e = reg["tasks"][t]
            print(f"{t}\t{e['state_bytes']}B\t{e['zapier_tools']}t"
                  f"\t{e['assertions']}a\t{','.join(e['services']) or '-'}")
        print(f"image\t{img}\t(built by Dockerfile.agentstate; replay-only)")
        print(f"model\t{cfg.get('model')}\ttoolset="
              f"{cfg.get('toolset', 'limited_zapier')}")
        return

    if args.convert_only:
        run_dir = Path(args.convert_only)
        metas = []
        for task in tasks:
            export_path = run_dir / task / "export.json"
            meta_path = run_dir / f"{task}.meta.json"
            meta = (json.loads(meta_path.read_text())
                    if meta_path.exists()
                    else {"task": task, "status": "failed"})
            if not export_path.exists():
                meta["status"] = "failed"
                meta["error"] = "no export.json"
            else:
                try:
                    meta = finalize_export(meta, cfg, task, run_dir,
                                           export_path)
                except Exception as e:  # noqa: BLE001 — report, don't die
                    meta["status"] = "failed"
                    meta["error"] = f"{type(e).__name__}: {e}"
            meta_path.write_text(json.dumps(meta, indent=2))
            metas.append(meta)
            log(f"[{task}] -> {meta['status']}  ({len(metas)}/{len(tasks)})")
        ok = sum(1 for m in metas if m["status"] != "failed")
        log(f"convert-only: {ok}/{len(metas)} ok in {run_dir}")
        if ok < len(metas):
            sys.exit(1)
        return

    run_id = cfg.get("run_id") or time.strftime("%Y%m%d-%H%M%S")
    out_dir = HERE / cfg.get("workdir", "out") / run_id
    out_dir.mkdir(parents=True, exist_ok=True)
    venv = ensure_venv(cfg)
    check_disk = shutil.disk_usage(cfg["tmp_root"]).free
    if check_disk < 5 << 30:
        raise SystemExit(f"only {check_disk >> 30} GiB free on {cfg['tmp_root']}")

    snapshot = {k: v for k, v in cfg.items() if not k.startswith("_")}
    snapshot["api_key"] = "<redacted>"
    snapshot["run_id"] = run_id
    (out_dir / "gen-config.snapshot.json").write_text(json.dumps(snapshot,
                                                                 indent=2))

    metas = []
    workers = int(cfg.get("concurrency", 2))
    log(f"running {len(tasks)} tasks with concurrency {workers}")
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futs = {pool.submit(run_task, cfg, t, out_dir, venv): t for t in tasks}
        for fut in as_completed(futs):
            task = futs[fut]
            meta = fut.result()
            metas.append(meta)
            (out_dir / f"{task}.meta.json").write_text(json.dumps(meta,
                                                                  indent=2))
            log(f"[{task}] -> {meta['status']}  ({len(metas)}/{len(tasks)})")
    ok = sum(1 for m in metas if m["status"] != "failed")
    log(f"done: {ok}/{len(metas)} succeeded; artifacts in {out_dir}")
    if ok < len(metas):
        sys.exit(1)


if __name__ == "__main__":
    main()
