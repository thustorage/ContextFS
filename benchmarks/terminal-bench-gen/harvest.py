#!/usr/bin/env python3
"""Harvest terminal-bench harbor jobs into a replay corpus.

Per trial in a harbor job dir: converts the raw pi session (agent/pi/sessions/*.jsonl)
into <task>.steps.jsonl using benchmarks/trajectory-gen/pi_session_to_replay.py
(same converter as the SWE-bench corpus) and writes <task>.meta.json with harbor
provenance (reward, cost, tokens, exception, timing).

Usage: harvest.py --job /mnt/disk/tmp/tbgen/jobs/tb40-full --out /mnt/disk/tmp/tbgen/corpus
Stdlib only. Idempotent: existing steps files are skipped unless --force.
"""

import argparse
import json
import subprocess
import sys
from pathlib import Path

CONVERTER = Path(__file__).resolve().parent.parent / "trajectory-gen" / "pi_session_to_replay.py"
MERGE_CONVERTER = Path(__file__).resolve().parent.parent / "trajectory-gen" / "session_trace_to_replay.py"


def newest_session(trial_dir: Path) -> Path | None:
    sessions = sorted(
        (trial_dir / "agent" / "pi" / "sessions").glob("*.jsonl"),
        key=lambda p: p.stat().st_mtime,
    )
    return sessions[-1] if sessions else None


def read_reward(trial_dir: Path) -> float | None:
    f = trial_dir / "verifier" / "reward.txt"
    if not f.exists():
        return None
    try:
        return float(f.read_text().strip())
    except ValueError:
        return None


def harvest_trial(trial_dir: Path, out_dir: Path, force: bool) -> dict:
    task = trial_dir.name.rsplit("__", 1)[0]
    meta = {
        "instance_id": task,
        "dataset": "terminal-bench/terminal-bench@4.0.0",
        "trial": trial_dir.name,
        "status": "failed",
    }

    result_file = trial_dir / "result.json"
    if result_file.exists():
        r = json.loads(result_file.read_text())
        ar = r.get("agent_result") or {}
        meta["cost_usd"] = ar.get("cost_usd")
        meta["n_input_tokens"] = ar.get("n_input_tokens")
        meta["n_output_tokens"] = ar.get("n_output_tokens")
        meta["exception"] = (r.get("exception_info") or {}).get("exception_type")
        ae = r.get("agent_execution") or {}
        meta["agent_started_at"] = ae.get("started_at")
        meta["agent_finished_at"] = ae.get("finished_at")
    meta["reward"] = read_reward(trial_dir)

    steps_file = out_dir / f"{task}.steps.jsonl"
    session = newest_session(trial_dir)
    if session is None:
        meta["error"] = "no pi session"
        return meta
    meta["session_file"] = session.name

    if steps_file.exists() and not force:
        meta["status"] = "skipped-exists"
        return meta

    # when trace_watcher traced this trial, merge the fs/exec trace
    trace_dir = trial_dir / "agent" / "trace"
    use_trace = (trace_dir / "events.jsonl").exists()
    conv_cmd = [sys.executable, str(MERGE_CONVERTER), str(session),
                "--trace", str(trace_dir)] if use_trace else \
               [sys.executable, str(CONVERTER), str(session)]
    proc = subprocess.run(
        conv_cmd + ["--out", str(steps_file)],
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        meta["error"] = f"converter rc={proc.returncode}: {proc.stderr.strip()[-200:]}"
        return meta
    meta["trace_enabled"] = use_trace

    # converter prints a stats JSON object to stderr
    try:
        meta["steps_stats"] = json.loads(proc.stderr[proc.stderr.index("{"):])
    except (ValueError, json.JSONDecodeError):
        pass
    meta["steps_file"] = steps_file.name
    meta["status"] = "ok" if meta.get("exception") is None else meta["exception"]
    return meta


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--job", required=True, type=Path, help="harbor job dir")
    ap.add_argument("--out", required=True, type=Path, help="corpus output dir")
    ap.add_argument("--force", action="store_true", help="re-convert existing steps files")
    args = ap.parse_args()

    args.out.mkdir(parents=True, exist_ok=True)
    trials = sorted(p for p in args.job.glob("*__*") if p.is_dir())
    if not trials:
        sys.exit(f"no trial dirs under {args.job}")

    n_ok = 0
    for trial_dir in trials:
        meta = harvest_trial(trial_dir, args.out, args.force)
        (args.out / f"{meta['instance_id']}.meta.json").write_text(json.dumps(meta, indent=2) + "\n")
        stats = meta.get("steps_stats") or {}
        print(
            f"{meta['instance_id']:40s} status={meta['status']:18s} "
            f"reward={meta.get('reward')} steps={stats.get('n_steps', '-')} "
            f"cost=${meta.get('cost_usd') or 0:.3f}"
        )
        n_ok += stats.get("n_steps", 0) > 0
    print(f"\n{n_ok}/{len(trials)} trials harvested with steps -> {args.out}")


if __name__ == "__main__":
    main()
