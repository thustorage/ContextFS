#!/usr/bin/env python3
"""Trajectory generation driver: run pi inside SWE-bench instance containers.

One-time, online step (LLM API + image pulls) producing the frozen replay
artifact. No measured evaluation run ever calls this.

Run with the SWE-bench venv python (needs `datasets`):
    benchmarks/SWE-bench/.venv/bin/python benchmarks/trajectory-gen/generate.py \
        --config benchmarks/trajectory-gen/gen-config.json

Disk layout (host rule: NOTHING touches /tmp; all temp under tmp_root):
  <tmp_root>/node-v<ver>.tar.xz   node tarball cache
  <tmp_root>/node-v<ver>/         extracted node + pinned pi (one-time setup,
                                  bind-mounted read-only at /opt/node)
  <tmp_root>/npm-cache/           npm cache for the one-time setup
  <tmp_root>/i-<iid>/             per-instance workdir, bind-mounted at /work:
      prompt.md, pi-home/models.json, sessions/   (removed after the run)

Per instance the driver:
  1. pulls swebench/sweb.eval.<arch>.<iid>:latest (iid lowercased, __ -> _1776_),
  2. starts it with the shared node dir and the instance workdir mounted,
  3. optionally starts the fs/exec tracer inside the container
     (config "trace": osworld-gen/guest/osw_trace.py, writing to /work/trace),
     marks agent_start/agent_end around the pi run,
  4. runs pi headless in /testbed on the instance problem statement,
  5. copies the pi session out, converts it to <iid>.steps.jsonl — merged
     with the trace when tracing is on (session_trace_to_replay.py),
  6. writes <iid>.meta.json, removes the workdir, prunes the image
     (config: prune_images_after_run).
"""
import argparse
import json
import os
import shlex
import shutil
import subprocess
import sys
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

HERE = Path(__file__).resolve().parent
CONVERTER = HERE / "pi_session_to_replay.py"
MERGE_CONVERTER = HERE / "session_trace_to_replay.py"
TRACER = HERE.parent / "osworld-gen" / "guest" / "osw_trace.py"
NODE_DIST = "https://nodejs.org/dist/v{v}/node-v{v}-linux-x64.tar.xz"

PROMPT_TEMPLATE = """You are an autonomous software engineer working in /testbed, a checkout of {repo} at the base commit of the GitHub issue below. The conda environment for this repository is already installed and on PATH.

Resolve the issue by editing the code in /testbed. Investigate the codebase, reproduce the problem if useful, implement a fix, and run the relevant tests to verify it. Do not git commit or git stash your changes. When you are confident the issue is resolved, stop.

# Issue

{problem_statement}
"""


def log(msg):
    print(f"[trajgen {time.strftime('%H:%M:%S')}] {msg}", flush=True)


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
    cfg.setdefault("tmp_root", "/mnt/disk/tmp/trajgen")
    cfg.setdefault("prune_images_after_run", True)
    cfg.setdefault("min_free_gb", 10)
    cfg.setdefault("include_readonly", True)
    cfg.setdefault("resume", True)
    trace = cfg.setdefault("trace", {})
    trace.setdefault("enabled", False)
    trace.setdefault("include", ["/testbed", "/opt/miniconda3", "/root", "/usr/local"])
    trace.setdefault("exclude", ["/testbed/.git", "/work", "/opt/miniconda3/pkgs",
                                 "/root/.cache"])
    trace.setdefault("shadow_max_mb", 16)
    trace.setdefault("shadow_budget_mb", 4096)
    return cfg


def load_instances(cfg):
    from datasets import load_dataset

    ds = load_dataset(cfg["dataset"], split=cfg.get("dataset_split", "test"))
    by_id = {r["instance_id"]: r for r in ds}
    wanted = cfg.get("instances") or []
    if not wanted:
        # Default: instance_count ids spread across repos (round-robin over
        # repo groups) so the sample is not one repo's worth of trajectories.
        n = int(cfg.get("instance_count", 8))
        by_repo = {}
        for iid in sorted(by_id):
            by_repo.setdefault(by_id[iid]["repo"], []).append(iid)
        repos = sorted(by_repo)
        i = 0
        while len(wanted) < n and any(by_repo[r] for r in repos):
            repo = repos[i % len(repos)]
            if by_repo[repo]:
                wanted.append(by_repo[repo].pop(0))
            i += 1
    missing = [i for i in wanted if i not in by_id]
    if missing:
        raise SystemExit(f"instances not in {cfg['dataset']}: {missing}")
    return [by_id[i] for i in wanted]


