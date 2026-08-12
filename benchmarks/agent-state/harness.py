#!/usr/bin/env python3
"""agent-state harness: runs one (adapter, instance, shape) cell.

Flow:
  1. annotate the frozen trajectory per shape
  2. adapter.prepare(): bring up the sandbox (container/VM) with the
     canonical rootfs, the mirror, and the driver mounted
  3. start the replay driver inside; a watcher thread services
     atverb-<seq>.json files via adapter.at_verb() and posts go-<seq>.json
  4. collect the driver's steps-log + adapter verb metrics into perop.csv

NullAdapter: no state capture — proves the harness loop and produces the
A0 control row (raw replay cost, verbs as no-ops).

Usage:
  python3 harness.py --adapter null --instance pytest-dev__pytest-5631 \
      --shape linear [--frozen benchmarks/trajectory-gen/frozen] \
      [--out-dir benchmarks/agent-state/out]
"""
import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
DRIVER = HERE / "replay_driver.py"
MIRROR = REPO / "benchmarks/agent-state/mirror"

sys.path.insert(0, str(HERE))
from adapters_git import GitCriuAdapter, wait_done_timeout_s  # noqa: E402
from adapters_branchfs import BranchfsCriuAdapter  # noqa: E402
from adapters_fc import FcAgentvfsAdapter  # noqa: E402
from adapters_agentenv import AgentenvFcAdapter  # noqa: E402
from adapters_deltabox import DeltaboxSimAdapter  # noqa: E402


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


def image_name(iid, arch="x86_64"):
    return f"swebench/sweb.eval.{arch}.{iid.lower().replace('__', '_1776_')}:latest"


class NullAdapter:
    """No state capture. Verbs are measured as no-ops (A0 control row)."""

    name = "null"

    def __init__(self, cfg):
        self.cfg = cfg
        self.cname = None
        self.run_dir = cfg["run_dir"]

    def prepare(self):
        image = image_name(self.cfg["instance"])
        if subprocess.run(["docker", "image", "inspect", image],
                          capture_output=True).returncode != 0:
            sh(["docker", "pull", image])
        self.cname = f"agentstate-null-{os.getpid()}"
        sh([
            "docker", "run", "-d", "--name", self.cname,
            "--network", "none",                       # replay is network-off
            "-v", f"{MIRROR}:/mirror:ro",
            "-v", f"{self.run_dir}:/work",
            image, "sleep", "infinity",
        ])
        sh(["docker", "cp", str(DRIVER), f"{self.cname}:/work/replay_driver.py"])

    def start_driver(self):
        # driver's stdout/stderr land in the host-visible run dir
        sh([
            "docker", "exec", "-d",
            "-e", "AGENTSTATE_MIRROR=/mirror",
            self.cname,
            "sh", "-c",
            "python3 /work/replay_driver.py /work/annotated.jsonl "
            "--workspace /testbed --run-dir /work/run "
            f"--think-cap {self.cfg['think_cap']} "
            "> /work/run/driver.log 2>&1",
        ])

    def at_verb(self, verb, extra):
        """Return verb metrics dict. Null measures no-op latency only."""
        t0 = time.perf_counter()
        if verb == "fork":
            pass  # children discarded (null): recorded as cannot-express
        return {"verb": verb, "latency_us": int((time.perf_counter() - t0) * 1e6),
                "status": "cannot-express" if verb == "fork" else "ok",
                "store_bytes_delta": 0, "rss_bytes_delta": 0}

    def wait_done(self):
        t0 = time.time()
        gone_since = None
        while not (self.run_dir / "run" / "steps-log.csv").exists():
            if time.time() - t0 > wait_done_timeout_s(3600):
                raise TimeoutError("driver never finished")
            r = subprocess.run(
                ["docker", "exec", self.cname, "pgrep", "-f", "replay_driver.py"],
                capture_output=True,
            )
            if r.returncode != 0:
                # same grace idiom as adapters_git/adapters_agentenv: a clean
                # exit beats the steps-log flush by a moment — only declare
                # death if the driver stays gone (and no log appears).
                if gone_since is None:
                    gone_since = time.time()
                elif time.time() - gone_since > 120:
                    log = self.run_dir / "run" / "driver.log"
                    tail = log.read_text()[-2000:] if log.exists() else "(no driver.log)"
                    raise RuntimeError(f"driver died mid-run:\n{tail}")
            else:
                gone_since = None
            time.sleep(2)

    def teardown(self):
        if self.cname:
            sh(["docker", "rm", "-f", self.cname], check=False, capture_output=True)
        from adapters_git import collect_coverage_probes
        collect_coverage_probes(self.run_dir)


