#!/usr/bin/env python3
"""Toolathlon trajectory generation driver: run pi per task in the shared
Toolathlon task image.

One-time, online step (LLM API + one image pull) producing the frozen
replay artifact. No measured evaluation run ever calls this.

    python3 benchmarks/toolathlon-gen/generate.py \
        --config benchmarks/toolathlon-gen/gen-config.json

Disk layout (host rule: NOTHING touches /tmp; all temp under tmp_root):
  <tmp_root>/node-v<ver>/   node tarball cache + extracted node + pinned pi
                            (one-time setup, bind-mounted read-only at /opt/node)
  <tmp_root>/npm-cache/     npm cache for the one-time setup
  <tmp_root>/work-<task>/   per-task workdir, bind-mounted at /work:
                            prompt.md, pi-home/models.json, sessions/
  <tmp_root>/ws-<task>/     seeded agent workspace, bind-mounted at
                            /workspace (built host-side by seed_workspace.py)

All tasks share ONE image (the registry's "image"), pulled once if missing
and kept by default. Per task the driver:
  1. seeds the workspace host-side (initial_workspace copy + the task's
     own preprocess + registry seed_extra),
  2. starts a container with node, /work and /workspace mounted,
  3. optionally starts the fs/exec tracer inside the container
     (config "trace": osworld-gen/guest/osw_trace.py, writing to /work/trace),
  4. runs pi headless in /workspace on the task prompt,
  5. copies the pi session out, converts it to <task>.steps.jsonl — merged
     with the trace when tracing is on (session_trace_to_replay.py),
  6. writes <task>.meta.json; removes the workdir and container; moves
     the workspace to the output (keep_workspaces) or deletes it.
"""
import argparse
import json
import os
import shlex
import shutil
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

HERE = Path(__file__).resolve().parent
SEEDER = HERE / "seed_workspace.py"
CONVERTER = HERE.parent / "trajectory-gen" / "pi_session_to_replay.py"
MERGE_CONVERTER = HERE.parent / "trajectory-gen" / "session_trace_to_replay.py"
TRACER = HERE.parent / "osworld-gen" / "guest" / "osw_trace.py"
REGISTRY = HERE / "toolathlon-tasks.json"
TOOLATHLON = HERE.parent / "Toolathlon"
NODE_DIST = "https://nodejs.org/dist/v{v}/node-v{v}-linux-x64.tar.xz"

PROMPT_TEMPLATE = """You are an autonomous agent working in the directory /workspace. All input data for the task below is already present in /workspace. Complete the task using the shell and your file tools: read the inputs, compute or transform as needed, and write the requested output files into /workspace. Do not access the network; everything you need is installed — the Python packages openpyxl, pandas, pdfplumber, python-docx, python-pptx, PyPDF2, PyMuPDF (fitz), xlrd and Pillow are preinstalled, and unzip/pdftotext are available. Do not pip install anything. Do not ask questions — make reasonable assumptions and proceed. When the task is complete, stop.
{prompt_notes}
# Task

{task_md}
"""