def image_name(cfg, iid):
    arch = cfg.get("arch", "x86_64")
    hub_id = iid.lower().replace("__", "_1776_")
    return f"swebench/sweb.eval.{arch}.{hub_id}:latest"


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


def pull_with_retry(cfg, iid, image):
    """docker pull with bounded backoff (Docker Hub rate limits, flakes)."""
    delays = [60, 300, 900]
    tail = ""
    for attempt in range(len(delays) + 1):
        r = subprocess.run(["docker", "pull", image], capture_output=True, text=True)
        if r.returncode == 0:
            if attempt:
                log(f"[{iid}] pull succeeded on attempt {attempt + 1}")
            return
        tail = (r.stderr or r.stdout or "").strip().splitlines()
        tail = tail[-1][:200] if tail else "unknown error"
        if attempt < len(delays):
            d = delays[attempt]
            log(f"[{iid}] pull failed (attempt {attempt + 1}), retry in {d}s: {tail}")
            time.sleep(d)
    raise RuntimeError(f"docker pull failed after retries: {tail}")


def setup_node(cfg):
    """One-time: download node, extract under tmp_root, npm-install pi there.

    The extracted dir is produced entirely on the host (linux-x64 == the
    containers' platform) and bind-mounted read-only into every container,
    so no per-instance npm install and no writes into the container layer.
    """
    tmp_root = Path(cfg["tmp_root"])
    ver = cfg["node_version"]
    node_dir = tmp_root / f"node-v{ver}"
    pi_bin = node_dir / "bin" / "pi"
    if pi_bin.exists():
        return node_dir
    tmp_root.mkdir(parents=True, exist_ok=True)
    tgz = tmp_root / f"node-v{ver}-linux-x64.tar.xz"
    legacy_cache = HERE / "cache" / tgz.name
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


def sanitize(iid):
    return iid.lower().replace("__", "-").replace("_", "-")


def force_rmtree(path, image):
    """rmtree that survives root-owned debris from killed container runs:
    falls back to deleting through a throwaway root container (the instance
    image is always local by the time this is called)."""
    try:
        shutil.rmtree(path)
        return
    except PermissionError:
        pass
    parent, name = str(path.parent), path.name
    subprocess.run(
        ["docker", "run", "--rm", "-v", f"{parent}:/rm", image,
         "rm", "-rf", f"/rm/{name}"],
        check=False, capture_output=True,
    )
    shutil.rmtree(path, ignore_errors=True)


def prepare_workdir(cfg, inst, inst_dir):
    """Create the per-instance workdir (bind-mounted at /work)."""
    (inst_dir / "sessions").mkdir(parents=True, exist_ok=True)
    if cfg["trace"]["enabled"]:
        # the in-container tracer writes here (OSW_TRACE_DIR=/work/trace)
        (inst_dir / "trace").mkdir(parents=True, exist_ok=True)
    prompt = PROMPT_TEMPLATE.format(
        repo=inst["repo"], problem_statement=inst["problem_statement"]
    )
    (inst_dir / "prompt.md").write_text(prompt)
    if cfg.get("base_url"):
        agent_dir = inst_dir / "pi-home" / "agent"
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


TRACER_PY = (
    "PY=python3; [ -x /opt/miniconda3/bin/python3 ] && PY=/opt/miniconda3/bin/python3; "
    "exec $PY /opt/osw_trace.py"
)


