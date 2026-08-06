#!/usr/bin/env python3
"""Trajectory generation driver: run pi inside SWE-bench instance containers.

One-time, online step (LLM API + image pulls) producing the frozen replay
artifact. No measured evaluation run ever calls this.

Run with the SWE-bench venv python (needs `datasets`):
    benchmarks/SWE-bench/.venv/bin/python benchmarks/trajectory-gen/generate.py \
        --config benchmarks/trajectory-gen/gen-config.json

Per instance the driver:
  1. pulls swebench/sweb.eval.<arch>.<iid>:latest (iid lowercased, __ -> _1776_),
  2. starts it, copies a pinned node tarball in, npm-installs the pinned pi CLI,
  3. runs pi headless in /testbed on the instance problem statement,
  4. extracts the pi session file and converts it to <iid>.steps.jsonl,
  5. writes <iid>.meta.json (provenance + generation stats).
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
CONVERTER = HERE / "pi_session_to_replay.py"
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


def ensure_node_tarball(cfg, cache_dir):
    ver = cfg["node_version"]
    tgz = cache_dir / f"node-v{ver}-linux-x64.tar.xz"
    if not tgz.exists():
        url = NODE_DIST.format(v=ver)
        log(f"downloading {url}")
        urllib.request.urlretrieve(url, tgz)
    return tgz


def write_models_json(cfg, cname):
    """Write a custom-provider models.json into the container's pi config dir.

    Only when base_url is set (third-party OpenAI-compatible endpoint). The
    API key is NOT written to disk: auth comes from the CLI --api-key flag.
    """
    if not cfg.get("base_url"):
        return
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
    sh(["docker", "exec", cname, "mkdir", "-p", "/tmp/pi-home/agent"])
    with tempfile.NamedTemporaryFile(
        mode="w", suffix=".json", prefix="trajgen-models-", delete=False
    ) as f:
        json.dump(doc, f, indent=2)
        tmp = f.name
    try:
        sh(["docker", "cp", tmp, f"{cname}:/tmp/pi-home/agent/models.json"])
    finally:
        os.unlink(tmp)


def run_instance(cfg, inst, out_dir, node_tgz):
    """Run pi for one instance. Returns a meta dict (never raises)."""
    iid = inst["instance_id"]
    image = image_name(cfg, iid)
    meta = {
        "instance_id": iid,
        "repo": inst["repo"],
        "base_commit": inst["base_commit"],
        "dataset": cfg["dataset"],
        "image": image,
        "status": "failed",
    }
    cname = f"trajgen-{iid.lower().replace('__', '-').replace('_', '-')}-{os.getpid()}"
    started = time.time()
    try:
        if not subprocess.run(
            ["docker", "image", "inspect", image], capture_output=True
        ).returncode == 0:
            log(f"[{iid}] pulling {image}")
            sh(["docker", "pull", image])
        meta["image_digest"] = sh_out(
            ["docker", "image", "inspect", image, "--format", "{{json .RepoDigests}}"]
        ).strip()

        # --network host: bridge egress is not guaranteed on every host
        # (npm registry + LLM API must be reachable from inside), and the
        # container runs a trusted official image for a one-shot local job.
        sh(["docker", "run", "-d", "--name", cname, "--network", "host",
            image, "sleep", "infinity"])
        try:
            sh(["docker", "cp", str(node_tgz), f"{cname}:/tmp/node.tar.xz"])
            sh(
                [
                    "docker",
                    "exec",
                    cname,
                    "sh",
                    "-c",
                    "mkdir -p /opt/node /out /tmp/pi-home && "
                    "tar -xJf /tmp/node.tar.xz -C /opt/node --strip-components=1",
                ]
            )
            log(f"[{iid}] installing pi {cfg['pi_version']}")
            sh(
                [
                    "docker",
                    "exec",
                    "-e",
                    "HOME=/root",
                    cname,
                    "sh",
                    "-c",
                    "export PATH=/opt/node/bin:$PATH && npm install -g --no-fund "
                    f"--no-audit @earendil-works/pi-coding-agent@{cfg['pi_version']}",
                ]
            )

            write_models_json(cfg, cname)

            prompt = PROMPT_TEMPLATE.format(
                repo=inst["repo"], problem_statement=inst["problem_statement"]
            )
            prompt_file = out_dir / f"{iid}.prompt.md"
            prompt_file.write_text(prompt)
            sh(["docker", "cp", str(prompt_file), f"{cname}:/tmp/prompt.md"])

            thinking = cfg.get("thinking")
            if thinking is None:
                # Third-party OpenAI-compatible models default to no thinking
                # (their reasoning controls vary); built-in providers to medium.
                thinking = "off" if cfg.get("base_url") else "medium"
            pi_cmd = (
                # testbed conda env first (repo deps), then node; image PATH last
                "export PATH=/opt/node/bin:/opt/miniconda3/envs/testbed/bin:$PATH && "
                "cd /testbed && "
                'pi -p "$(cat /tmp/prompt.md)" '
                f"--provider {cfg['provider']} --model {cfg['model']} "
                f"--api-key \"$PI_TRAJ_KEY\" --thinking {thinking} "
                "--session-dir /out/sessions "
                "--no-extensions --no-skills --no-prompt-templates --no-context-files"
            )
            log(f"[{iid}] running pi ({cfg['provider']}/{cfg['model']})")
            t0 = time.time()
            timed_out = False
            try:
                sh(
                    [
                        "docker",
                        "exec",
                        "-e",
                        f"PI_TRAJ_KEY={cfg['_api_key']}",
                        "-e",
                        "HOME=/tmp/pi-home",
                        "-e",
                        "PI_CODING_AGENT_DIR=/tmp/pi-home/agent",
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
                )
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

            sess_dir = out_dir / iid
            sess_dir.mkdir(parents=True, exist_ok=True)
            sh(["docker", "cp", f"{cname}:/out/sessions/.", str(sess_dir)])
            sessions = list(sess_dir.rglob("*.jsonl"))
            if not sessions:
                meta["error"] = "no session file produced"
                return meta
            session = max(sessions, key=lambda p: p.stat().st_mtime)
            meta["session_file"] = session.name

            steps_file = out_dir / f"{iid}.steps.jsonl"
            conv = subprocess.run(
                [sys.executable, str(CONVERTER), str(session), "--out", str(steps_file)],
                capture_output=True,
                text=True,
            )
            if conv.returncode != 0:
                meta["error"] = f"converter failed: {conv.stderr[:500]}"
                return meta
            meta["steps_stats"] = json.loads(conv.stderr)
            meta["steps_file"] = steps_file.name
            meta["status"] = "ok" if not timed_out else "timed_out"
            return meta
        finally:
            sh(["docker", "rm", "-f", cname], check=False, capture_output=True)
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

    cfg = load_config(args.config) if not args.dry_run else json.loads(
        Path(args.config).read_text()
    )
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
    cache_dir = HERE / "cache"
    cache_dir.mkdir(exist_ok=True)
    node_tgz = ensure_node_tarball(cfg, cache_dir)

    snapshot = {k: v for k, v in cfg.items() if not k.startswith("_")}
    snapshot["api_key"] = "<redacted>"
    snapshot["run_id"] = run_id
    (out_dir / "gen-config.snapshot.json").write_text(json.dumps(snapshot, indent=2))

    metas = []
    for inst in instances:
        iid = inst["instance_id"]
        meta = run_instance(cfg, inst, out_dir, node_tgz)
        metas.append(meta)
        (out_dir / f"{iid}.meta.json").write_text(json.dumps(meta, indent=2))
        log(f"[{iid}] -> {meta['status']}")
    ok = sum(1 for m in metas if m["status"] != "failed")
    log(f"done: {ok}/{len(metas)} succeeded; artifacts in {out_dir}")
    if ok < len(metas):
        sys.exit(1)


if __name__ == "__main__":
    main()
