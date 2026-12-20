#!/usr/bin/env python3
"""agent-state harness: runs one (adapter, instance, shape) cell.

Flow:
  1. annotate the frozen trajectory per shape
  2. adapter.prepare(): bring up the sandbox (container/VM) with the
     canonical rootfs, the mirror, and the driver mounted
  3. start the replay driver inside; Runtime-backed FC delegates guest verbs
     to Rust, while legacy adapters use the compatibility watcher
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
from adapters_git import (GitCriuAdapter, cumulative_enabled,
                          cumulative_store_root, du_bytes,
                          wait_done_timeout_s)  # noqa: E402
from adapters_branchfs import BranchfsCriuAdapter  # noqa: E402
from adapters_fc import FcAgentvfsAdapter, phase0_enabled  # noqa: E402
from adapters_agentenv import AgentenvFcAdapter  # noqa: E402
from adapters_deltabox import DeltaboxSimAdapter  # noqa: E402
from adapters_osworld import OsworldAgentenvAdapter, OsworldFcAdapter, \
    OsworldNullAdapter  # noqa: E402
from adapters_tb import TbAgentenvAdapter, TbFcAdapter, TbNullAdapter  # noqa: E402
from adapters_toolathlon import (TaAgentenvAdapter, TaFcAdapter,  # noqa: E402
                                 TaNullAdapter)
from adapters_cybergym import (CgAgentenvAdapter, CgFcAdapter,  # noqa: E402
                               CgNullAdapter)
from adapters_automationbench import (AbAgentenvAdapter, AbFcAdapter,  # noqa: E402
                                      AbNullAdapter)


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

    # --------------------------------------------- cumulative store (metric)
    def cumulative_store_paths(self):
        # control arm: no store — the base's null/ dir stays empty; its
        # rows prove the sampler + csv plumbing
        if not cumulative_enabled():
            return []
        p = cumulative_store_root() / self.name
        p.mkdir(parents=True, exist_ok=True)
        return [p]

    def cumulative_store_split(self):
        if not cumulative_enabled():
            return None, None, None
        return None, None, "no store (control arm)"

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
            "agentenv-fc": AgentenvFcAdapter, "deltabox-sim": DeltaboxSimAdapter,
            "osworld-null": OsworldNullAdapter,
            "osworld-agentvfs-fc": OsworldFcAdapter,
            "osworld-agentenv-fc": OsworldAgentenvAdapter,
            "tb-null": TbNullAdapter,
            "tb-agentvfs-fc": TbFcAdapter,
            "tb-agentenv-fc": TbAgentenvAdapter,
            "ta-null": TaNullAdapter,
            "ta-agentvfs-fc": TaFcAdapter,
            "ta-agentenv-fc": TaAgentenvAdapter,
            "cg-null": CgNullAdapter,
            "cg-agentvfs-fc": CgFcAdapter,
            "cg-agentenv-fc": CgAgentenvAdapter,
            "ab-null": AbNullAdapter,
            "ab-agentvfs-fc": AbFcAdapter,
            "ab-agentenv-fc": AbAgentenvAdapter}

# Phase 5: Rust owns the default FC lifecycle and guest channel. Legacy
# file/block compatibility arms explicitly select the old Python adapter;
# AGENTSTATE_RUNTIME_ADAPTER remains a gate51/52 compatibility alias.
_runtime_mode = os.environ.get("AGENTVFS_RUNTIME", "rust")
_legacy_fc = (_runtime_mode == "legacy" or
              os.environ.get("AGENTSTATE_RUNTIME_ADAPTER") == "0" or
              os.environ.get("AGENTVFS_FC_RESTORE") == "file" or
              os.environ.get("AGENTVFS_FC_BLOCK", "0").lower()
              in ("1", "true", "on"))
if _runtime_mode not in ("rust", "legacy"):
    raise RuntimeError("AGENTVFS_RUNTIME must be rust or legacy")
if not _legacy_fc:
    from adapters_runtime import RuntimeFcAdapter
    ADAPTERS["agentvfs-fc"] = RuntimeFcAdapter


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

# OSWorld family: `find / -iname "*Bauhaus*" 2>/dev/null` (092) flips rc
# 0<->1 across restore lineages — the walk races transient /proc + /tmp
# membership, symmetric both directions, no lost-write signature.
for _orig, _rc in ((41456, 1), (68784, 0)):
    ACCEPTED_RC_DIVERGENCE[("osworld-agentvfs-fc", "092", _orig)] = {
        "rc": _rc,
        "note": "workload race: find / observes transient /proc//tmp "
                "membership; symmetric 0<->1 flips across lineages"}
# OSWorld 023 on the agentenv arm: `ping -c 3 8.8.8.8` fails rc 1 in the
# cold netns (REJECT policy) but SUCCEEDS after a snapshot restore — the
# resumed desktop's fresh netns flows (the egress fastfail shim restores
# fast-FAIL, but the route exists at all on this image). Netns restore
# mechanics, not FS fidelity — the benchmark's subject is FS/runtime.
ACCEPTED_RC_DIVERGENCE[("osworld-agentenv-fc", "023", 19927)] = {
    "rc": 0,
    "note": "netns restore leaks egress on the desktop image: cold=REJECT "
            "(ping rc 1), restored=flows (rc 0). Environment artifact of "
            "AgentENV's snapshot netns, not an FS-state divergence"}
# OSWorld 052 on the agentenv arm: `find / -iname "*travelhub*" 2>/dev/null`
# flips rc 0->1 on the restored lineage — the same transient /proc+/tmp
# membership race as 092's Bauhaus find (registered above), three rollbacks
# re-running the same step.
ACCEPTED_RC_DIVERGENCE[("osworld-agentenv-fc", "052", 17428)] = {
    "rc": 1,
    "note": "workload race: find / observes transient /proc//tmp "
            "membership on the restored lineage (092's Bauhaus class)"}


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


EXEC_KINDS = ("exec", "write", "edit", "toolcall")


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
        if m:
            done = m.group(1) == "0"
            done_note = f"ASRUN_DONE rc={m.group(1)}"
        else:
            # 2026-08-27 v24 run2 django linear: the reboot flush can eat
            # the serial tail past ASRUN_LOG_END (the exec-log dump +
            # EXECLOG_END + ASRUN_DONE) — wait_done already proceeds on
            # this race (its ASRUN_LOG_END guard; the 2026-08-26 v16
            # incident). The counted record (steps-log.csv between
            # ASRUN_LOG_BEGIN/END) is intact, and guest-init echoes the
            # DRIVER's exit code as ASRUN_DONE rc — so accept the driver's
            # own completion line (the LAST one; a reset cell replays).
            dones = re.findall(r"driver done: \d+ steps, rc=(\d+)", text)
            lost = "ASRUN_LOG_END" in text and dones
            done = bool(lost and dones[-1] == "0")
            done_note = (f"ASRUN_DONE lost in exit flush "
                         f"(driver rc={dones[-1]}, steps-log intact)"
                         if lost else "ASRUN_DONE rc=absent")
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
            and r.get("kind") in ("exec", "write", "edit", "toolcall")]
    by_orig = {}
    for r in rows:
        by_orig.setdefault(r["orig"], []).append(r)
    unexpected, accepted = [], []
    for orig, occ in sorted(by_orig.items()):
        ref = occ[0]
        for r in occ[1:]:
            if r["rc"] != ref["rc"]:
                entry = {
                    "orig": orig, "kind": ref["kind"],
                    "reference": {"rc": ref["rc"], "idx": ref["idx"],
                                  "lineage": ref.get("lin")},
                    "rerun": {"rc": r["rc"], "idx": r["idx"],
                              "lineage": r.get("lin")}}
                # the registry also covers within-arm lineage flips that
                # are workload races (rc must match the rerun's) — 092's
                # `find / -iname` reads transient /proc//tmp membership
                acc = ACCEPTED_RC_DIVERGENCE.get((arm, instance, orig))
                if acc and acc["rc"] == r["rc"]:
                    entry["note"] = acc["note"]
                    accepted.append(entry)
                else:
                    unexpected.append(entry)
    # cross-arm vs the null reference (natural first pass, no state ops)
    if arm.startswith("tb-"):
        ref_arm = "tb-null"
    elif arm.startswith("ta-"):
        ref_arm = "ta-null"
    elif arm.startswith("cg-"):
        ref_arm = "cg-null"
    elif arm.startswith("ab-"):
        ref_arm = "ab-null"
    else:
        ref_arm = "null"
    ref_log = (Path(run_dir).parent / f"{instance}.{ref_arm}.linear"
               / "run" / "driver.log")
    cross = {"skipped": "null reference missing"}
    if ref_log.exists():
        ref_rows = [r for r in _step_records_from_file(ref_log)
                    if r.get("kind") in ("exec", "write", "edit", "toolcall")]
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
    destination = run_dir / "run" / f"go-{req['seq']}.json"
    temporary = destination.with_name(f".{destination.name}.tmp-{threading.get_ident()}")
    temporary.write_text(json.dumps(payload))
    os.replace(temporary, destination)


def _cumulative_join_store(out_dir):
    """Resolve + export the run's shared store base (AS_CUMULATIVE_STORE):
    set → verbatim; else mint a stamped default ONCE per out-dir — the
    cumulative-store.json marker joins every later cell of the run to the
    same base (a fresh run: new out-dir, explicit AS_CUMULATIVE_STORE, or
    remove the marker)."""
    if os.environ.get("AS_CUMULATIVE_STORE"):
        return
    marker = out_dir / "cumulative-store.json"
    if marker.exists():
        root = json.loads(marker.read_text())["base"]
    else:
        root = str(Path("/mnt/disk/agentstate/cumulative-store")
                   / time.strftime("%Y%m%d-%H%M%S"))
        marker.write_text(json.dumps({"base": root}) + "\n")
    os.environ["AS_CUMULATIVE_STORE"] = root


def _cumulative_row(adapter, seq, verb, sample=None):
    """Append one cumulative.csv sample: total bytes of the arm's store
    path(s), plus the fs-vs-memory split when the arm defines one (empty
    columns + the arm's note otherwise). Off the verb path (called after
    respond). Runtime callers pass their event-time receipt sample."""
    out_dir = adapter.cfg["run_dir"].parent
    paths = adapter.cumulative_store_paths()
    total = sum(du_bytes(p) for p in paths) if sample is None else sample["total"]
    fs = mem = ""
    note = "no store paths" if not paths else ""
    if sample is not None:
        fs, mem = sample["fs"], sample["mem"]
        note = adapter.cumulative_store_split()[2]
    elif paths:
        f, m, n = adapter.cumulative_store_split()
        fs = "" if f is None else f
        mem = "" if m is None else m
        note = n
    csv = out_dir / "cumulative.csv"
    new = not csv.exists()
    with open(csv, "a") as fh:
        if new:
            fh.write("arm,instance,shape,seq,verb,total_store_bytes,"
                     "fs_store_bytes,mem_store_bytes,split_note\n")
        fh.write(f"{adapter.name},{adapter.cfg['instance']},"
                 f"{adapter.cfg['shape']},{seq},{verb},{total},"
                 f"{fs},{mem},{note}\n")


def _cumulative_summary(out_dir):
    """Rewrite out/cumulative-summary.json (+ console block): per arm the
    final store total, per-instance increments (instance-end rows), and
    dedup ratio = Σ standalone per-instance footprints / shared total —
    standalone = the perop store_bytes_delta sums of the same run's cells
    (per-arm semantics as recorded; see the stamped note)."""
    csv = out_dir / "cumulative.csv"
    if not csv.exists():
        return
    arms = {}
    for line in csv.read_text().splitlines()[1:]:
        r = line.split(",")
        if len(r) < 6:
            continue
        arm, inst, shape, verb, total = r[0], r[1], r[2], r[4], int(r[5])
        a = arms.setdefault(arm, {"final": 0, "end": {}, "cells": {}})
        a["final"] = total
        if verb == "instance-end":
            a["end"][inst] = total          # last instance-end wins
        a["cells"][(inst, shape)] = True
    out = {}
    for arm, a in arms.items():
        incs, prev = {}, 0
        for inst, tot in a["end"].items():  # run order
            incs[inst] = tot - prev
            prev = tot
        standalone = {}
        for inst, shape in a["cells"]:
            perop = out_dir / f"{inst}.{arm}.{shape}" / "perop.csv"
            if not perop.exists():
                continue
            standalone[inst] = standalone.get(inst, 0) + sum(
                int(r[6]) for r in
                (l.split(",") for l in perop.read_text().splitlines()[1:])
                if len(r) > 6)
        final = a["final"]
        out[arm] = {
            "final_total_bytes": final,
            "per_instance_increment_bytes": incs,
            "standalone_perop_sum_bytes": standalone,
            "dedup_ratio": round(sum(standalone.values()) / final, 3)
                           if final else None,
            "note": "dedup numerator = perop store_bytes_delta sums of the "
                    "same run (per-arm semantics as recorded: agentvfs/"
                    "branchfs/deltabox rows are store totals, git-criu's "
                    "mixes per-label dumps with repo totals); denominator = "
                    "the shared store total",
        }
    (out_dir / "cumulative-summary.json").write_text(
        json.dumps(out, indent=1) + "\n")
    print("== cumulative store ==")
    for arm, a in out.items():
        print(f"{arm}: final={a['final_total_bytes']} "
              f"increments={a['per_instance_increment_bytes']} "
              f"dedup={a['dedup_ratio']}")


def _watch_us(t0, t1):
    if t0 is None or t1 is None:
        return None
    return int((t1 - t0) * 1e6)


def _watch_queue_depth(adapter, run_dir, serial_channel):
    if serial_channel:
        return getattr(adapter, "_phase0_queue_depth", None)
    try:
        return len(list((Path(run_dir) / "run").glob("atverb-*.json")))
    except OSError:
        return None


class _WatchJournal:
    """Thread-safe buffered JSONL journal for phase0-watch.jsonl.

    Emitters append in memory only; flush() snapshots and appends pending
    records under one lock so the main thread (join timeout) and the
    watcher's final flush never duplicate or reorder lines."""

    def __init__(self, path):
        self.path = Path(path)
        self._lock = threading.Lock()
        self._pending = []

    def reset(self):
        with self._lock:
            self._pending = []
            try:
                self.path.parent.mkdir(parents=True, exist_ok=True)
                self.path.write_text("")
            except OSError:
                pass

    def append(self, rec):
        with self._lock:
            self._pending.append(rec)

    def flush(self):
        with self._lock:
            if not self._pending:
                return
            lines = "".join(json.dumps(r, separators=(",", ":")) + "\n"
                            for r in self._pending)
            try:
                self.path.parent.mkdir(parents=True, exist_ok=True)
                with open(self.path, "a") as fh:
                    fh.write(lines)
            except OSError:
                return
            self._pending = []