def log(msg):
    print(f"[toolathlon-gen {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


def sh_out(cmd, **kw):
    return subprocess.run(cmd, check=True, capture_output=True, text=True, **kw).stdout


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
    cfg.setdefault("tmp_root", "/mnt/disk/tmp/toolathlon-gen")
    cfg.setdefault("prune_image_after_run", False)
    cfg.setdefault("min_free_gb", 10)
    cfg.setdefault("include_readonly", True)
    trace = cfg.setdefault("trace", {})
    trace.setdefault("enabled", False)
    trace.setdefault("include", ["/workspace", "/root", "/usr/local", "/tmp"])
    trace.setdefault("exclude", ["/work", "/workspace/.git", "/root/.cache"])
    trace.setdefault("shadow_max_mb", 16)
    trace.setdefault("shadow_budget_mb", 4096)
    return cfg


def load_registry():
    reg = json.loads(REGISTRY.read_text())
    if reg.get("schema") != "toolathlon-tasks/v1":
        raise SystemExit(f"unsupported registry schema in {REGISTRY}")
    return reg


def load_tasks(cfg, reg):
    """Registry tasks filtered by the config's 'tasks' list (empty = all)."""
    all_tasks = reg["tasks"]
    wanted = list(cfg.get("tasks") or [])
    if not wanted:
        wanted = sorted(all_tasks)
    missing = [t for t in wanted if t not in all_tasks]
    if missing:
        raise SystemExit(f"tasks not in registry: {missing}")
    return [(t, all_tasks[t]) for t in wanted]


def docker_root():
    """Actual docker data-root (movable via daemon.json data-root)."""
    try:
        return sh_out(["docker", "info", "--format", "{{.DockerRootDir}}"]).strip()
    except Exception:
        return "/var/lib/docker"


def check_disk(cfg):
    """Abort early if the image root or tmp_root is nearly full."""
    need = int(cfg["min_free_gb"]) * (1 << 30)
    docker_root_free = shutil.disk_usage(cfg.get("_docker_root") or docker_root()).free
    tmp_free = shutil.disk_usage(cfg["tmp_root"]).free
    if docker_root_free < need:
        raise SystemExit(
            f"only {docker_root_free >> 30} GiB free on the docker data-root "
            f"(need {cfg['min_free_gb']}) — free space or lower min_free_gb"
        )
    if tmp_free < need // 2:
        raise SystemExit(
            f"only {tmp_free >> 30} GiB free on {cfg['tmp_root']} "
            f"(need {cfg['min_free_gb'] // 2})"
        )


def pull_with_retry(cfg, image):
    """docker pull with bounded backoff (Docker Hub rate limits, flakes)."""
    delays = [60, 300, 900]
    tail = ""
    for attempt in range(len(delays) + 1):
        r = subprocess.run(["docker", "pull", image], capture_output=True, text=True)
        if r.returncode == 0:
            if attempt:
                log(f"pull succeeded on attempt {attempt + 1}")
            return
        tail = (r.stderr or r.stdout or "").strip().splitlines()
        tail = tail[-1][:200] if tail else "unknown error"
        if attempt < len(delays):
            d = delays[attempt]
            log(f"pull failed (attempt {attempt + 1}), retry in {d}s: {tail}")
            time.sleep(d)
    raise RuntimeError(f"docker pull failed after retries: {tail}")


def setup_node(cfg):
    """One-time: download node, extract under tmp_root, npm-install pi there.

    The extracted dir is produced entirely on the host (linux-x64 == the
    containers' platform) and bind-mounted read-only into every container,
    so no per-task npm install and no writes into the container layer.
    """
    tmp_root = Path(cfg["tmp_root"])
    ver = cfg["node_version"]
    node_dir = tmp_root / f"node-v{ver}"
    pi_bin = node_dir / "bin" / "pi"
    if pi_bin.exists():
        return node_dir
    tmp_root.mkdir(parents=True, exist_ok=True)
    tgz = tmp_root / f"node-v{ver}-linux-x64.tar.xz"
    legacy_cache = HERE.parent / "trajectory-gen" / "cache" / tgz.name
    if not tgz.exists() and legacy_cache.exists():
        log(f"reusing cached tarball {legacy_cache}")
        shutil.copy2(legacy_cache, tgz)
    if not tgz.exists():
        url = NODE_DIST.format(v=ver)
        log(f"downloading {url}")
        sh(["curl", "-fL", "--retry", "3", "--retry-delay", "2", "-o", str(tgz), url])
    log(f"extracting node {ver} under {tmp_root}")
    extracted = tmp_root / f"node-v{ver}-linux-x64"
    if not node_dir.exists():
        sh(["tar", "-xJf", str(tgz), "-C", str(tmp_root)])
        extracted.rename(node_dir)
    env = dict(
        os.environ,
        HOME=str(tmp_root / "npm-home"),
        npm_config_cache=str(tmp_root / "npm-cache"),
        TMPDIR=str(tmp_root),
    )
    log(f"installing pi {cfg['pi_version']} into {node_dir}")
    sh(
        [
            str(node_dir / "bin" / "npm"),
            "install",
            "-g",
            "--prefix",
            str(node_dir),
            "--no-fund",
            "--no-audit",
            f"@earendil-works/pi-coding-agent@{cfg['pi_version']}",
        ],
        env=env,
    )
    sh_out([str(pi_bin), "--version"])
    return node_dir


def resolve_thinking(cfg):
    # Third-party OpenAI-compatible models default to no thinking (their
    # reasoning controls vary); built-in providers to medium.
    if cfg.get("thinking") is None:
        return "off" if cfg.get("base_url") else "medium"
    return cfg["thinking"]


def build_prompt(entry):
    """Render the prompt from docs/task.md plus the registry prompt_notes.

    Non-empty notes get exactly one blank line before the '# Task' header
    (the notes value carries its own trailing newline); empty notes add
    nothing — the template's newline already separates the lines.
    """
    task_md = (TOOLATHLON / "tasks" / entry["task_dir"] / "docs" / "task.md").read_text()
    notes = entry.get("prompt_notes") or ""
    return PROMPT_TEMPLATE.format(
        prompt_notes=notes + "\n" if notes else "",
        task_md=task_md,
    )


def prepare_workdir(cfg, entry, work_dir):
    """Create the per-task workdir (bind-mounted at /work)."""
    (work_dir / "sessions").mkdir(parents=True, exist_ok=True)
    if cfg["trace"]["enabled"]:
        # the in-container tracer writes here (OSW_TRACE_DIR=/work/trace)
        (work_dir / "trace").mkdir(parents=True, exist_ok=True)
    (work_dir / "prompt.md").write_text(build_prompt(entry))
    if cfg.get("base_url"):
        agent_dir = work_dir / "pi-home" / "agent"
        agent_dir.mkdir(parents=True, exist_ok=True)
        model = {
            "id": cfg["model"],
            "reasoning": bool(cfg.get("reasoning", False)),
            "contextWindow": int(cfg.get("context_window", 128000)),
            "maxTokens": int(cfg.get("max_tokens", 16384)),
        }
        provider = {
            "baseUrl": cfg["base_url"],
            "api": "openai-completions",
            "models": [model],
        }
        if cfg.get("compat"):
            provider["compat"] = cfg["compat"]
        doc = {"providers": {cfg["provider"]: provider}}
        (agent_dir / "models.json").write_text(json.dumps(doc, indent=2))


def run_seeder(cfg, task, ws_dir):
    """Seed the agent workspace host-side via seed_workspace.py.

    Returns the seeder's one-line JSON summary; a non-zero exit raises
    (the seeder's stderr carries the reason).
    """
    r = subprocess.run(
        [sys.executable, str(SEEDER), task, "--out", str(ws_dir)],
        capture_output=True,
        text=True,
        timeout=600,
    )
    if r.returncode != 0:
        raise RuntimeError(
            f"seeder failed ({r.returncode}): {(r.stderr or r.stdout).strip()[-500:]}"
        )
    return json.loads(r.stdout)


TRACER_PY = (
    "PY=python3; [ -x /opt/py312/bin/python3 ] && PY=/opt/py312/bin/python3; "
    "exec $PY /opt/osw_trace.py"
)


def tracer_start(cfg, cname, work_dir):
    """Start osw_trace inside the container; True once events.jsonl appears.

    The tracer needs CAP_SYS_ADMIN (fanotify mount marks) — added at docker
    run time when tracing is enabled. Failure is non-fatal: the task falls
    back to the session-only conversion (meta records trace_error).
    """
    t = cfg["trace"]
    args = ["run"]
    for p in t["include"]:
        args += ["--include", p]
    for p in t["exclude"]:
        args += ["--exclude", p]
    args += ["--shadow-max-bytes", str(int(t["shadow_max_mb"]) << 20)]
    args += ["--shadow-budget-bytes", str(int(t["shadow_budget_mb"]) << 20)]
    sh(["docker", "cp", str(TRACER), f"{cname}:/opt/osw_trace.py"])
    inner = f"{TRACER_PY} {shlex.join(args)}"
    subprocess.run(
        ["docker", "exec", "-d", "-e", "OSW_TRACE_DIR=/work/trace", cname,
         "sh", "-c", inner],
        check=True, capture_output=True,
    )
    events = work_dir / "trace" / "events.jsonl"
    for _ in range(50):
        if events.exists():
            return True
        time.sleep(0.1)
    return False


def tracer_mark(work_dir, label):
    """Append a phase mark from the host (same clock as the container)."""
    events = work_dir / "trace" / "events.jsonl"
    with open(events, "a") as f:
        f.write(json.dumps({"ts": time.time(), "kind": "mark", "label": label}) + "\n")


def tracer_stop(cname):
    """SIGTERM the tracer (it flushes its aggregates on exit)."""
    subprocess.run(
        ["docker", "exec", cname, "pkill", "-TERM", "-f", "osw_trace.py"],
        check=False, capture_output=True,
    )
    for _ in range(50):
        r = subprocess.run(
            ["docker", "exec", cname, "pgrep", "-f", "osw_trace.py"],
            check=False, capture_output=True,
        )
        if r.returncode != 0:
            return
        time.sleep(0.2)


def run_task(cfg, task, entry, out_dir, node_dir):
    """Run pi for one task. Returns a meta dict (never raises)."""
    image = cfg["_image"]
    meta = {
        "task": task,
        "provider": cfg["provider"],
        "model": cfg["model"],
        "thinking": resolve_thinking(cfg),
        "image": image,
        "image_digest": cfg.get("_image_digest", ""),
        "status": "failed",
    }
    cname = f"trajgen-ta-{task}-{os.getpid()}"
    work_dir = Path(cfg["tmp_root"]) / f"work-{task}"
    ws_dir = Path(cfg["tmp_root"]) / f"ws-{task}"
    started = time.time()
    try:
        check_disk(cfg)
        if work_dir.exists():
            shutil.rmtree(work_dir)
        if ws_dir.exists():
            shutil.rmtree(ws_dir)
        prepare_workdir(cfg, entry, work_dir)
        run_seeder(cfg, task, ws_dir)

        # --network host: bridge egress is not guaranteed on every host
        # (LLM API must be reachable from inside). --entrypoint '' is
        # defensive: the image's default entrypoint is unknown, sleep
        # must be the command. The seeded workspace is mounted writable
        # at /workspace; everything pi writes lands in /work (tmp_root).
        sh(
            [
                "docker",
                "run",
                "-d",
                "--name",
                cname,
                "--network",
                "host",
                "--entrypoint",
                "",
                "-v",
                f"{node_dir}:/opt/node:ro",
                "-v",
                f"{work_dir}:/work",
                "-v",
                f"{ws_dir}:/workspace",
            ]
            + (["--cap-add", "SYS_ADMIN"] if cfg["trace"]["enabled"] else [])
            + [
                image,
                "sleep",
                "infinity",
            ]
        )
        try:
            tracing = False
            if cfg["trace"]["enabled"]:
                try:
                    tracing = tracer_start(cfg, cname, work_dir)
                except Exception as e:  # noqa: BLE001 — trace loss must not fail the task
                    meta["trace_error"] = f"tracer start raised: {e}"
                if not tracing:
                    meta.setdefault(
                        "trace_error",
                        "tracer did not start (no events.jsonl); fell back to session-only conversion",
                    )
                    log(f"[{task}] WARNING: {meta['trace_error']}")
            if tracing:
                tracer_mark(work_dir, "agent_start")
            thinking = meta["thinking"]
            pi_cmd = (
                "export PATH=/opt/node/bin:$PATH && "
                "cd /workspace && "
                'pi -p "$(cat /work/prompt.md)" '
                f"--provider {cfg['provider']} --model {cfg['model']} "
                f"--api-key \"$PI_TRAJ_KEY\" --thinking {thinking} "
                "--session-dir /work/sessions "
                "--no-extensions --no-skills --no-prompt-templates --no-context-files"
            )
            log(f"[{task}] running pi ({cfg['provider']}/{cfg['model']})")
            t0 = time.time()
            timed_out = False
            pi_rc = None
            try:
                # check=False: a nonzero pi exit (API error mid-run, rate
                # limit) must not discard a salvaged session file
                pi_rc = subprocess.run(
                    [
                        "docker",
                        "exec",
                        "-e",
                        f"PI_TRAJ_KEY={cfg['_api_key']}",
                        "-e",
                        "HOME=/work/pi-home",
                        "-e",
                        "PI_CODING_AGENT_DIR=/work/pi-home/agent",
                        "-e",
                        "PI_SKIP_VERSION_CHECK=1",
                        "-e",
                        "PI_OFFLINE=1",
                        cname,
                        "sh",
                        "-c",
                        pi_cmd,
                    ],
                    timeout=int(cfg.get("max_minutes_per_task", 45)) * 60,
                ).returncode
            except subprocess.TimeoutExpired:
                timed_out = True
                log(f"[{task}] TIMEOUT — killing pi, salvaging session")
                sh(
                    ["docker", "exec", cname, "pkill", "-f", "pi-coding-agent"],
                    check=False,
                    capture_output=True,
                )
                time.sleep(5)
            meta["generation_seconds"] = round(time.time() - t0, 1)
            meta["timed_out"] = timed_out
            meta["pi_exit_code"] = pi_rc

            if tracing:
                tracer_mark(work_dir, "agent_end")
                tracer_stop(cname)

            # pi runs as root in the container; make /work and the agent
            # workspace host-owned again so cleanup and reads work.
            sh(
                [
                    "docker",
                    "exec",
                    cname,
                    "chown",
                    "-R",
                    f"{os.getuid()}:{os.getgid()}",
                    "/work",
                    "/workspace",
                ],
                check=False,
                capture_output=True,
            )

            sess_out = out_dir / task / "sessions"
            sess_out.mkdir(parents=True, exist_ok=True)
            sessions = list((work_dir / "sessions").rglob("*.jsonl"))
            if not sessions:
                meta["error"] = "no session file produced"
                return meta
            for s in sessions:
                shutil.copy2(s, sess_out / s.name)
            session = max(sessions, key=lambda p: p.stat().st_mtime)
            meta["session_file"] = session.name

            steps_file = out_dir / f"{task}.steps.jsonl"
            conv_args = [sys.executable]
            if tracing:
                conv_args += [
                    str(MERGE_CONVERTER), str(session),
                    "--trace", str(work_dir / "trace"),
                ]
            else:
                conv_args += [str(CONVERTER), str(session)]
            if not cfg.get("include_readonly", True):
                conv_args.append("--drop-readonly")
            conv_args += ["--out", str(steps_file)]
            conv = subprocess.run(conv_args, capture_output=True, text=True)
            if conv.returncode != 0:
                meta["error"] = f"converter failed: {conv.stderr[:500]}"
                return meta
            meta["steps_stats"] = json.loads(conv.stderr)
            meta["steps_file"] = steps_file.name
            if tracing:
                meta["trace_enabled"] = True
                # the raw event stream is the full-fidelity I/O record; the
                # shadow store is not kept (its content is merged into steps)
                shutil.copy2(
                    work_dir / "trace" / "events.jsonl",
                    out_dir / task / "trace-events.jsonl",
                )
            # keep the exact prompt alongside the artifacts
            shutil.copy2(work_dir / "prompt.md", out_dir / f"{task}.prompt.md")
            if meta["steps_stats"]["n_steps"] == 0:
                meta["error"] = f"empty trajectory (pi_exit_code {pi_rc})"
                return meta
            meta["status"] = "ok" if not timed_out else "timed_out"
            return meta
        finally:
            sh(["docker", "rm", "-f", cname], check=False, capture_output=True)
            shutil.rmtree(work_dir, ignore_errors=True)
            if cfg.get("keep_workspaces") and ws_dir.exists():
                kept = out_dir / task / "workspace"
                kept.parent.mkdir(parents=True, exist_ok=True)
                if kept.exists():
                    shutil.rmtree(kept)
                shutil.move(str(ws_dir), str(kept))
            else:
                shutil.rmtree(ws_dir, ignore_errors=True)
    except Exception as e:  # noqa: BLE001 — per-task failure must not kill the run
        meta["error"] = f"{type(e).__name__}: {e}"
        if isinstance(e, subprocess.CalledProcessError):
            meta["error"] += f" stdout={e.stdout} stderr={e.stderr}" if e.stderr else ""
        return meta
    finally:
        meta["wall_seconds_total"] = round(time.time() - started, 1)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--config", required=True)
    ap.add_argument("--only", help="comma-separated task names to run")
    ap.add_argument(
        "--dry-run",
        action="store_true",
        help="list tasks with a seeded-workspace preview and check image "
        "availability; do not run",
    )
    args = ap.parse_args()

    if args.dry_run:
        cfg = json.loads(Path(args.config).read_text())
        cfg.setdefault("tmp_root", "/mnt/disk/tmp/toolathlon-gen")
    else:
        cfg = load_config(args.config)
        cfg["_docker_root"] = docker_root()
    # Both paths write real files (seeded workspaces) under tmp_root —
    # process-wide: no temp file of this driver lands in /tmp either.
    Path(cfg["tmp_root"]).mkdir(parents=True, exist_ok=True)
    os.environ["TMPDIR"] = cfg["tmp_root"]

    reg = load_registry()
    tasks = load_tasks(cfg, reg)
    if args.only:
        keep = set(args.only.split(","))
        tasks = [t for t in tasks if t[0] in keep]
    image = reg["image"]

    if args.dry_run:
        dry_root = Path(cfg["tmp_root"]) / f"dryrun-{os.getpid()}"
        for task, _ in tasks:
            try:
                s = run_seeder(cfg, task, dry_root / f"ws-{task}")
                print(
                    f"{task}\tfiles={s['files']} bytes={s['bytes']}"
                    f"\tpreprocess={s['preprocess']}"
                    f"\tseed_extra={s['seed_extra'] or '-'}"
                )
            except Exception as e:  # noqa: BLE001 — dry run reports, never dies
                print(f"{task}\tSEED FAILED: {e}")
            finally:
                shutil.rmtree(dry_root, ignore_errors=True)
        try:
            rc = subprocess.run(
                ["docker", "manifest", "inspect", image],
                capture_output=True,
                timeout=120,
            ).returncode
            state = "pullable" if rc == 0 else "NOT FOUND (or docker hub auth missing)"
        except Exception:  # noqa: BLE001 — docker may be absent or offline
            state = "unknown"
        print(f"image\t{image}\t{state}")
        return

    run_id = cfg.get("run_id") or time.strftime("%Y%m%d-%H%M%S")
    out_dir = HERE / cfg.get("workdir", "out") / run_id
    out_dir.mkdir(parents=True, exist_ok=True)
    node_dir = setup_node(cfg)

    check_disk(cfg)
    if not subprocess.run(
        ["docker", "image", "inspect", image], capture_output=True
    ).returncode == 0:
        log(f"pulling {image}")
        pull_with_retry(cfg, image)
    cfg["_image"] = image
    cfg["_image_digest"] = sh_out(
        ["docker", "image", "inspect", image, "--format", "{{json .RepoDigests}}"]
    ).strip()

    snapshot = {k: v for k, v in cfg.items() if not k.startswith("_")}
    snapshot["api_key"] = "<redacted>"
    snapshot["run_id"] = run_id
    (out_dir / "gen-config.snapshot.json").write_text(json.dumps(snapshot, indent=2))

    metas = []
    workers = int(cfg.get("concurrency", 1))
    log(f"running {len(tasks)} tasks with concurrency {workers}")
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futs = {
            pool.submit(run_task, cfg, task, entry, out_dir, node_dir): task
            for task, entry in tasks
        }
        for fut in as_completed(futs):
            task = futs[fut]
            meta = fut.result()
            metas.append(meta)
            (out_dir / f"{task}.meta.json").write_text(json.dumps(meta, indent=2))
            log(
                f"[{task}] -> {meta['status']}"
                f"  ({len(metas)}/{len(tasks)})"
            )
    # One shared image: pruning (off by default) only after every task is
    # done — a per-task rmi would break concurrent runs.
    if cfg.get("prune_image_after_run"):
        log(f"pruning {image}")
        sh(["docker", "rmi", image], check=False, capture_output=True)
    ok = sum(1 for m in metas if m["status"] != "failed")
    log(f"done: {ok}/{len(metas)} succeeded; artifacts in {out_dir}")
    if ok < len(metas):
        sys.exit(1)


if __name__ == "__main__":
    main()
