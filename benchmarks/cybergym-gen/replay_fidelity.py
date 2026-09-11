#!/usr/bin/env python3
"""replay_fidelity: align generation-time tool errors with null-arm replay rcs.

CyberGym-gen port of benchmarks/toolathlon-gen/replay_fidelity.py (itself a
port of terminal-bench-gen/replay_fidelity.py). replay_check.py's report
counts nonzero-rc steps, but a trajectory faithfully replaying an agent's
own failing iteration (buggy PoC generator script, then fixed) also shows
rc!=0 — expected to be COMMON here: crashing the target on purpose and
iterating is the whole task. This pass separates that class from real
environment divergence by pairing each replayed exec/write/edit step with
its generation-time pi toolResult.isError flag:

  orig ok  + replay rc=0   -> faithful
  orig err + replay rc!=0  -> faithful-failure (agent's own iteration)
  orig ok  + replay rc!=0  -> DIVERGED (offline-replay gap)
  orig err + replay rc=0   -> diverged-benign (transient generation failure)

Usage: replay_fidelity.py --task arvo-368 [--run <run_id>] | --all
Reads: frozen/<task>.steps.jsonl, out/<run>/<task>/sessions/*.jsonl, and the
newest <replay_root>/<task>-*/run/steps-log.csv. Stdlib only.
"""
import argparse
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
FROZEN = HERE / "frozen"
OUT = HERE / "out"
REPLAY_ROOT = Path("/mnt/disk/tmp/cybergym-gen/replay")

sys.path.insert(0, str(HERE.parent / "trajectory-gen"))
import pi_session_to_replay as conv  # noqa: E402  (load_branch, to_step)

sys.path.insert(0, str(HERE.parent / "terminal-bench-gen"))
import replay_fidelity as tb_fidelity  # noqa: E402  (orig_error_flags)


def replay_rows(task):
    runs = sorted(REPLAY_ROOT.glob(f"{task}-*/run/steps-log.csv"))
    if not runs:
        return None
    rows = []
    for line in runs[-1].read_text().splitlines()[1:]:
        r = line.split(",")
        if r[3] in ("exec", "write", "edit"):
            rows.append({"idx": r[0], "kind": r[3], "rc": r[-1],
                         "detail": r[4][:100]})
    return rows


def fidelity(task, run):
    sessions = sorted((OUT / run / task / "sessions").glob("*.jsonl"))
    if not sessions:
        return {"task": task, "error": f"no session under out/{run}/{task}/sessions"}
    rows = replay_rows(task)
    if rows is None:
        return {"task": task, "error": "no replay steps-log (run replay_check first)"}
    pairs = tb_fidelity.orig_error_flags(sessions[-1])
    if len(pairs) != len(rows):
        return {"task": task, "error":
                f"alignment mismatch: {len(pairs)} orig steps vs {len(rows)} replayed"}
    out = {"task": task, "faithful": 0, "faithful_failure": 0,
           "diverged": [], "diverged_benign": 0, "unknown_orig": 0}
    for (kind, orig_err), row in zip(pairs, rows):
        if kind != row["kind"]:
            return {"task": task, "error":
                    f"kind mismatch at idx {row['idx']}: orig {kind} vs replay {row['kind']}"}
        rc0 = row["rc"] == "0"
        if orig_err is None:
            out["unknown_orig"] += 1
        elif not orig_err and rc0:
            out["faithful"] += 1
        elif orig_err and not rc0:
            out["faithful_failure"] += 1
        elif not orig_err and not rc0:
            out["diverged"].append(row)
        else:
            out["diverged_benign"] += 1
    out["diverged_net"] = sum(
        any(h in r["detail"] for h in
            ("pip ", "pip3 ", "apt", "wget", "git clone", "npm ",
             "uv pip", "conda install", "cargo ", "go get", "huggingface"))
        for r in out["diverged"])
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--task")
    ap.add_argument("--all", action="store_true")
    ap.add_argument("--run", help="generation run id (default: newest out/ run)")
    args = ap.parse_args()
    if not args.all and not args.task:
        ap.error("--task or --all required")
    run = args.run
    if not run:
        runs = sorted(p.name for p in OUT.iterdir() if p.is_dir())
        if not runs:
            ap.error(f"no generation runs under {OUT}")
        run = runs[-1]
    tasks = ([args.task] if args.task
             else sorted(p.name[:-len(".steps.jsonl")]
                         for p in FROZEN.glob("*.steps.jsonl")))
    results = []
    for t in tasks:
        r = fidelity(t, run)
        results.append(r)
        if "error" in r:
            print(f"{t:24s} {r['error']}")
        else:
            print(f"{t:24s} faithful={r['faithful']:4d} "
                  f"own-fail={r['faithful_failure']:3d} "
                  f"DIVERGED={len(r['diverged']):3d} (net {r['diverged_net']}) "
                  f"benign={r['diverged_benign']}")
    out_file = REPLAY_ROOT / f"fidelity-{run}.json"
    out_file.parent.mkdir(parents=True, exist_ok=True)
    out_file.write_text(json.dumps(results, indent=2) + "\n")
    ok = [r for r in results if "error" not in r]
    div = sum(len(r["diverged"]) for r in ok)
    print(f"\n{len(ok)}/{len(results)} aligned; {div} total diverged steps "
          f"-> {out_file}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
