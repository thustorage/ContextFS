#!/usr/bin/env python3
"""replay_check: null-arm offline replay gate for generated SWE-bench trajectories.

The trajectory-gen equivalent of benchmarks/terminal-bench-gen/replay_check.py
+ replay_fidelity.py, fused: replay each generated <iid>.steps.jsonl inside the
instance's own eval image with --network none (no state capture, no verbs),
then pair every replayed session step's rc with its generation-time pi
toolResult.isError flag:

  orig ok  + replay rc=0   -> faithful
  orig err + replay rc!=0  -> faithful-failure (agent's own iteration)
  orig ok  + replay rc!=0  -> DIVERGED (offline-replay gap; mirror candidate —
                             the traced write steps should heal most of these)
  orig err + replay rc=0   -> diverged-benign (transient online failure)

Pairing is by step order: steps-log row i == steps-file step i; the session
error-flag list is produced by the same to_step/to_readonly_step mapping the
converter used, so it aligns 1:1 with the session-derived (non-trace) steps.
Trace-sourced steps (source="trace") have no session counterpart and are
skipped for pairing (their rcs are still histogrammed).

Suggested replay_class per instance: clean = 0 diverged, low = <=5, else high
(written into the summary; the freeze registry consumes it).

Usage:
  python3 replay_check.py --only pytest-dev__pytest-5631   # one instance
  python3 replay_check.py --all --concurrency 4            # whole run dir
Reports: /mnt/disk/tmp/swereplay/<iid>-<ts>/report.json + summary-<ts>.json.
Stdlib only; run with any python3 (docker access required).
"""
import argparse
import concurrent.futures as cf
import json
import os
import shutil
import subprocess
import sys
import time
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
DRIVER = HERE.parent / "agent-state" / "replay_driver.py"
REPLAY_ROOT = Path("/mnt/disk/tmp/swereplay")

sys.path.insert(0, str(HERE))
import pi_session_to_replay as conv  # noqa: E402  (load_branch, to_step, ...)
from generate import image_name, pull_with_retry  # noqa: E402

NET_HINTS = ("pip ", "pip3 ", "apt-get", "apt ", "curl", "wget", "git clone",
             "git fetch", "git pull", "npm ", "pipx", "huggingface", "hf ",
             "uv pip", "conda install", "docker pull", "cargo ", "go get")
CONDA_BIN = "/opt/miniconda3/envs/testbed/bin"