def tracer_start(cfg, cname, inst_dir):
    """Start osw_trace inside the container; True once events.jsonl appears.

    The tracer needs CAP_SYS_ADMIN (fanotify mount marks) — added at docker
    run time when tracing is enabled. Failure is non-fatal: the instance
    falls back to the session-only conversion (meta records trace_error).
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
    events = inst_dir / "trace" / "events.jsonl"
    for _ in range(50):
        if events.exists():
            return True
        time.sleep(0.1)
    return False


def tracer_mark(inst_dir, label):
    """Append a phase mark from the host (same clock as the container)."""
    events = inst_dir / "trace" / "events.jsonl"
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


def run_instance(cfg, inst, out_dir, node_dir):
    """Run pi for one instance. Returns a meta dict (never raises)."""
    iid = inst["instance_id"]
    image = image_name(cfg, iid)
    meta = {
        "instance_id": iid,
        "repo": inst["repo"],
        "base_commit": inst["base_commit"],
        "dataset": cfg["dataset"],
        "image": image,
        "provider": cfg["provider"],
        "model": cfg["model"],
        "thinking": cfg.get("thinking") or ("off" if cfg.get("base_url") else "medium"),
        "status": "failed",
    }
    tag = sanitize(iid)
    cname = f"trajgen-{tag}-{os.getpid()}"
    inst_dir = Path(cfg["tmp_root"]) / f"i-{tag}"
    started = time.time()
    try:
        check_disk(cfg)
        if not subprocess.run(
            ["docker", "image", "inspect", image], capture_output=True
        ).returncode == 0:
            log(f"[{iid}] pulling {image}")
            pull_with_retry(cfg, iid, image)
        meta["image_digest"] = sh_out(
            ["docker", "image", "inspect", image, "--format", "{{json .RepoDigests}}"]
        ).strip()

        if inst_dir.exists():
            force_rmtree(inst_dir, image)
        prepare_workdir(cfg, inst, inst_dir)

        # --network host: bridge egress is not guaranteed on every host
        # (LLM API must be reachable from inside). The shared node dir is
        # read-only; everything pi writes lands in /work (tmp_root).
        run_args = [
            "docker",
            "run",
            "-d",
            "--name",
            cname,
            "--network",
            "host",
            "-v",
            f"{node_dir}:/opt/node:ro",
            "-v",
            f"{inst_dir}:/work",
        ]
        if cfg["trace"]["enabled"]:
            # fanotify mount marks need CAP_SYS_ADMIN
            run_args += ["--cap-add", "SYS_ADMIN"]
        run_args += [image, "sleep", "infinity"]
        sh(run_args)
        try:
            tracing = False
            if cfg["trace"]["enabled"]:
                try:
                    tracing = tracer_start(cfg, cname, inst_dir)
                except Exception as e:  # noqa: BLE001 — trace loss must not fail the instance
                    meta["trace_error"] = f"tracer start raised: {e}"
                if not tracing:
                    meta.setdefault(
                        "trace_error",
                        "tracer did not start (no events.jsonl); fell back to session-only conversion",
                    )
                    log(f"[{iid}] WARNING: {meta['trace_error']}")
            if tracing:
                tracer_mark(inst_dir, "agent_start")
            thinking = cfg.get("thinking")
            if thinking is None:
                # Third-party OpenAI-compatible models default to no thinking
                # (their reasoning controls vary); built-in providers to medium.
                thinking = "off" if cfg.get("base_url") else "medium"
            pi_cmd = (
                # testbed conda env first (repo deps), then node; image PATH last
                "export PATH=/opt/node/bin:/opt/miniconda3/envs/testbed/bin:$PATH && "
                "cd /testbed && "
                'pi -p "$(cat /work/prompt.md)" '
                f"--provider {cfg['provider']} --model {cfg['model']} "
                f"--api-key \"$PI_TRAJ_KEY\" --thinking {thinking} "
                "--session-dir /work/sessions "
                "--no-extensions --no-skills --no-prompt-templates --no-context-files"
            )
            log(f"[{iid}] running pi ({cfg['provider']}/{cfg['model']})")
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
                    timeout=int(cfg.get("max_minutes_per_instance", 45)) * 60,
                ).returncode
            except subprocess.TimeoutExpired:
                timed_out = True
                log(f"[{iid}] TIMEOUT — killing pi, salvaging session")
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
                tracer_mark(inst_dir, "agent_end")
                tracer_stop(cname)

            # pi runs as root (edits root-owned /testbed + conda env); make
            # the workdir host-owned again so cleanup and reads work.
            sh(
                [
                    "docker",
                    "exec",
                    cname,
                    "chown",
                    "-R",
                    f"{os.getuid()}:{os.getgid()}",
                    "/work",
                ],
                check=False,
                capture_output=True,
            )

            sess_out = out_dir / iid / "sessions"
            sess_out.mkdir(parents=True, exist_ok=True)
            sessions = list((inst_dir / "sessions").rglob("*.jsonl"))
            if not sessions:
                meta["error"] = "no session file produced"
                return meta
            for s in sessions:
                shutil.copy2(s, sess_out / s.name)
            session = max(sessions, key=lambda p: p.stat().st_mtime)
            meta["session_file"] = session.name

            steps_file = out_dir / f"{iid}.steps.jsonl"
            conv_args = [sys.executable]
            if tracing:
                conv_args += [
                    str(MERGE_CONVERTER), str(session),
                    "--trace", str(inst_dir / "trace"),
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
                    inst_dir / "trace" / "events.jsonl",
                    out_dir / iid / "trace-events.jsonl",
                )
            # keep the exact prompt alongside the artifacts
            shutil.copy2(inst_dir / "prompt.md", out_dir / f"{iid}.prompt.md")
            workload = sum(
                meta["steps_stats"].get(k, 0)
                for k in ("n_exec", "n_write", "n_edit", "n_read")
            )
            if workload == 0:
                meta["error"] = f"empty trajectory (pi_exit_code {pi_rc})"
                return meta
            meta["status"] = "ok" if not timed_out else "timed_out"
            return meta
        finally:
            sh(["docker", "rm", "-f", cname], check=False, capture_output=True)
            force_rmtree(inst_dir, image)
            if cfg["prune_images_after_run"]:
                sh(["docker", "rmi", image], check=False, capture_output=True)
    except Exception as e:  # noqa: BLE001 — per-instance failure must not kill the run
        meta["error"] = f"{type(e).__name__}: {e}"
        if isinstance(e, subprocess.CalledProcessError):
            meta["error"] += f" stdout={e.stdout} stderr={e.stderr}" if e.stderr else ""
        return meta
    finally:
        meta["wall_seconds_total"] = round(time.time() - started, 1)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--config", required=True)
    ap.add_argument("--only", help="comma-separated instance ids to run")
    ap.add_argument(
        "--dry-run",
        action="store_true",
        help="list instances and check image availability; do not run",
    )
    args = ap.parse_args()

    if args.dry_run:
        cfg = json.loads(Path(args.config).read_text())
        cfg.setdefault("tmp_root", "/mnt/disk/tmp/trajgen")
    else:
        cfg = load_config(args.config)
        Path(cfg["tmp_root"]).mkdir(parents=True, exist_ok=True)
        # process-wide: no temp file of this driver lands in /tmp either
        os.environ["TMPDIR"] = cfg["tmp_root"]
        cfg["_docker_root"] = docker_root()
    instances = load_instances(cfg)
    if args.only:
        keep = set(args.only.split(","))
        instances = [i for i in instances if i["instance_id"] in keep]

    if args.dry_run:
        for inst in instances:
            image = image_name(cfg, inst["instance_id"])
            rc = subprocess.run(
                ["docker", "manifest", "inspect", image],
                capture_output=True,
            ).returncode
            state = "pullable" if rc == 0 else "NOT FOUND (or docker hub auth missing)"
            print(f"{inst['instance_id']}\t{inst['repo']}\t{image}\t{state}")
        return

    run_id = cfg.get("run_id") or time.strftime("%Y%m%d-%H%M%S")
    out_dir = HERE / cfg.get("workdir", "out") / run_id
    out_dir.mkdir(parents=True, exist_ok=True)
    if cfg.get("resume", True):
        done = set()
        for m in out_dir.glob("*.meta.json"):
            try:
                em = json.loads(m.read_text())
            except (OSError, json.JSONDecodeError):
                continue
            if em.get("status") in ("ok", "timed_out"):
                done.add(em.get("instance_id"))
        if done:
            instances = [i for i in instances if i["instance_id"] not in done]
            log(f"resume: skipping {len(done)} completed instances in {out_dir}")
    node_dir = setup_node(cfg)

    snapshot = {k: v for k, v in cfg.items() if not k.startswith("_")}
    snapshot["api_key"] = "<redacted>"
    snapshot["run_id"] = run_id
    (out_dir / "gen-config.snapshot.json").write_text(json.dumps(snapshot, indent=2))

    metas = []
    workers = int(cfg.get("concurrency", 1))
    log(f"running {len(instances)} instances with concurrency {workers}")
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futs = {
            pool.submit(run_instance, cfg, inst, out_dir, node_dir): inst
            for inst in instances
        }
        for fut in as_completed(futs):
            inst = futs[fut]
            meta = fut.result()
            metas.append(meta)
            (out_dir / f"{inst['instance_id']}.meta.json").write_text(
                json.dumps(meta, indent=2)
            )
            log(
                f"[{inst['instance_id']}] -> {meta['status']}"
                f"  ({len(metas)}/{len(instances)})"
            )
    ok = sum(1 for m in metas if m["status"] != "failed")
    log(f"done: {ok}/{len(metas)} succeeded; artifacts in {out_dir}")
    if ok < len(metas):
        sys.exit(1)


if __name__ == "__main__":
    main()