ADAPTERS = {"null": NullAdapter, "git-criu": GitCriuAdapter,
            "branchfs-criu": BranchfsCriuAdapter, "agentvfs-fc": FcAgentvfsAdapter,
            "agentenv-fc": AgentenvFcAdapter, "deltabox-sim": DeltaboxSimAdapter}


# Accepted per-arm rc divergences (cross-arm check vs the null-arm
# reference): {(arm, instance, orig): {"rc": int, "note": root cause}}.
# Each entry is a first-pass rc that legitimately differs on that arm —
# never a within-arm restore inconsistency (those are always failures).
def _curl_fastfail_stamps():
    """agentenv-fc network-off expression: the sandbox keeps DNS and
    fast-fail REJECTs egress (curl rc 7, connection refused — cold-boot
    policy, and the post-restore shim restores exactly it), while the
    null reference's docker `--network none` has no DNS (curl rc 6,
    couldn't resolve). Identical fs-visible effect: no bytes transferred,
    `&&` chains short-circuit the same way. v5 masked the family inside
    the E timeouts; stamped 2026-08-10 from the v6 fix-validation cells
    (django reset: 18 rows, all first-pass 7-vs-6)."""
    out = {}
    for iid, origs in {
        "django__django-11532": [17, 19, 22, 24, 26, 83, 85, 91, 97, 101,
                                 103, 117, 119, 127, 129, 131, 135, 139],
        "matplotlib__matplotlib-21568": [28, 53, 59, 90, 91],
        "sympy__sympy-16597": [75, 77],
    }.items():
        for o in origs:
            out[("agentenv-fc", iid, o)] = {
                "rc": 7,
                "note": "substrate network-off expression: AgentENV sandbox "
                        "keeps DNS + fast-fail REJECT (curl rc 7) vs null's "
                        "no-DNS docker --network none (rc 6); identical "
                        "fs-visible effect (no bytes transferred)"}
    return out


ACCEPTED_RC_DIVERGENCE = _curl_fastfail_stamps()


def _step_records(run_dir):
    """All STEP records from a cell's logs, in lineage-chronological order
    (per-rollback archives first, then the final driver.log; the FC arm's
    guest.log is self-contained; fork children either print to the shared
    driver.log or land as child-*-log.csv)."""
    rdir = Path(run_dir) / "run"
    logs = sorted(rdir.glob("driver-archived-*.log"))
    for name in ("driver.log", "guest.log"):
        if (rdir / name).exists():
            logs.append(rdir / name)
    logs += sorted(rdir.glob("guest-*.log"))
    rows = []
    for log in logs:
        for line in log.read_text(errors="replace").splitlines():
            if "STEP {" in line:
                try:
                    rows.append(json.loads(line.split("STEP ", 1)[1]))
                except json.JSONDecodeError:
                    continue
    import csv as _csv
    for cl in sorted(rdir.glob("child-*-log.csv")):
        for r in _csv.DictReader(open(cl)):
            try:
                rows.append({"idx": int(r["idx"]),
                             "orig": int(r["orig"]) if r["orig"] not in ("", "None") else None,
                             "lin": r["lineage"], "kind": r["kind"],
                             "rc": int(r["rc"])})
            except (ValueError, KeyError):
                continue
    return rows


EXEC_KINDS = ("exec", "write", "edit")


def check_completeness(run_dir, arm):
    """Step-count completeness + clean-exit assert (v5 harness blind spot:
    a cell whose driver died mid-run scored rc-validation 0/0 because
    unexecuted steps were never examined). Expected = origs of executable
    steps in the cell's annotated.jsonl; executed = distinct origs across
    ALL collected STEP records (any lineage — post-rollback replays and
    fork-child suffix logs count). done = the driver's completion marker:
    docker-arm drivers write steps-log.csv only at normal exit; the FC
    arm's guest-init echoes ASRUN_DONE rc=N to the serial log (rc must be
    0 — wait_done returns on the marker's presence alone)."""
    run_dir = Path(run_dir)
    expected = set()
    annotated = run_dir / "annotated.jsonl"
    if annotated.exists():
        for line in annotated.read_text(errors="replace").splitlines():
            try:
                s = json.loads(line)
            except json.JSONDecodeError:
                continue
            if s.get("kind") in EXEC_KINDS and s.get("orig") is not None:
                expected.add(s["orig"])
    executed = {r["orig"] for r in _step_records(run_dir)
                if r.get("orig") is not None and r.get("kind") in EXEC_KINDS}
    missing = sorted(expected - executed)
    rdir = run_dir / "run"
    if arm == "agentvfs-fc":
        glog = rdir / "guest.log"
        text = glog.read_text(errors="replace") if glog.exists() else ""
        m = re.search(r"ASRUN_DONE rc=(\d+)", text)
        done = bool(m and m.group(1) == "0")
        done_note = f"ASRUN_DONE rc={m.group(1) if m else 'absent'}"
    else:
        done = (rdir / "steps-log.csv").exists()
        done_note = ("steps-log.csv present" if done
                     else "steps-log.csv missing (driver never finished)")
    return {"ok": done and not missing and bool(expected), "done": done,
            "done_note": done_note, "expected": len(expected),
            "executed": len(executed & expected), "missing": missing[:20]}