def log(msg):
    print(f"[replay_check {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def orig_error_flags(session_path):
    """Per emitted session step, in order: (kind, orig_isError).

    Mirrors the converter's emission rules exactly (mutating + readonly calls,
    malformed dropped), so list index == session-derived step index.
    """
    _header, branch = conv.load_branch(str(session_path))
    results = {}
    for entry in branch:
        if entry.get("type") == "message":
            msg = entry["message"]
            if msg.get("role") == "toolResult":
                results[msg.get("toolCallId")] = bool(msg.get("isError"))
    pairs = []
    for entry in branch:
        if entry.get("type") != "message":
            continue
        msg = entry["message"]
        if msg.get("role") != "assistant" or msg.get("timestamp") is None:
            continue
        for b in msg.get("content", []):
            if not (isinstance(b, dict) and b.get("type") == "toolCall"):
                continue
            name = b.get("name")
            args = b.get("arguments", {})
            if name in conv.MUTATING_TOOLS:
                step = conv.to_step(name, args)
            elif name in conv.READONLY_TOOLS:
                step = conv.to_readonly_step(name, args)
            else:
                continue
            if step is None:
                continue  # malformed: converter dropped it too
            pairs.append((step["kind"], results.get(b.get("id"), False)))
    return pairs


def run_instance(iid, run_dir_root, args):
    t0 = time.time()
    res = {"instance_id": iid, "status": "failed"}
    src = Path(args.run_dir)
    meta_path = src / f"{iid}.meta.json"
    steps_path = src / f"{iid}.steps.jsonl"
    if not meta_path.exists() or not steps_path.exists():
        res["error"] = "missing meta/steps"
        return res
    meta = json.loads(meta_path.read_text())
    image = meta.get("image") or image_name({}, iid)
    res["image"] = image

    work = run_dir_root / f"{iid}-{time.strftime('%Y%m%d-%H%M%S')}"
    (work / "run").mkdir(parents=True)
    shutil.copy2(DRIVER, work / "replay_driver.py")
    lines = [l for l in steps_path.read_text().splitlines() if l.strip()]
    if args.max_steps:
        lines = lines[: args.max_steps]
    (work / "steps.jsonl").write_text("\n".join(lines) + "\n")

    # generation-time error flags, aligned to session-derived steps
    flags = []
    sessions = sorted((src / iid / "sessions").glob("*.jsonl"))
    if sessions:
        flags = orig_error_flags(sessions[-1])

    cname = f"rcheck-{iid}-{os.getpid()}"
    try:
        if subprocess.run(["docker", "image", "inspect", image],
                          capture_output=True).returncode != 0:
            if args.no_pull:
                res["error"] = "image not local and --no-pull"
                return res
            log(f"[{iid}] pulling {image}")
            pull_with_retry({}, iid, image)
        subprocess.run(
            ["docker", "run", "-d", "--name", cname,
             "--network", "none",                     # replay is network-off
             "-v", f"{work}:/work",
             image, "sleep", "infinity"],
            check=True, capture_output=True)
        subprocess.run(
            ["docker", "exec", "-d",
             "-e", f"AGENTSTATE_CONDA_ENV={CONDA_BIN}",
             cname, "sh", "-c",
             "cd /testbed && /opt/miniconda3/bin/python3 /work/replay_driver.py "
             "/work/steps.jsonl --workspace /testbed --run-dir /work/run "
             f"--think-cap {args.think_cap} "
             "> /work/run/driver.log 2>&1"],
            check=True, capture_output=True)

        def driver_running():
            # docker top can hiccup under load; a freshly-growing driver.log
            # also means alive (STEP progress lines stream there)
            r = subprocess.run(["docker", "top", cname],
                               capture_output=True, text=True)
            if "replay_driver.py" in r.stdout:
                return True
            dlog = work / "run" / "driver.log"
            try:
                return time.time() - dlog.stat().st_mtime < 15
            except OSError:
                return False

        log_path = work / "run" / "steps-log.csv"
        deadline = t0 + args.timeout
        gone_once = False
        time.sleep(3)
        while time.time() < deadline:
            if log_path.exists() and not driver_running():
                break  # clean exit (log flushed, process gone)
            if not driver_running():
                if gone_once and not log_path.exists():
                    tail = work / "run" / "driver.log"
                    res["error"] = "driver died: " + (
                        tail.read_text()[-300:] if tail.exists() else "no log")
                    return res
                gone_once = True
                time.sleep(8)
                continue
            gone_once = False
            time.sleep(5)
        else:
            res["error"] = f"timeout after {args.timeout}s"
            return res
    except subprocess.CalledProcessError as e:
        res["error"] = f"docker: {(e.stderr or '')[:200]}"
        return res
    finally:
        subprocess.run(["docker", "rm", "-f", cname],
                       check=False, capture_output=True)
        if not args.keep_images:
            subprocess.run(["docker", "rmi", image],
                           check=False, capture_output=True)

    steps = [json.loads(l) for l in (work / "steps.jsonl").read_text().splitlines()]
    rows = [l.split(",") for l in log_path.read_text().splitlines()[1:]]
    rcs = Counter(r[-1] for r in rows)

    # fidelity pairing: row order == steps order; session steps consume flags
    verdicts = Counter()
    diverged = []
    flag_i = 0
    pairing_error = None
    if flags:
        if len(rows) != len(steps):
            pairing_error = f"steps-log rows {len(rows)} != steps {len(steps)}"
        for i, (row, st) in enumerate(zip(rows, steps)):
            if st.get("source") == "trace" or st["kind"] in ("think", "marker"):
                continue
            if flag_i >= len(flags):
                pairing_error = "more session steps in steps file than flags"
                break
            kind, orig_err = flags[flag_i]
            flag_i += 1
            rc0 = row[-1] == "0"
            if not orig_err and rc0:
                verdicts["faithful"] += 1
            elif orig_err and not rc0:
                verdicts["faithful-failure"] += 1
            elif not orig_err and not rc0:
                verdicts["DIVERGED"] += 1
                diverged.append({"idx": row[0], "kind": st["kind"],
                                 "detail": (st.get("command") or st.get("path", ""))[:100],
                                 "rc": row[-1],
                                 "net_hint": any(h in st.get("command", "") for h in NET_HINTS)})
            else:
                verdicts["diverged-benign"] += 1
        if flag_i != len(flags) and not pairing_error:
            pairing_error = f"consumed {flag_i} flags of {len(flags)}"
    n_div = verdicts["DIVERGED"]
    res.update({
        "status": "ok",
        "steps": len(rows),
        "rc_histogram": dict(rcs),
        "fidelity": dict(verdicts),
        "n_diverged": n_div,
        "n_diverged_net": sum(d["net_hint"] for d in diverged),
        "diverged": diverged[:40],
        "pairing_error": pairing_error,
        "replay_class": ("clean" if n_div == 0 else
                         "low" if n_div <= 5 else "high"),
        "wall_s": round(time.time() - t0, 1),
        "run_dir": str(work),
    })
    (work / "report.json").write_text(json.dumps(res, indent=2) + "\n")
    return res


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--run-dir", default=str(HERE / "out" / "qwen500-full-io"),
                    help="generation run dir with <iid>.{meta,steps}.jsonl")
    ap.add_argument("--only", help="comma-separated instance ids")
    ap.add_argument("--all", action="store_true", help="all instances in run dir")
    ap.add_argument("--concurrency", type=int, default=4)
    ap.add_argument("--think-cap", type=float, default=0.0)
    ap.add_argument("--max-steps", type=int, help="truncate trajectory (smoke)")
    ap.add_argument("--timeout", type=int, default=3600, help="per-instance cap (s)")
    ap.add_argument("--no-pull", action="store_true", help="require local images")
    ap.add_argument("--keep-images", action="store_true",
                    help="do not prune the instance image after its replay")
    args = ap.parse_args()

    src = Path(args.run_dir)
    if args.only:
        iids = args.only.split(",")
    elif args.all:
        iids = sorted(p.name[:-len(".steps.jsonl")]
                      for p in src.glob("*.steps.jsonl"))
    else:
        ap.error("--only or --all required")
    REPLAY_ROOT.mkdir(parents=True, exist_ok=True)
    log(f"replaying {len(iids)} instance(s) from {src}, concurrency {args.concurrency}")

    results = []
    with cf.ThreadPoolExecutor(max_workers=args.concurrency) as ex:
        futs = {ex.submit(run_instance, iid, REPLAY_ROOT, args): iid
                for iid in iids}
        for fut in cf.as_completed(futs):
            res = fut.result()
            results.append(res)
            if res["status"] == "ok":
                log(f"{res['instance_id']:38s} steps={res['steps']:5d} "
                    f"class={res['replay_class']:5s} diverged={res['n_diverged']:3d} "
                    f"(net {res['n_diverged_net']:3d}) wall={res['wall_s']}s")
            else:
                log(f"{res['instance_id']:38s} FAILED: {res.get('error', '?')[:120]}")

    summary = REPLAY_ROOT / f"summary-{time.strftime('%Y%m%d-%H%M%S')}.json"
    summary.write_text(json.dumps(results, indent=2) + "\n")
    by_class = Counter(r.get("replay_class") for r in results if r["status"] == "ok")
    failed = [r["instance_id"] for r in results if r["status"] != "ok"]
    log(f"done: classes={dict(by_class)} failed={len(failed)}; summary -> {summary}")
    if failed:
        log("failed: " + ", ".join(failed[:20]))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
