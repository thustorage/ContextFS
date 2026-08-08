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
from adapters_git import GitCriuAdapter  # noqa: E402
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
        while not (self.run_dir / "run" / "steps-log.csv").exists():
            if time.time() - t0 > 3600:
                raise TimeoutError("driver never finished")
            r = subprocess.run(
                ["docker", "exec", self.cname, "pgrep", "-f", "replay_driver.py"],
                capture_output=True,
            )
            if r.returncode != 0:
                log = self.run_dir / "run" / "driver.log"
                tail = log.read_text()[-2000:] if log.exists() else "(no driver.log)"
                raise RuntimeError(f"driver died mid-run:\n{tail}")
            time.sleep(2)

    def teardown(self):
        if self.cname:
            sh(["docker", "rm", "-f", self.cname], check=False, capture_output=True)
        from adapters_git import collect_coverage_probes
        collect_coverage_probes(self.run_dir)


ADAPTERS = {"null": NullAdapter, "git-criu": GitCriuAdapter,
            "branchfs-criu": BranchfsCriuAdapter, "agentvfs-fc": FcAgentvfsAdapter,
            "agentenv-fc": AgentenvFcAdapter, "deltabox-sim": DeltaboxSimAdapter}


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
    summary = {
        "instance": args.instance, "adapter": adapter.name, "shape": args.shape,
        "wall_s": round(wall, 1), "verbs": len(metrics),
        "perop": perop.name,
    }
    if cell_error:
        summary["error"] = cell_error
    (run_dir / "summary.json").write_text(json.dumps(summary, indent=2))
    print(json.dumps(summary, indent=2))
    if cell_error:
        sys.exit(1)


if __name__ == "__main__":
    main()
