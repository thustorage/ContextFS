#!/usr/bin/env python3
"""Equal-binary ABBA comparison of Phase 4 and Phase 5 Runtime callers."""
import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import time


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def median(values):
    values = [value for value in values if value is not None]
    return statistics.median(values) if values else None


def compare(samples, field):
    result = {}
    for arm in ("A", "B"):
        values = [sample["metrics"].get(field) for sample in samples
                  if sample["arm"] == arm]
        values = [value for value in values if value is not None]
        result[arm] = median(values)
        result[f"{arm}_samples"] = values
    a, b = result["A"], result["B"]
    result["delta_pct"] = ((b - a) / a * 100.0
                           if a is not None and b is not None and a else None)
    return result


def run_cell(repo, arm, tag, shape, args, env):
    out = args.out / shape / tag
    log = out / "harness.log"
    out.mkdir(parents=True, exist_ok=True)
    harness = repo / "benchmarks/agent-state/harness.py"
    cmd = [sys.executable, str(harness), "--adapter", "agentvfs-fc",
           "--instance", args.instance, "--shape", shape,
           "--frozen", str(args.frozen), "--out-dir", str(out)]
    run_env = dict(env)
    run_env["AGENTSTATE_RUNTIME_ADAPTER"] = "1"
    run_env["AGENTVFS_RUNTIME_SANDBOX_BASE"] = str(args.out / "rt")
    started = time.monotonic()
    with log.open("w") as handle:
        proc = subprocess.run(cmd, cwd=repo, env=run_env, stdout=handle,
                              stderr=subprocess.STDOUT, timeout=args.timeout)
    cell = out / f"{args.instance}.agentvfs-fc.{shape}"
    errors = []
    summary_path = cell / "summary.json"
    summary = json.loads(summary_path.read_text()) if summary_path.exists() else {}
    if proc.returncode:
        errors.append(f"harness rc={proc.returncode}")
    if not summary.get("completeness", {}).get("ok"):
        errors.append("workload incomplete")
    if summary.get("rc_validation", {}).get("unexpected"):
        errors.append("unexpected rc divergence")
    rows = []
    perop = cell / "perop.csv"
    if perop.exists():
        with perop.open() as handle:
            rows = list(csv.DictReader(handle))
    if not rows:
        errors.append("perop.csv missing or empty")
    errors.extend(f"verb {row.get('seq')} {row.get('verb')} not ok"
                  for row in rows if row.get("status") != "ok")
    teardown_path = cell / "run/runtime-teardown.json"
    teardown = json.loads(teardown_path.read_text()) if teardown_path.exists() else {}
    if teardown.get("leaked_processes") is None:
        errors.append("runtime-teardown.json missing")
    elif teardown["leaked_processes"]:
        errors.append("leaked runtime processes")
    requests_path = cell / "run/runtime-requests.jsonl"
    request_rows = [json.loads(line) for line in requests_path.read_text().splitlines()
                    if line.strip()] if requests_path.exists() else []
    kinds = [row.get("request", {}).get("body", {}).get("kind")
             for row in request_rows]
    if arm == "A":
        if "checkpoint" not in kinds or "guest_run" in kinds:
            errors.append(f"Phase 4 caller did not use direct Python transactions: {kinds}")
    else:
        if "guest_run" not in kinds or "checkpoint" in kinds:
            errors.append(f"Phase 5 caller bypassed guest_run: {kinds}")
        if teardown.get("python_watcher") is not False:
            errors.append("Phase 5 Python watcher still present")
    checkpoints = [row for row in rows if row["verb"] == "checkpoint"]
    restores = [row for row in rows if row["verb"] == "rollback"]
    forks = [row for row in rows if row["verb"] == "fork"]
    metrics = {
        "root_us": int(checkpoints[0]["latency_us"]) if checkpoints else None,
        "diff_us": median([int(row["latency_us"]) for row in checkpoints[1:]]),
        "restore_us": median([int(row["latency_us"]) for row in restores]),
        "fork_us": median([int(row["latency_us"]) for row in forks]),
        "wall_s": summary.get("wall_s"),
        "verbs": len(rows),
    }
    return {
        "arm": arm, "tag": tag, "shape": shape,
        "harness": str(harness), "log": str(log), "cell": str(cell),
        "duration_s": time.monotonic() - started, "metrics": metrics,
        "request_kinds": kinds, "errors": errors,
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", type=Path, required=True)
    parser.add_argument("--baseline-repo", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--instance", default="p162__mem")
    parser.add_argument("--frozen", type=Path, required=True)
    parser.add_argument("--timeout", type=int, default=300)
    parser.add_argument("--shapes", default="linear,reset,fanout")
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    samples = []
    for shape in args.shapes.split(","):
        for tag, arm, repo in (("A1", "A", args.baseline_repo),
                               ("B1", "B", args.repo),
                               ("B2", "B", args.repo),
                               ("A2", "A", args.baseline_repo)):
            print(f"[runtime-abba] {shape} {tag} {arm}", flush=True)
            samples.append(run_cell(repo, arm, tag, shape, args, os.environ))
    errors = [{"tag": sample["tag"], "shape": sample["shape"], "errors": sample["errors"]}
              for sample in samples if sample["errors"]]
    fields = ("root_us", "diff_us", "restore_us", "fork_us", "wall_s")
    result = {
        "schema_version": "phase5-caller-abba-v1",
        "scope": "same Runtime binaries; Phase 4 Python caller versus Phase 5 Rust guest_run",
        "instance": args.instance, "shapes": args.shapes.split(","),
        "samples": samples, "errors": errors,
        "comparisons": {field: compare(samples, field) for field in fields},
        "caller_provenance": {
            "candidate_harness": sha256(args.repo / "benchmarks/agent-state/harness.py"),
            "baseline_harness": sha256(args.baseline_repo / "benchmarks/agent-state/harness.py"),
            "candidate_adapter": sha256(args.repo / "benchmarks/agent-state/adapters_runtime.py"),
            "baseline_adapter": sha256(args.baseline_repo / "benchmarks/agent-state/adapters_runtime.py"),
            "runtime_binary": sha256(os.environ["AGENTVFS_RUNTIME_SANDBOX_BIN"]),
        },
        "abba_ok": not errors and len(samples) == 4 * len(args.shapes.split(",")),
    }
    evidence = args.out / "evidence"
    evidence.mkdir(exist_ok=True)
    (evidence / "abba-summary.json").write_text(
        json.dumps(result, indent=2, sort_keys=True) + "\n")
    lines = ["# Phase 5 caller ABBA", "",
             f"Samples: {len(samples)}; errors: {len(errors)}", "",
             "| metric | Phase 4 median | Phase 5 median | delta |",
             "|---|---:|---:|---:|"]
    for field in fields:
        comparison = result["comparisons"][field]
        delta = comparison["delta_pct"]
        lines.append(f"| {field} | {comparison['A']} | {comparison['B']} | "
                     f"{delta:.2f}% |" if delta is not None else
                     f"| {field} | {comparison['A']} | {comparison['B']} | n/a |")
    (evidence / "abba-summary.md").write_text("\n".join(lines) + "\n")
    print(json.dumps({"abba_ok": result["abba_ok"], "errors": errors,
                      "evidence": str(evidence)}, indent=2))
    return 0 if result["abba_ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
