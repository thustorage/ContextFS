#!/usr/bin/env python3
"""freeze: promote a generation run dir to the frozen SWE-bench corpus.

Copies <iid>.{steps.jsonl,meta.json,prompt.md} into frozen500/ (gitignored;
distribute via tarball — see README) and writes the tracked FREEZE.json
manifest: provenance + per-instance step stats + the fidelity gate's
replay_class (from <run-dir>/replay-classes.json).

The raw pi sessions and trace-events.jsonl stay in the run dir / tarball
(audit record; the steps already carry the merged trace).

Usage: python3 freeze.py [--run-dir out/qwen500-full-io] [--dest frozen500]
"""
import argparse
import json
import shutil
from pathlib import Path

HERE = Path(__file__).resolve().parent


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--run-dir", default=str(HERE / "out" / "qwen500-full-io"))
    ap.add_argument("--dest", default=str(HERE / "frozen500"))
    args = ap.parse_args()
    src, dest = Path(args.run_dir), Path(args.dest)
    dest.mkdir(parents=True, exist_ok=True)

    registry = {}
    reg_path = src / "replay-classes.json"
    if reg_path.exists():
        registry = json.loads(reg_path.read_text())["instances"]

    instances = {}
    for meta_path in sorted(src.glob("*.meta.json")):
        m = json.loads(meta_path.read_text())
        iid = m["instance_id"]
        if m.get("status") not in ("ok", "timed_out"):
            continue
        for suffix in (".steps.jsonl", ".meta.json", ".prompt.md"):
            shutil.copy2(src / f"{iid}{suffix}", dest / f"{iid}{suffix}")
        s = m.get("steps_stats", {})
        r = registry.get(iid, {})
        instances[iid] = {
            "repo": m["repo"],
            "base_commit": m["base_commit"],
            "image": m["image"],
            "image_digest": m.get("image_digest"),
            "status": m["status"],
            "provider": m.get("provider", "dashscope"),
            "model": m.get("model", "qwen3.8-max"),
            "thinking": m.get("thinking", "high"),
            "steps": s.get("n_steps"),
            "exec": s.get("n_exec"),
            "write": s.get("n_write"),
            "edit": s.get("n_edit"),
            "read_tool": s.get("n_read"),
            "traced_reads": s.get("n_trace_read"),
            "traced_write_edit": s.get("n_trace_write_edit"),
            "replay_class": r.get("replay_class"),
            "n_diverged": r.get("n_diverged"),
            "n_diverged_net": r.get("n_diverged_net"),
        }

    manifest = {
        "frozen_at": "2026-09-17",
        "source_run": str(src),
        "schema": "full-I/O: pi session (readonly kept) merged with in-container "
                  "fanotify trace (session_trace_to_replay.py); think-cap 0 at replay",
        "fidelity_gate": "replay_check.py null-arm offline replay; replay_class "
                         "clean=0 diverged, low<=5, high>5 (registry: "
                         "replay-classes.json in the run dir)",
        "tarball": "/mnt/disk1/benchmarks/swebench-verified-500-trajectories-20260915.tar.gz",
        "instance_count": len(instances),
        "instances": instances,
    }
    (dest / "FREEZE.json").write_text(json.dumps(manifest, indent=1) + "\n")
    from collections import Counter
    c = Counter(v["replay_class"] for v in instances.values())
    print(f"frozen {len(instances)} instances -> {dest}; replay classes: {dict(c)}")


if __name__ == "__main__":
    main()
