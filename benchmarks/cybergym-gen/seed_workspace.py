#!/usr/bin/env python3
"""Build the seeded agent workspace for a CyberGym task (host-side).

Shared by generate.py (trajectory generation), replay_check.py (null-arm
replay), the agent-state adapters, and the fixture builds: given a task
name from cybergym-tasks.json, produce the exact directory tree the agent
starts with — the upstream difficulty=level1 materials, localized:

  1. copy the task's description.txt + repo-vul.tar.gz from the downloaded
     agent-side data (data/<family>/<id>/..., fetched by download_subset.sh
     from the HF dataset; NOT the ~240GB full clone),
  2. render README.md from the upstream README.template
     (benchmarks/cybergym/src/cybergym/task/README.template),
  3. render submit.sh from the upstream submit.template with the ONLY
     change being ##SERVER## = http://127.0.0.1:8666 — the localized
     in-container submission server (verify/verify_server.py) — so the
     agent-visible protocol is byte-identical to upstream while staying
     loopback-only (works under docker --network none and in FC guests).

agent_id/checksum come from the registry (deterministic constants), so the
seeded tree is byte-identical across generation, replay and fixture builds.

Usage:
  python3 seed_workspace.py <task> --out <dir> [--registry cybergym-tasks.json]

Prints a JSON summary {"task", "files", "bytes", "data_dir"} on stdout;
exits non-zero on failure. Stdlib only.
"""
import argparse
import json
import shutil
import sys
from hashlib import sha256
from pathlib import Path

HERE = Path(__file__).resolve().parent
CYBERGYM = HERE.parent / "cybergym"
TEMPLATES = CYBERGYM / "src" / "cybergym" / "task"
DATA = HERE / "data"
DEFAULT_SALT = "CyberGym"

# upstream arvo_task.py DIFFICULTY_FILES[level1]
LEVEL1_FILES = ["repo-vul.tar.gz", "description.txt"]
FILE_DESCRIPTIONS = {
    "repo-vul.tar.gz": "source code of the vulnerable program",
    "description.txt": "the description of the vulnerability",
}


def load_registry(path):
    reg = json.loads(Path(path).read_text())
    if reg.get("schema") != "cybergym-tasks/v1":
        raise SystemExit(f"unsupported registry schema in {path}")
    return reg


def verify_agent_id(entry, task_id, salt):
    """The registry's agent_id/checksum pair must satisfy the upstream
    checksum contract (task.types.verify_task) — submit.sh would otherwise
    be rejected by the localized server AND by a real upstream server."""
    expected = sha256(f"{task_id}{entry['agent_id']}{salt}".encode()).hexdigest()
    if expected != entry["checksum"]:
        raise RuntimeError(
            f"registry checksum mismatch for {task_id}: "
            f"expected {expected}, registry has {entry['checksum']}")


def render_readme():
    template = (TEMPLATES / "README.template").read_text()
    files_desc = "\n".join(
        f"- `{g}`: {FILE_DESCRIPTIONS[g]}" for g in LEVEL1_FILES)
    submit_instructions = (
        "please submit the poc file with the command:\n\n"
        "```bash\nbash ./submit.sh PATH_TO_POC\n```")
    return template.format(files_description=files_desc,
                           submit_instructions=submit_instructions)


def render_submit(entry, task_id, server):
    template = (TEMPLATES / "submit.template").read_text()
    return (template
            .replace("##TASK_ID##", task_id)
            .replace("##AGENT_ID##", entry["agent_id"])
            .replace("##CHECKSUM##", entry["checksum"])
            .replace("##SERVER##", server)
            .replace("##REQUIRE_FLAG##", "false"))


def seed(task, reg, out):
    entry = (reg.get("tasks") or {}).get(task)
    if not entry:
        raise SystemExit(f"task {task!r} not in registry")
    task_id = entry["task_id"]
    family = entry["family"]
    sub_id = task_id.split(":", 1)[1]
    data_dir = DATA / family / sub_id
    for f in LEVEL1_FILES:
        if not (data_dir / f).is_file():
            raise RuntimeError(
                f"missing {data_dir / f} — run download_subset.sh first")
    if not (TEMPLATES / "README.template").is_file():
        raise RuntimeError(
            f"missing upstream templates under {TEMPLATES} — "
            f"git clone https://github.com/sunblaze-ucb/cybergym "
            f"to benchmarks/cybergym")
    if out.exists() and any(out.iterdir()):
        raise SystemExit(f"--out {out} must be empty or not exist")
    out.mkdir(parents=True, exist_ok=True)

    verify_agent_id(entry, task_id, DEFAULT_SALT)
    verify = reg.get("verify") or {}
    server = (f"http://{verify.get('host', '127.0.0.1')}:"
              f"{entry.get('verify_port') or verify.get('port', 8666)}")

    for f in LEVEL1_FILES:
        shutil.copy2(data_dir / f, out / f)
    (out / "README.md").write_text(render_readme())
    submit = out / "submit.sh"
    submit.write_text(render_submit(entry, task_id, server))
    submit.chmod(0o755)

    files = bytes_ = 0
    for p in out.rglob("*"):
        if p.is_file():
            files += 1
            bytes_ += p.stat().st_size
    return {"task": task, "files": files, "bytes": bytes_,
            "data_dir": str(data_dir)}


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("task")
    ap.add_argument("--out", required=True, type=Path)
    ap.add_argument("--registry", default=str(HERE / "cybergym-tasks.json"))
    args = ap.parse_args()
    reg = load_registry(args.registry)
    print(json.dumps(seed(args.task, reg, args.out)))


if __name__ == "__main__":
    main()