def validate_rcs(run_dir, arm, instance):
    """Lineage-aware rc validation. Within-arm: the first execution of an
    orig (frozen-trajectory step index, stamped by annotate.py) is the
    reference pass; every re-execution of the same orig — a post-rollback
    quarter replay or a fork-child suffix — must return the same rc.
    Cross-arm (when the null arm's linear cell exists): first-pass rcs
    are compared with the null reference; a mismatch must sit in
    ACCEPTED_RC_DIVERGENCE with its root cause.
    """
    rows = [r for r in _step_records(run_dir)
            if r.get("orig") is not None
            and r.get("kind") in ("exec", "write", "edit")]
    by_orig = {}
    for r in rows:
        by_orig.setdefault(r["orig"], []).append(r)
    unexpected, accepted = [], []
    for orig, occ in sorted(by_orig.items()):
        ref = occ[0]
        for r in occ[1:]:
            if r["rc"] != ref["rc"]:
                unexpected.append({
                    "orig": orig, "kind": ref["kind"],
                    "reference": {"rc": ref["rc"], "idx": ref["idx"],
                                  "lineage": ref.get("lin")},
                    "rerun": {"rc": r["rc"], "idx": r["idx"],
                              "lineage": r.get("lin")}})
    # cross-arm vs the null reference (natural first pass, no state ops)
    ref_log = (Path(run_dir).parent / f"{instance}.null.linear"
               / "run" / "driver.log")
    cross = {"skipped": "null reference missing"}
    if ref_log.exists():
        ref_rows = [r for r in _step_records_from_file(ref_log)
                    if r.get("kind") in ("exec", "write", "edit")]
        ref_rc = {}
        for r in ref_rows:
            ref_rc.setdefault(r["orig"], r["rc"])
        mismatches = []
        for orig, occ in sorted(by_orig.items()):
            if orig in ref_rc and occ[0]["rc"] != ref_rc[orig]:
                entry = {"orig": orig, "kind": occ[0]["kind"],
                         "arm_rc": occ[0]["rc"], "null_rc": ref_rc[orig]}
                acc = ACCEPTED_RC_DIVERGENCE.get((arm, instance, orig))
                if acc and acc["rc"] == occ[0]["rc"]:
                    entry["note"] = acc["note"]
                    accepted.append(entry)
                else:
                    mismatches.append(entry)
        cross = {"mismatches": mismatches}
        unexpected.extend(mismatches)
    result = {"arm": arm, "unexpected": unexpected, "accepted": accepted,
              "cross": cross, "completeness": check_completeness(run_dir, arm)}
    (Path(run_dir) / "run" / "rc-validation.json").write_text(
        json.dumps(result, indent=1) + "\n")
    return result


def _step_records_from_file(path):
    rows = []
    for line in Path(path).read_text(errors="replace").splitlines():
        if "STEP {" in line:
            try:
                rows.append(json.loads(line.split("STEP ", 1)[1]))
            except json.JSONDecodeError:
                continue
    return rows


def file_verb_events(run_dir, stop):
    """Default verb channel: atverb files in run/ (consumed on read)."""
    rdir = run_dir / "run"
    while not stop.is_set():
        for p in sorted(rdir.glob("atverb-*.json")) if rdir.exists() else []:
            try:
                req = json.loads(p.read_text())
                p.unlink()
            except (json.JSONDecodeError, FileNotFoundError):
                continue
            yield req
        time.sleep(0.05)


def default_respond(run_dir, req, ok, extra=None):
    """Default response: go file; skipped for rollback (handler responds)."""
    if req["verb"] == "rollback":
        return
    payload = {"ok": ok}
    if extra:
        payload.update(extra)
    (run_dir / "run" / f"go-{req['seq']}.json").write_text(json.dumps(payload))