def _stop_watch_verbs(watcher, stop, journal, join_timeout=5):
    stop.set()
    watcher.join(timeout=join_timeout)
    if journal is not None:
        journal.flush()


def watch_verbs(adapter, run_dir, metrics, stop, journal=None):
    """Service verbs until stopped. Handler errors become failed metric
    rows and ALWAYS respond — a dead watcher must never strand the driver."""
    events = (adapter.verb_events(stop) if hasattr(adapter, "verb_events")
          else file_verb_events(run_dir, stop))
    respond = (adapter.respond if hasattr(adapter, "respond")
               else lambda req, ok, extra=None: default_respond(run_dir, req, ok, extra))
    p0 = phase0_enabled()
    serial_channel = hasattr(adapter, "verb_events")
    channel = "adapter" if serial_channel else "file"
    if p0 and journal is None:
        journal = _WatchJournal(Path(run_dir) / "phase0-watch.jsonl")
    if p0:
        journal.reset()

    def emit(event, label, req, ts, **fields):
        rec = {"ts": time.monotonic() if ts is None else ts,
               "phase": "watch", "event": event, "label": label}
        if req is not None:
            rec["verb"] = req.get("verb")
            rec["seq"] = req.get("seq")
        rec.update(fields)
        journal.append(rec)

    prev_loop = None
    try:
        for req in events:
            label = req.get("label") or req.get("verb") or ""
            if p0:
                y_ts = time.monotonic()
                emit("event_yield", label, req, y_ts,
                     queue_depth=_watch_queue_depth(adapter, run_dir,
                                                    serial_channel),
                     channel=channel, wait_us=_watch_us(prev_loop, y_ts))
                h_ts = time.monotonic()
                emit("handler_start", label, req, h_ts,
                     dispatch_us=_watch_us(y_ts, h_ts))
            ok = True
            try:
                m = adapter.at_verb(req["verb"], req)
            except Exception as e:  # noqa: BLE001 — failures are data, not hangs
                m = {"verb": req["verb"], "latency_us": 0, "status": "failed",
                     "note": f"{type(e).__name__}: {e}"}
                ok = False
            if p0:
                he_ts = time.monotonic()
                emit("handler_end", label, req, he_ts,
                     duration_us=_watch_us(h_ts, he_ts), ok=ok,
                     status=m.get("status"))
            respond_extra = m.pop("_respond", None)
            m["seq"] = req["seq"]
            m["pc"] = req.get("pc")
            metrics.append(m)
            if p0:
                r0_ts = time.monotonic()
                emit("respond_start", label, req, r0_ts)
            respond(req, ok, respond_extra)
            if p0:
                r1_ts = time.monotonic()
                emit("respond_end", label, req, r1_ts,
                     duration_us=_watch_us(r0_ts, r1_ts))
            has_post = hasattr(adapter, "post_verb")
            if p0:
                pv0_ts = time.monotonic()
                emit("post_verb_start", label, req, pv0_ts, hook=has_post)
            if has_post:
                adapter.post_verb(req, m)
            if p0:
                pv1_ts = time.monotonic()
                emit("post_verb_end", label, req, pv1_ts,
                     duration_us=_watch_us(pv0_ts, pv1_ts), hook=has_post)
            if cumulative_enabled():
                _cumulative_row(adapter, m["seq"], m["verb"])
            if p0:
                sleep0_ts = time.monotonic()
            time.sleep(0.05)
            if p0:
                nl_ts = time.monotonic()
                emit("next_loop", label, req, nl_ts,
                     body_us=_watch_us(y_ts, sleep0_ts),
                     sleep_us=_watch_us(sleep0_ts, nl_ts),
                     loop_us=_watch_us(y_ts, nl_ts),
                     queue_depth=_watch_queue_depth(adapter, run_dir,
                                                    serial_channel),
                     channel=channel)
                journal.flush()
                prev_loop = time.monotonic()
    finally:
        if p0:
            journal.flush()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--adapter", choices=list(ADAPTERS), default="null")
    ap.add_argument("--instance", required=True)
    ap.add_argument("--shape", choices=["linear", "fanout", "reset"], default="linear")
    ap.add_argument("--frozen", default=str(REPO / "benchmarks/trajectory-gen/frozen"))
    ap.add_argument("--out-dir", default=str(HERE / "out"))
    ap.add_argument("--think-cap", type=float, default=0.0)
    ap.add_argument("--cumulative", action="store_true",
                    help="cumulative store mode (AS_CUMULATIVE=1 is the env "
                         "form): cells share one persistent store base per "
                         "arm; du sampled to cumulative.csv after every verb "
                         "and instance")
    args = ap.parse_args()
    if args.cumulative:
        os.environ["AS_CUMULATIVE"] = "1"

    run_dir = Path(args.out_dir) / f"{args.instance}.{args.adapter}.{args.shape}"
    if run_dir.exists():
        shutil.rmtree(run_dir)
    (run_dir / "run").mkdir(parents=True)
    if cumulative_enabled():
        _cumulative_join_store(Path(args.out_dir))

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
        if getattr(adapter, "runtime_drives_guest", False):
            try:
                adapter.wait_done()
            except RuntimeError as e:
                cell_error = str(e)
            metrics.extend(adapter.drain_metrics())
            if cumulative_enabled():
                for metric in metrics:
                    sample = None
                    if metric.get("store_bytes_total") is not None:
                        sample = {"total": metric["store_bytes_total"],
                                  "fs": metric.get("fs_store_bytes") or 0,
                                  "mem": metric.get("mem_store_bytes") or 0}
                    _cumulative_row(adapter, metric["seq"], metric["verb"], sample)
        else:
            stop = threading.Event()
            journal = (_WatchJournal(Path(run_dir) / "phase0-watch.jsonl")
                       if phase0_enabled() else None)
            watcher = threading.Thread(
                target=watch_verbs,
                args=(adapter, run_dir, metrics, stop, journal), daemon=True)
            watcher.start()
            try:
                adapter.wait_done()
            except RuntimeError as e:
                cell_error = str(e)
            _stop_watch_verbs(watcher, stop, journal)
    finally:
        adapter.teardown()
    if cumulative_enabled():
        # instance-end sample after teardown (the store's settled state)
        _cumulative_row(adapter, "", "instance-end")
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
    if cumulative_enabled():
        # after perop.csv: the dedup numerator reads its store_bytes_delta
        _cumulative_summary(Path(args.out_dir))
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
    if cumulative_enabled():
        summary["cumulative_store_root"] = os.environ.get("AS_CUMULATIVE_STORE")
    if cell_error:
        summary["error"] = cell_error
    (run_dir / "summary.json").write_text(json.dumps(summary, indent=2))
    print(json.dumps(summary, indent=2))
    if cell_error:
        sys.exit(1)


if __name__ == "__main__":
    main()