def watch_verbs(adapter, run_dir, metrics, stop):
    """Service verbs until stopped. Handler errors become failed metric
    rows and ALWAYS respond — a dead watcher must never strand the driver."""
    events = (adapter.verb_events(stop) if hasattr(adapter, "verb_events")
          else file_verb_events(run_dir, stop))
    respond = (adapter.respond if hasattr(adapter, "respond")
               else lambda req, ok, extra=None: default_respond(run_dir, req, ok, extra))
    for req in events:
        ok = True
        try:
            m = adapter.at_verb(req["verb"], req)
        except Exception as e:  # noqa: BLE001 — failures are data, not hangs
            m = {"verb": req["verb"], "latency_us": 0, "status": "failed",
                 "note": f"{type(e).__name__}: {e}"}
            ok = False
        respond_extra = m.pop("_respond", None)
        m["seq"] = req["seq"]
        m["pc"] = req.get("pc")
        metrics.append(m)
        respond(req, ok, respond_extra)
        if hasattr(adapter, "post_verb"):
            adapter.post_verb(req, m)
        time.sleep(0.05)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--adapter", choices=list(ADAPTERS), default="null")
    ap.add_argument("--instance", required=True)
    ap.add_argument("--shape", choices=["linear", "fanout", "reset"], default="linear")
    ap.add_argument("--frozen", default=str(REPO / "benchmarks/trajectory-gen/frozen"))
    ap.add_argument("--out-dir", default=str(HERE / "out"))
    ap.add_argument("--think-cap", type=float, default=0.0)
    args = ap.parse_args()

    run_dir = Path(args.out_dir) / f"{args.instance}.{args.adapter}.{args.shape}"
    if run_dir.exists():
        shutil.rmtree(run_dir)
    (run_dir / "run").mkdir(parents=True)

    sh([
        sys.executable, str(HERE / "annotate.py"),
        str(Path(args.frozen) / f"{args.instance}.steps.jsonl"),
        "--shape", args.shape, "--out-dir", str(run_dir),
    ])

    cfg = {
        "instance": args.instance,
        "shape": args.shape,
        "run_dir": run_dir,
        "think_cap": args.think_cap,
        "mirror": MIRROR,
        "driver": DRIVER,
    }
    adapter = ADAPTERS[args.adapter](cfg)
    metrics = []
    t0 = time.time()
    cell_error = None
    try:
        adapter.prepare()
        adapter.start_driver()
        stop = threading.Event()
        watcher = threading.Thread(target=watch_verbs, args=(adapter, run_dir, metrics, stop), daemon=True)
        watcher.start()
        try:
            adapter.wait_done()
        except RuntimeError as e:
            cell_error = str(e)
        stop.set()
        watcher.join(timeout=5)
    finally:
        adapter.teardown()
    wall = time.time() - t0

    perop = run_dir / "perop.csv"
    with open(perop, "w") as f:
        f.write("baseline,instance,shape,seq,verb,latency_us,store_bytes_delta,rss_bytes_delta,status\n")
        for m in metrics:
            f.write(f"{adapter.name},{args.instance},{args.shape},{m['seq']},"
                    f"{m['verb']},{m['latency_us']},{m.get('store_bytes_delta', 0)},"
                    f"{m.get('rss_bytes_delta', 0)},{m['status']}\n")
    (run_dir / "verbs-detail.jsonl").write_text(
        "\n".join(json.dumps(m) for m in metrics) + ("\n" if metrics else "")
    )
    rcval = validate_rcs(run_dir, adapter.name, args.instance)
    if rcval["unexpected"]:
        cell_error = (cell_error + "; " if cell_error else "") + (
            f"rc-validation: {len(rcval['unexpected'])} unexpected mismatches "
            f"(see run/rc-validation.json)")
    comp = rcval["completeness"]
    if not comp["ok"]:
        cell_error = (cell_error + "; " if cell_error else "") + (
            f"completeness: {comp['executed']}/{comp['expected']} steps, "
            f"{comp['done_note']}")
    summary = {
        "instance": args.instance, "adapter": adapter.name, "shape": args.shape,
        "wall_s": round(wall, 1), "verbs": len(metrics),
        "perop": perop.name,
        "rc_validation": {"unexpected": len(rcval["unexpected"]),
                          "accepted": len(rcval["accepted"])},
        "completeness": {"ok": comp["ok"], "executed": comp["executed"],
                         "expected": comp["expected"], "done": comp["done"]},
    }
    if cell_error:
        summary["error"] = cell_error
    (run_dir / "summary.json").write_text(json.dumps(summary, indent=2))
    print(json.dumps(summary, indent=2))
    if cell_error:
        sys.exit(1)


if __name__ == "__main__":
    main()
