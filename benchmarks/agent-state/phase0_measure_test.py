#!/usr/bin/env python3
"""Unit tests for live_pss_monitor.py and phase0_measure.py.

Uses fake /proc trees, mock timing0 event/watch files, fake stderr logs and
subprocess CLI invocations; no KVM, UFFD, Firecracker or daemon required.
"""
import contextlib
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import live_pss_monitor as monitor  # noqa: E402
import phase0_measure as measure  # noqa: E402


@contextlib.contextmanager
def temp_root(prefix):
    candidates = []
    if os.environ.get("TMPDIR"):
        candidates.append(Path(os.environ["TMPDIR"]))
    candidates.append(
        Path("/mnt/disk/pando-sandbox-runtime-phase0/evidence0/tmp"))
    for base in candidates:
        try:
            base.mkdir(parents=True, exist_ok=True)
            with tempfile.TemporaryDirectory(prefix=prefix,
                                             dir=str(base)) as root:
                yield Path(root)
            return
        except OSError:
            continue
    with tempfile.TemporaryDirectory(prefix=prefix) as root:
        yield Path(root)


def make_proc(proc_root, pid, comm, ppid, argv, cwd=None, pss_kb=100,
              rss_kb=200, private_clean_kb=10, private_dirty_kb=20,
              with_smaps=True):
    entry = Path(proc_root) / str(pid)
    entry.mkdir(parents=True)
    (entry / "comm").write_text(comm + "\n")
    (entry / "stat").write_text(f"{pid} ({comm}) S {ppid} 0 0\n")
    (entry / "cmdline").write_bytes(
        b"\0".join(arg.encode() for arg in argv) + b"\0")
    if cwd is not None:
        os.symlink(str(cwd), str(entry / "cwd"))
    if with_smaps:
        (entry / "smaps_rollup").write_text(
            f"Pss: {pss_kb} kB\n"
            f"Rss: {rss_kb} kB\n"
            f"Private_Clean: {private_clean_kb} kB\n"
            f"Private_Dirty: {private_dirty_kb} kB\n")
    return entry


class FakeClock:
    def __init__(self, start=0.0, step=0.05):
        self.now = start
        self.step = step

    def __call__(self):
        return self.now

    def sleep(self, _seconds):
        self.now += self.step


def test_live_pss_roles_and_pid_detail():
    with temp_root("phase0-pss-roles-") as root:
        proc = root / "proc"
        proc.mkdir()
        make_proc(proc, 101, "firecracker", 50,
                  ["/scope/bin/firecracker", "--config", "/scope/cfg.json"],
                  cwd="/scope/sandbox-1", pss_kb=1000, rss_kb=2000,
                  private_clean_kb=10, private_dirty_kb=20)
        make_proc(proc, 102, "nydusd", 50,
                  ["/scope/bin/nydusd", "--config", "/scope/cfg.json"],
                  cwd="/scope/sandbox-1", pss_kb=300, rss_kb=500)
        make_proc(proc, 103, "memsnap", 50,
                  ["/scope/bin/memsnap", "serve", "--firecracker"],
                  cwd="/scope/sandbox-1", pss_kb=200, rss_kb=250)
        make_proc(proc, 104, "server", 1,
                  ["/scope/bin/server", "--listen", "/scope/api.sock"],
                  cwd="/scope/agentenv", pss_kb=400, rss_kb=600)
        make_proc(proc, 105, "uvm-ublk-daemon", 1,
                  ["/scope/bin/uvm-ublk-daemon"], cwd="/scope/agentenv",
                  pss_kb=50, rss_kb=80)
        make_proc(proc, 106, "agentvfs-repo", 1,
                  ["/scope/bin/agentvfs-repo", "serve"], cwd="/scope/repo",
                  pss_kb=120, rss_kb=150)
        # alias comms map to canonical roles
        make_proc(proc, 107, "control_server", 1,
                  ["/scope/bin/control_server"], cwd="/scope/agentenv",
                  pss_kb=10, rss_kb=15)
        make_proc(proc, 108, "memserve", 1,
                  ["/scope/bin/memserve"], cwd="/scope/sandbox-1",
                  pss_kb=20, rss_kb=25)
        make_proc(proc, 109, "authority", 1,
                  ["/scope/bin/authority"], cwd="/scope/repo",
                  pss_kb=30, rss_kb=35)
        # out of scope, unknown role and unreadable smaps are excluded
        make_proc(proc, 110, "firecracker", 50,
                  ["/other/bin/firecracker"], cwd="/other", pss_kb=999)
        make_proc(proc, 111, "python3", 1,
                  ["/scope/bin/python3", "script.py"], cwd="/scope",
                  pss_kb=999)
        make_proc(proc, 112, "nydusd", 50,
                  ["/scope/bin/nydusd"], cwd="/scope/sandbox-1",
                  with_smaps=False)

        processes = monitor.sample_processes(proc, matches=["/scope/"])
        pids = [item["pid"] for item in processes]
        assert pids == sorted(pids), pids
        assert len(pids) == len(set(pids)) == 9, pids
        assert 110 not in pids and 111 not in pids and 112 not in pids
        by_pid = {item["pid"]: item for item in processes}
        fc = by_pid[101]
        assert fc["ppid"] == 50, fc
        assert fc["comm"] == "firecracker", fc
        assert fc["role"] == "firecracker", fc
        assert fc["pss_bytes"] == 1000 * 1024, fc
        assert fc["rss_bytes"] == 2000 * 1024, fc
        assert fc["private_bytes"] == (10 + 20) * 1024, fc
        assert by_pid[102]["role"] == "nydusd"
        assert by_pid[103]["role"] == "memsnap"
        assert by_pid[104]["role"] == "server"
        assert by_pid[105]["role"] == "uvm-ublk-daemon"
        assert monitor.role_for_name("ublk") == "uvm-ublk-daemon"
        assert monitor.role_for_name("control_server") == "server"
        assert monitor.resolve_role("agentvfs-sandbo") == "server"
        assert monitor.role_for_name("agentvfs-sandbox") == "server"
        assert by_pid[106]["role"] == "agentvfs-repo"
        assert by_pid[107]["role"] == "server"
        assert by_pid[108]["role"] == "memsnap"
        assert by_pid[109]["role"] == "agentvfs-repo"

        roles, total = monitor.group_processes(
            processes + [dict(by_pid[101])])
        assert roles["firecracker"]["count"] == 1, roles
        assert roles["firecracker"]["pss_bytes"] == 1000 * 1024, roles
        assert roles["server"]["count"] == 2, roles
        assert roles["memsnap"]["count"] == 2, roles
        assert total["count"] == 9, total
        expected_total_pss = sum(item["pss_bytes"] for item in processes)
        assert total["pss_bytes"] == expected_total_pss, total
        assert sum(value["count"] for value in roles.values()) == 9

        deduped = monitor.dedupe_processes(
            [{"pid": 5, "role": "nydusd"}, {"pid": 5, "role": "nydusd"},
             {"pid": 2, "role": "server"}])
        assert [item["pid"] for item in deduped] == [2, 5], deduped
    print("PASS live monitor covers canonical roles, aliases, PID/PPID detail and dedupe")


def test_live_pss_peak_sampling_and_cli():
    with temp_root("phase0-pss-peaks-") as root:
        steps = [
            [
                {"pid": 11, "ppid": 1, "comm": "firecracker",
                 "role": "firecracker", "pss_bytes": 100, "rss_bytes": 120,
                 "private_bytes": 80},
                {"pid": 12, "ppid": 1, "comm": "nydusd", "role": "nydusd",
                 "pss_bytes": 50, "rss_bytes": 60, "private_bytes": 30},
            ],
            [
                {"pid": 11, "ppid": 1, "comm": "firecracker",
                 "role": "firecracker", "pss_bytes": 80, "rss_bytes": 100,
                 "private_bytes": 60},
                {"pid": 12, "ppid": 1, "comm": "nydusd", "role": "nydusd",
                 "pss_bytes": 90, "rss_bytes": 110, "private_bytes": 70},
                {"pid": 13, "ppid": 11, "comm": "agentvfs-repo",
                 "role": "agentvfs-repo", "pss_bytes": 20, "rss_bytes": 25,
                 "private_bytes": 10},
            ],
            [
                {"pid": 12, "ppid": 1, "comm": "nydusd", "role": "nydusd",
                 "pss_bytes": 60, "rss_bytes": 70, "private_bytes": 40},
            ],
        ]
        iterator = iter(steps)
        out = root / "live-pss.jsonl"
        clock = FakeClock(start=10.0, step=0.05)
        summary = monitor.run_monitor(
            proc_root=root / "unused", matches=["/scope"],
            out_path=out, seconds=0, interval=0.05, max_samples=3,
            clock=clock, wall_clock=lambda: 1000.0,
            sleep_fn=clock.sleep, sample_fn=lambda: next(iterator, []))
        rows = [json.loads(line) for line in out.read_text().splitlines()]
        assert len(rows) == 3, rows
        assert [row["sample_seq"] for row in rows] == [0, 1, 2]
        assert rows[0]["elapsed_ms"] == 0, rows[0]
        assert rows[1]["elapsed_ms"] == 50, rows[1]
        assert rows[2]["elapsed_ms"] == 100, rows[2]
        assert rows[0]["ts_unix_ms"] == 1000000
        assert rows[1]["total"]["pss_bytes"] == 190, rows[1]
        assert rows[1]["roles"]["nydusd"]["pss_bytes"] == 90, rows[1]
        assert rows[1]["groups"]["total"]["pss_bytes"] == 190, rows[1]
        assert len(rows[1]["processes"]) == 3, rows[1]
        assert summary["schema_version"] == monitor.SUMMARY_SCHEMA_VERSION
        assert summary["sample_count"] == 3, summary
        assert summary["nonempty_samples"] == 3, summary
        assert summary["interval_ms"] == 50, summary
        assert summary["stop_reason"] == "max_samples", summary
        # total peak is the 190 sample at elapsed 50 ms
        assert summary["total_peak"]["pss_bytes"] == 190, summary
        assert summary["total_peak"]["sample_seq"] == 1, summary
        assert summary["total_peak"]["elapsed_ms"] == 50, summary
        assert summary["total_peak"]["pids"] == [11, 12, 13], summary
        # per-role peaks are tracked independently of the total peak
        assert summary["role_peaks"]["firecracker"]["pss_bytes"] == 100
        assert summary["role_peaks"]["firecracker"]["sample_seq"] == 0
        assert summary["role_peaks"]["firecracker"]["pids"] == [11]
        assert summary["role_peaks"]["nydusd"]["pss_bytes"] == 90
        assert summary["role_peaks"]["nydusd"]["sample_seq"] == 1
        assert summary["role_peaks"]["nydusd"]["pids"] == [12]
        assert summary["role_peaks"]["agentvfs-repo"]["pss_bytes"] == 20
        assert summary["role_peaks"]["agentvfs-repo"]["sample_seq"] == 1
        for role in monitor.CANONICAL_ROLES:
            assert role in summary["role_peaks"], role
        assert summary["role_peaks"]["server"]["sample_seq"] is None
        assert summary["max_firecracker_count"] == 1
        assert summary["peak"]["sample_seq"] == 1
        assert summary["peak"]["groups"]["total"]["pss_bytes"] == 190
        summary_file = out.with_suffix(".summary.json")
        assert summary_file.is_file(), summary_file
        assert json.loads(summary_file.read_text())["sample_count"] == 3

        # stop-file terminates the loop after the first sample
        stop = root / "stop"
        stop_out = root / "stop.jsonl"
        clock2 = FakeClock(start=0.0, step=0.01)

        def sampling_once():
            stop.write_text("stop\n")
            return steps[0]

        stop_summary = monitor.run_monitor(
            proc_root=root / "unused", matches=[], out_path=stop_out,
            seconds=0, interval=0.01, stop_file=stop, clock=clock2,
            wall_clock=lambda: 1.0, sleep_fn=clock2.sleep,
            sample_fn=sampling_once)
        assert stop_summary["sample_count"] == 1, stop_summary
        assert stop_summary["stop_reason"] == "stop_file", stop_summary

        # CLI integration with a fake proc root
        fake_proc = root / "proc"
        fake_proc.mkdir()
        make_proc(fake_proc, 21, "firecracker", 1,
                  ["/scope/bin/firecracker"], cwd="/scope", pss_kb=500,
                  rss_kb=700)
        cli_out = root / "cli-pss.jsonl"
        env = {key: value for key, value in os.environ.items()
               if not key.startswith("PYTHON")}
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        result = subprocess.run(
            [sys.executable, str(Path(monitor.__file__)),
             "--proc-root", str(fake_proc), "--match", "/scope/",
             "--out", str(cli_out), "--max-samples", "1",
             "--interval", "0.001", "--quiet"],
            capture_output=True, text=True, env=env, timeout=30)
        assert result.returncode == 0, result.stderr
        cli_rows = [json.loads(line)
                    for line in cli_out.read_text().splitlines()]
        assert len(cli_rows) == 1, cli_rows
        assert cli_rows[0]["roles"]["firecracker"]["pss_bytes"] == 500 * 1024
        cli_summary = json.loads(
            cli_out.with_suffix(".summary.json").read_text())
        assert cli_summary["role_peaks"]["firecracker"]["pss_bytes"] == 500 * 1024
    print("PASS live monitor 50ms sampling, per-role/total peaks, stop-file and CLI")


def _event(ts, phase, event, label, **fields):
    row = {"ts": ts, "phase": phase, "event": event, "label": label}
    row.update(fields)
    return row


def _span(phase, label, stage, start_ts, duration_us, **fields):
    end_ts = start_ts + duration_us / 1_000_000.0
    return [
        _event(start_ts, phase, f"{stage}_start", label, **fields),
        _event(end_ts, phase, f"{stage}_end", label,
               duration_us=duration_us, **fields),
    ]


def _watch_record(base_ts, seq, verb, label, dispatch_us, handler_us,
                  respond_us, post_us, loop_us, wait_us=100, body_us=500,
                  sleep_us=50000, queue_depth=0, include_seq=True):
    events = []
    ident = {}
    if include_seq:
        ident["seq"] = seq
    ident["verb"] = verb

    def add(offset, event, **fields):
        row = {"ts": base_ts + offset / 1_000_000.0, "phase": "watch",
               "event": event, "label": label}
        row.update(fields)
        row.update(ident)
        events.append(row)

    add(0, "event_yield", queue_depth=queue_depth, channel="adapter",
        wait_us=wait_us)
    add(1000, "handler_start", dispatch_us=dispatch_us)
    add(1000 + handler_us, "handler_end", duration_us=handler_us, ok=True,
        status="ok")
    add(1000 + handler_us + 500, "respond_start")
    add(1000 + handler_us + 500 + respond_us, "respond_end",
        duration_us=respond_us)
    add(1000 + handler_us + respond_us + 1000, "post_verb_start",
        hook="mem_land")
    add(1000 + handler_us + respond_us + 1000 + post_us,
        "post_verb_end", duration_us=post_us, hook="mem_land")
    add(1000 + handler_us + respond_us + 1000 + post_us + 1000,
        "next_loop", body_us=body_us, sleep_us=sleep_us, loop_us=loop_us,
        queue_depth=queue_depth, channel="adapter")
    return events


def build_mock_cell(root):
    cell = root / "out" / "inst-x.agentvfs-fc.fanout"
    run = cell / "run"
    run.mkdir(parents=True)
    summary = {
        "instance": "inst-x", "adapter": "agentvfs-fc", "shape": "fanout",
        "wall_s": 12.3, "verbs": 4, "perop": "perop.csv",
    }
    (cell / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    (cell / "prepare.json").write_text(json.dumps({"prepare_s": 12.5}) + "\n")
    baseline = {
        "snap_us": 1700000, "split_us": 1300000,
        "manifest": "a" * 64, "fs_root": "b" * 64, "store_bytes": 99999,
    }
    (run / "prepare-baseline.json").write_text(
        json.dumps(baseline, indent=1) + "\n")
    verbs = [
        {"verb": "checkpoint", "label": "c1", "seq": 1,
         "latency_us": 500000, "live": True, "snap_type": "Diff",
         "fs_root": "b" * 64, "manifest": "m" * 64,
         "store_bytes_delta": 1234, "rss_bytes_delta": 0, "status": "ok",
         "prefault_proof": "swap-clean-guest", "dump_us": 0, "fs_us": 5000},
        {"verb": "fork", "label": "f1", "seq": 2, "n": 2,
         "resume_step": 11, "fork_len": 2, "latency_us": 900000,
         "children": [
             {"idx": 1, "load_us": 5000, "done_us": 200000,
              "store_bytes": 10, "served_bytes": 20, "done": True,
              "wedged": False},
             {"idx": 2, "load_us": 6000, "done_us": 210000,
              "store_bytes": 11, "served_bytes": 21, "done": True,
              "wedged": False},
         ],
         "store_bytes_delta": 21, "rss_bytes_delta": 0, "status": "ok"},
        {"verb": "checkpoint", "label": "c2", "seq": 3,
         "latency_us": 300000, "live": True, "snap_type": "Diff",
         "store_bytes_delta": 2345, "rss_bytes_delta": 0, "status": "ok"},
        {"verb": "rollback", "label": "c1", "seq": 4,
         "latency_us": 70000, "fs_us": 5000, "inplace": True,
         "drain": True, "drain_us": 30000, "store_bytes_delta": 0,
         "rss_bytes_delta": 0, "status": "ok"},
    ]
    (cell / "verbs-detail.jsonl").write_text(
        "\n".join(json.dumps(v) for v in verbs) + "\n")
    (cell / "perop.csv").write_text(
        "baseline,instance,shape,seq,verb,latency_us,store_bytes_delta,"
        "rss_bytes_delta,status\n"
        + "".join(
            f"agentvfs-fc,inst-x,fanout,{v['seq']},{v['verb']},"
            f"{v['latency_us']},{v['store_bytes_delta']},"
            f"{v['rss_bytes_delta']},{v['status']}\n" for v in verbs))
    cfg = {
        "version": 2,
        "agentvfs": {
            "store": str(root / "store"), "branch": "main", "dax": True,
        },
    }
    (run / "cfg.json").write_text(json.dumps(cfg) + "\n")
    (root / "store").mkdir()
    (root / "store" / "version").write_text("5\n")

    labels = {
        "restore_mode": "uffd", "rollback_mode": "inplace_fs",
        "ckpt_mode": "live_defer", "block": False, "dax": True, "live": True,
        "track_dirty": True, "live_prefault": True, "async_land": True,
        "sparse": True, "pool_size": 1,
    }
    events = []
    # prepare spans
    events += _span("prepare", "prepare", "prepare", 100.0, 900000,
                    labels=labels)
    events += _span("prepare", "prepare", "fixture_check", 100.01, 10000)
    events += _span("prepare", "prepare", "nydusd", 100.02, 400000)
    events += _span("prepare", "prepare", "fc", 100.1, 300000)
    events += _span("prepare", "prepare", "fc_config", 100.2, 50000)
    events += _span("prepare", "prepare", "boot_wait", 100.3, 200000)
    events += _span("prepare", "prepare", "settled_wait", 100.4, 150000)
    events += _span("prepare", "prepare", "baseline", 100.5, 500000)
    events += _span("prepare", "prepare", "baseline_pause_patch", 100.51, 5000)
    events += _span("prepare", "prepare", "baseline_snapshot_create",
                    100.52, 400000)
    events += _span("prepare", "prepare", "baseline_resume_patch",
                    100.53, 5000)
    events += _span("prepare", "prepare", "baseline_split", 100.54, 1300000)
    events += _span("prepare", "prepare", "baseline_store_du", 100.55, 1000)
    # checkpoint c1
    events += _span("checkpoint", "c1", "checkpoint", 110.0, 250000,
                    mode="live_defer", labels=labels)
    for stage, duration in (
        ("pause_patch", 5000), ("snapshot_create", 3000),
        ("runtime_prepare", 4000), ("dirty_fetch", 6000),
        ("live_memfd", 1000), ("prefault", 8000),
        ("capture_split", 120000), ("present_census", 2000),
        ("resume_patch", 7000), ("store_du", 500),
        ("runtime_publish", 6000),
    ):
        events += _span("checkpoint", "c1", stage, 110.01, duration)
    events.append(_event(
        110.2, "checkpoint", "pause_window", "c1",
        full_pause_window_us=200000, paused_interval_us=180000,
        breakdown={
            "pause_patch_us": 5000, "snapshot_create_us": 3000,
            "runtime_prepare_us": 4000, "dirty_fetch_us": 6000,
            "prefault_us": 8000, "capture_split_us": 120000,
            "file_split_us": 0, "present_census_us": 2000,
            "resume_patch_us": 7000,
        }))
    # checkpoint c2
    events += _span("checkpoint", "c2", "checkpoint", 111.0, 150000,
                    mode="live_defer", labels=labels)
    events += _span("checkpoint", "c2", "capture_split", 111.01, 80000)
    events.append(_event(
        111.2, "checkpoint", "pause_window", "c2",
        full_pause_window_us=120000, paused_interval_us=100000,
        breakdown={
            "pause_patch_us": 4000, "snapshot_create_us": 2500,
            "runtime_prepare_us": 3000, "dirty_fetch_us": 2500,
            "prefault_us": 4000, "capture_split_us": 80000,
            "file_split_us": 0, "present_census_us": 1500,
            "resume_patch_us": 3500,
        }))
    # fork f1
    events += _span("fork", "f1", "fork", 120.0, 300000,
                    mode="uffd_family_serve", labels=labels)
    for stage, duration in (
        ("setup", 10000), ("family_serve", 12000),
        ("family_serve_wait", 20000), ("spawn_join", 5000), ("go", 2000),
        ("children_wait", 200000),
    ):
        events += _span("fork", "f1", stage, 120.01, duration)
    for idx, spawn_us, load_us in ((1, 15000, 5000), (2, 16000, 6000)):
        events += _span("fork", "f1", "child_spawn", 120.02, spawn_us,
                        idx=idx)
        events += _span("fork", "f1", "child_load", 120.03, load_us, idx=idx)
    events.append(_event(120.25, "fork", "child_done", "f1", idx=1,
                         done_us=200000, done=True, wedged=False))
    events.append(_event(120.26, "fork", "child_done", "f1", idx=2,
                         done_us=210000, done=True, wedged=False))
    # rollback c1
    events += _span("rollback", "c1", "rollback", 130.0, 70000,
                    mode="inplace_fs", labels=labels)
    for stage, duration in (
        ("drain_wait", 30000), ("nydusd", 6000),
        ("inplace_rollback_api", 10000), ("resume_patch", 4000),
        ("go_write", 1000),
    ):
        events += _span("rollback", "c1", stage, 130.01, duration)
    events.append(_event(130.5, "rollback", "resume_fence", "c1",
                         reason="test-only"))
    (cell / "phase0-events.jsonl").write_text(
        "\n".join(json.dumps(row) for row in events) + "\n")

    watch = []
    watch += _watch_record(200.0, 1, "checkpoint", "c1",
                           dispatch_us=1000, handler_us=100000,
                           respond_us=1000, post_us=100000, loop_us=254000)
    watch += _watch_record(201.0, 3, "checkpoint", "c2",
                           dispatch_us=400, handler_us=50000,
                           respond_us=800, post_us=40000, loop_us=120000,
                           queue_depth=1)
    watch += _watch_record(202.0, 4, "rollback", "c1",
                           dispatch_us=300, handler_us=20000,
                           respond_us=500, post_us=10000, loop_us=60000)
    fork_watch = _watch_record(203.0, 2, "fork", "f1",
                               dispatch_us=2000, handler_us=150000,
                               respond_us=700, post_us=60000, loop_us=260000,
                               include_seq=False)
    watch += fork_watch
    (cell / "phase0-watch.jsonl").write_text(
        "\n".join(json.dumps(row) for row in watch) + "\n")

    (run / "split-legs.log").write_text(
        "map_guest_mem 1.000\n"
        "parent_head 10.000\n"
        "present_set 0.500\n"
        "meta present=10 0.001\n"
        "hash_walk 50.000\n"
        "walk_misses=5 miss_bytes=1000 0.002\n"
        "assemble_hashes 2.000\n"
        "assemble_recs 0.500\n"
        "commit 3.000\n"
        "map_guest_mem 0.800\n"
        "parent_head 5.000\n"
        "present_set 0.400\n"
        "hash_walk 25.000\n"
        "assemble_hashes 1.000\n"
        "assemble_recs 0.300\n"
        "commit 2.500\n")
    (run / "nydusd.stderr.log").write_text(
        "noise\n"
        "memstore open: 12.500 ms (base 100 entries, delta 20 entries)\n"
        "memstore open: 3.25 ms (base 100 entries, delta 5 entries)\n")
    (run / "serve-c1.log").write_text(
        "memstore open: 7.000 ms (base 10 entries, delta 2 entries)\n")
    (run / "split-c1.stderr.log").write_text(
        "memstore open: 1.5 ms (base 5 entries, delta 0 entries)\n")
    (run / "prefault-plan-c1.stderr.log").write_text(
        "memstore open: 2.0 ms (base 5 entries, delta 0 entries) "
        "pid=321 root=/scope/store label=c1\n")

    # PSS samples + summary produced by the real monitor path
    pss_out = cell / "live-pss.jsonl"
    pss_steps = [
        [{"pid": 301, "ppid": 1, "comm": "firecracker",
          "role": "firecracker", "pss_bytes": 100 * 1024,
          "rss_bytes": 150 * 1024, "private_bytes": 80 * 1024},
         {"pid": 302, "ppid": 1, "comm": "nydusd", "role": "nydusd",
          "pss_bytes": 50 * 1024, "rss_bytes": 60 * 1024,
          "private_bytes": 20 * 1024}],
        [{"pid": 301, "ppid": 1, "comm": "firecracker",
          "role": "firecracker", "pss_bytes": 80 * 1024,
          "rss_bytes": 120 * 1024, "private_bytes": 60 * 1024},
         {"pid": 302, "ppid": 1, "comm": "nydusd", "role": "nydusd",
          "pss_bytes": 90 * 1024, "rss_bytes": 100 * 1024,
          "private_bytes": 70 * 1024},
         {"pid": 303, "ppid": 1, "comm": "server", "role": "server",
          "pss_bytes": 30 * 1024, "rss_bytes": 40 * 1024,
          "private_bytes": 10 * 1024}],
    ]
    pss_iter = iter(pss_steps)
    pss_clock = FakeClock(start=5.0, step=0.05)
    monitor.run_monitor(
        proc_root=root / "unused", matches=["/scope"], out_path=pss_out,
        seconds=0, interval=0.05, max_samples=2, clock=pss_clock,
        wall_clock=lambda: 1234.0, sleep_fn=pss_clock.sleep,
        sample_fn=lambda: next(pss_iter, []))
    return cell


def test_phase0_measure_aggregate_end_to_end():
    with temp_root("phase0-measure-e2e-") as root:
        cell = build_mock_cell(root)
        repo = root / "repo"
        repo.mkdir()
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        subprocess.run(["git", "-C", str(repo), "config", "user.email",
                        "test@example.com"], check=True)
        subprocess.run(["git", "-C", str(repo), "config", "user.name",
                        "test"], check=True)
        (repo / "file.txt").write_text("clean\n")
        subprocess.run(["git", "-C", str(repo), "add", "file.txt"],
                       check=True)
        subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m",
                        "init"], check=True)
        repo_rev = subprocess.run(
            ["git", "-C", str(repo), "rev-parse", "HEAD"],
            capture_output=True, text=True, check=True).stdout.strip()

        binary = root / "fake-firecracker"
        binary.write_bytes(b"fake-firecracker-binary-content\n")
        binary_sha = hashlib.sha256(binary.read_bytes()).hexdigest()
        fixture = root / "fixture"
        (fixture / "sub").mkdir(parents=True)
        (fixture / "vmlinuz").write_bytes(b"kernel")
        (fixture / "sub" / "boot.rafs").write_bytes(b"rafs")
        fixture_digest = hashlib.sha256()
        lines = []
        for rel, content in (("sub/boot.rafs", b"rafs"),
                             ("vmlinuz", b"kernel")):
            lines.append(
                f"file\0{rel}\0{len(content)}\0"
                f"{hashlib.sha256(content).hexdigest()}")
        fixture_digest.update(("\n".join(lines) + "\n").encode())
        fixture_sha = fixture_digest.hexdigest()

        evidence_out = cell / "phase0-evidence.json"
        env = {key: value for key, value in os.environ.items()
               if not key.startswith(("AGENTVFS_", "AS_"))}
        env.update({
            "PYTHONDONTWRITEBYTECODE": "1",
            "AGENTVFS_FC_RESTORE": "file",
            "AGENTVFS_FC_ROLLBACK": "restore",
            "AGENTVFS_FC_CKPT": "fs",
            "AGENTVFS_FC_POOL": "8",
            "AGENTVFS_FC_DAX": "0",
            "AGENTVFS_FC_TRACK": "0",
            "AGENTVFS_MEM_SPARSE": "0",
            "AGENTVFS_STORE_ZSTD": "0",
        })
        result = subprocess.run(
            [sys.executable, str(Path(measure.__file__)),
             "--cell-dir", str(cell), "--evidence-out", str(evidence_out),
             "--kind", "legacy_baseline",
             "--binary", f"firecracker={binary}",
             "--fixture", f"root={fixture}",
             "--repo-root", str(repo),
             "--label", "abba_arm=base", "--label", "run_index=1",
             "--quiet"],
            capture_output=True, text=True, env=env, timeout=60)
        assert result.returncode == 0, result.stderr + result.stdout
        evidence = json.loads(evidence_out.read_text())

        assert evidence["schema_version"] == "phase0-evidence-v1"
        assert evidence["kind"] == "legacy_baseline", evidence["kind"]
        assert evidence["runtime_path_evidence"] is False
        assert evidence["performance_claim"] == "none"
        assert evidence["improvement_claimed"] is False
        assert evidence["scenario_id"] == "inst-x.agentvfs-fc.fanout"
        assert evidence["parse_errors"] == [], evidence["parse_errors"]

        # provenance: git, binary and fixture hashes, host labels
        git = evidence["provenance"]["git"]
        assert git["available"] is True, git
        assert git["rev"] == repo_rev, git
        assert git["worktree_clean"] is True, git
        assert git["dirty_files"] == []
        (repo / "dirty.txt").write_text("dirty\n")
        dirty_git = measure.collect_git_provenance(repo)
        assert dirty_git["worktree_clean"] is False, dirty_git
        assert len(dirty_git["dirty_files"]) == 1, dirty_git
        binaries = evidence["provenance"]["binaries"]
        assert binaries["firecracker"]["sha256"] == binary_sha, binaries
        assert binaries["firecracker"]["size_bytes"] == len(
            b"fake-firecracker-binary-content\n")
        fixtures = evidence["provenance"]["fixtures"]
        assert fixtures["root"]["type"] == "dir", fixtures
        assert fixtures["root"]["sha256"] == fixture_sha, fixtures
        assert fixtures["root"]["file_count"] == 2, fixtures
        host = evidence["provenance"]["host"]
        assert "kernel" in host and "cpus" in host, host
        assert "kvm" in host and "userfaultfd" in host, host
        assert "AGENTVFS_FC_RESTORE" in evidence["provenance"]["env"]

        # observed event labels beat env fallbacks; store version wins
        labels = evidence["labels"]
        assert labels["restore_mode"] == "uffd", labels["restore_mode"]
        assert labels["ckpt_mode"] == "live_defer", labels["ckpt_mode"]
        assert labels["checkpoint_mode"] == "live_defer"
        assert labels["rollback_mode"] == "inplace_fs"
        assert labels["pool_size"] == 1, labels["pool_size"]
        assert labels["sparse"] is True, labels["sparse"]
        assert labels["dax"] is True, labels["dax"]
        assert labels["track_dirty"] is True, labels["track_dirty"]
        assert labels["abba_arm"] == "base"
        assert labels["run_index"] == "1"
        assert labels["store"]["branch"] == "main", labels["store"]
        assert labels["store_version"] == "5", labels["store_version"]
        assert labels["compression"] == "zstd", labels["compression"]
        assert labels["store"]["identity_v4"] is True
        assert labels["store"]["compacted"] is False
        assert labels["store"]["compression_source"] == "version-file"
        assert labels["rollback_modes_observed"] == ["inplace_fs"]
        assert labels["snap_types_observed"] == ["Diff"]

        # prepare decomposition + baseline + store opens
        prepare = evidence["prepare"]
        assert prepare["available"] is True
        assert prepare["prepare_s"] == 12.5
        assert prepare["total_us"] == 12500000
        assert prepare["phases_us"]["fixture_check"] == 10000
        assert prepare["phases_us"]["nydusd_start"] == 400000
        assert prepare["phases_us"]["fc_start"] == 300000
        assert prepare["phases_us"]["baseline_split"] == 1300000
        assert prepare["phases_us"]["prepare"] == 900000
        assert prepare["baseline"]["snap_us"] == 1700000
        assert prepare["baseline"]["split_us"] == 1300000
        assert prepare["baseline"]["phases_us"]["baseline_pause_patch"] == 5000
        opens = evidence["store_opens"]
        assert opens["count"] == 5, opens
        assert opens["total_ms"] == 26.25, opens
        assert opens["max_ms"] == 12.5, opens
        assert opens["by_role"]["nydusd"]["count"] == 2, opens["by_role"]
        assert opens["by_role"]["nydusd"]["total_ms"] == 15.75
        assert opens["by_role"]["memsnap"]["count"] == 3
        assert opens["by_role"]["memsnap"]["total_ms"] == 10.5
        kv_open = [item for item in opens["opens"]
                   if item.get("pid") == 321][0]
        assert kv_open["role"] == "memsnap", kv_open
        assert kv_open["root"] == "/scope/store", kv_open
        assert kv_open["label"] == "c1", kv_open
        assert prepare["store_opens"]["count"] == 5

        verbs = evidence["verbs"]
        assert len(verbs) == 4, verbs
        c1, fork, c2, rollback = verbs
        assert c1["label"] == "c1" and c1["verb"] == "checkpoint"
        assert c1["pause"]["full_pause_window_us"] == 200000, c1["pause"]
        assert c1["pause"]["paused_interval_us"] == 180000
        assert c1["pause"]["breakdown_us"]["snapshot_create"] == 3000
        assert c1["pause"]["breakdown_us"]["capture_split"] == 120000
        assert c1["pause"]["breakdown_us"]["file_split"] == 0
        assert c1["timings_us"]["dirty_fetch"] == 6000, c1["timings_us"]
        assert c1["timings_us"]["runtime_publish"] == 6000
        assert c1["timings_us"]["store_du"] == 500
        assert c1["split_legs_ms"]["hash_walk"] == 50, c1["split_legs_ms"]
        assert c1["split_legs_ms"]["parent_head"] == 10
        assert c1["split_legs_ms"]["map_guest_mem"] == 1
        assert c1["split_legs_ms"]["meta"] == 0.001
        assert c1["split_legs_ms"]["walk_misses"] == 0.002
        assert c1["watch"]["seq"] == 1, c1["watch"]
        assert c1["watch"]["dispatch_us"] == 1000, c1["watch"]
        assert c1["watch"]["handler_us"] == 100000
        assert c1["watch"]["respond_us"] == 1000
        assert c1["watch"]["post_verb_us"] == 100000
        assert c1["watch"]["loop_us"] == 254000
        assert c1["watch"]["wait_us"] == 100
        assert c1["watch"]["queue_depth"] == 0
        assert c1["watch"]["channel"] == "adapter"
        assert c1["watch"]["hook"] == "mem_land"
        assert c1["watch"]["markers_us"]["event_yield"] == 200000000
        assert c1["original_fields"]["latency_us"] == 500000

        assert fork["fork"]["n"] == 2, fork["fork"]
        assert fork["fork"]["setup_us"] == 10000
        assert fork["fork"]["family_serve_us"] == 12000
        assert fork["fork"]["family_serve_wait_us"] == 20000
        assert fork["fork"]["spawn_join_us"] == 5000
        assert fork["fork"]["go_us"] == 2000
        assert fork["fork"]["children_done_us"] == 200000
        assert fork["fork"]["children_timings_us"]["1"] == {
            "child_load": 5000, "child_spawn": 15000}, fork["fork"]
        assert fork["fork"]["children_timings_us"]["2"] == {
            "child_load": 6000, "child_spawn": 16000}
        assert len(fork["fork"]["child_done_events"]) == 2
        assert fork["fork"]["mode"] == "uffd_family_serve"
        assert fork["watch"]["dispatch_us"] == 2000, fork["watch"]

        assert c2["split_legs_ms"]["hash_walk"] == 25, c2["split_legs_ms"]
        assert c2["pause"]["full_pause_window_us"] == 120000
        assert c2["watch"]["dispatch_us"] == 400, c2["watch"]
        assert c2["watch"]["queue_depth"] == 1

        assert rollback["rollback"]["mode"] == "inplace_fs"
        assert rollback["rollback"]["drain_us"] == 30000
        assert rollback["rollback"]["timings_us"]["drain_wait"] == 30000
        assert rollback["rollback"]["timings_us"]["nydusd_start"] == 6000
        assert rollback["rollback"]["timings_us"][
            "inplace_rollback_api"] == 10000
        assert rollback["resume_fence"]["fields"]["reason"] == "test-only"
        assert rollback["watch"]["dispatch_us"] == 300

        split = evidence["split_legs"]
        assert split["available"] is True
        assert split["episode_count"] == 2, split
        assert split["totals_ms"]["hash_walk"] == 75, split["totals_ms"]
        assert split["assignment"] == "sequential_checkpoint_order"
        assert [item["seq"] for item in split["assigned"]] == [1, 3]

        watcher = evidence["watcher"]
        assert watcher["available"] is True
        assert watcher["event_count"] == 32, watcher["event_count"]
        assert watcher["record_count"] == 4, watcher["record_count"]
        assert watcher["channels"] == ["adapter"]
        assert watcher["hooks"] == ["mem_land"]
        assert watcher["queue_depth"]["max"] == 1
        assert watcher["dispatch_us"]["max_us"] == 2000, watcher["dispatch_us"]
        assert watcher["dispatch_us"]["min_us"] == 300
        assert watcher["handler_us"]["max_us"] == 150000
        assert len(watcher["records"]) == 4

        pss = evidence["pss"]
        assert pss["available"] is True, pss
        assert pss["computed_from_samples"] is False, pss
        assert pss["sample_file"] == "live-pss.jsonl", pss
        assert pss["summary_file"] == "live-pss.summary.json", pss
        assert pss["interval_ms"] == 50, pss
        assert pss["sample_count"] == 2, pss
        assert pss["total_peak"]["pss_bytes"] == 200 * 1024, pss
        assert pss["role_peaks"]["firecracker"]["pss_bytes"] == 100 * 1024
        assert pss["role_peaks"]["nydusd"]["pss_bytes"] == 90 * 1024
        assert pss["role_peaks"]["server"]["pss_bytes"] == 30 * 1024
        assert pss["role_peaks"]["firecracker"]["pids"] == [301]

        raw = evidence["raw_evidence"]
        roles = {entry["role"] for entry in raw["files"]}
        for role in ("perop", "verbs_detail", "cell_summary", "prepare",
                     "prepare_baseline", "phase0_events", "phase0_watch",
                     "split_legs", "pss_samples", "pss_summary", "cfg",
                     "stderr_log"):
            assert role in roles, (role, roles)
        assert raw["missing"] == [], raw["missing"]
        assert any(entry["path"].endswith("nydusd.stderr.log")
                   for entry in raw["files"])
        for entry in raw["files"]:
            assert entry["exists"] is True, entry
            assert entry["sha256"], entry

        # runtime_path is a separate evidence class, never a perf claim
        runtime_evidence = measure.build_evidence(
            cell, kind="runtime_path", labels={"adapter": "agentvfs-fc"},
            env={}, repo_root=repo, errors=[])
        assert runtime_evidence["kind"] == "runtime_path"
        assert runtime_evidence["runtime_path_evidence"] is True
        assert runtime_evidence["performance_claim"] == "none"
        assert runtime_evidence["improvement_claimed"] is False
        assert runtime_evidence["labels"]["kind_source"] == "cli"
    print("PASS phase0_measure aggregates mock events/watch/split/stderr/PSS + provenance")


def test_phase0_measure_env_fallback_kind_and_pss_fallback():
    with temp_root("phase0-measure-fallback-") as root:
        env = {
            "AGENTVFS_FC_RESTORE": "file",
            "AGENTVFS_FC_ROLLBACK": "restore",
            "AGENTVFS_FC_CKPT": "fs",
            "AGENTVFS_FC_POOL": "4",
            "AGENTVFS_STORE_ZSTD": "0",
            "AGENTVFS_MEM_SPARSE": "0",
            "AGENTVFS_FC_PREFAULT": "0",
            "AGENTVFS_FC_TRACK": "0",
            "AGENTVFS_FC_DAX": "0",
        }
        empty_cell = root / "empty.agentvfs-fc.linear"
        empty_cell.mkdir()
        evidence = measure.build_evidence(
            empty_cell, labels={"adapter": "agentvfs-fc"},
            env=env, repo_root=root / "no-git", errors=[])
        assert evidence["kind"] == "legacy_baseline"
        assert evidence["runtime_path_evidence"] is False
        assert evidence["labels"]["kind_source"] == "default"
        labels = evidence["labels"]
        assert labels["restore_mode"] == "file", labels
        assert labels["rollback_mode"] == "restore_file", labels
        assert labels["ckpt_mode"] == "fs_only", labels
        assert labels["pool_size"] == 0, labels
        assert labels["compression"] == "none", labels
        assert labels["sparse"] is False, labels
        assert labels["prefault_policy"] == "opt_out", labels
        assert labels["track_dirty"] is False, labels
        assert labels["dax"] is False, labels
        assert evidence["prepare"]["available"] is False
        assert evidence["verbs"] == []
        assert evidence["pss"]["available"] is False
        assert evidence["pss"]["role_peaks"] == {}
        assert evidence["provenance"]["git"]["available"] is False
        assert evidence["raw_evidence"]["file_count"] == 0
        assert set(measure.EXPECTED_EVIDENCE_ROLES).issubset(
            set(evidence["raw_evidence"]["missing"]))

        # legacy PSS samples/summary without role_peaks are recomputed
        legacy_cell = root / "legacy.agentvfs-fc.reset"
        legacy_cell.mkdir()
        rows = [
            {"elapsed_ms": 0, "groups": {
                "firecracker": {"count": 1, "pss_bytes": 1000,
                                "rss_bytes": 1200},
                "total": {"count": 1, "pss_bytes": 1000, "rss_bytes": 1200}}},
            {"elapsed_ms": 50, "groups": {
                "firecracker": {"count": 2, "pss_bytes": 1500,
                                "rss_bytes": 1700},
                "total": {"count": 2, "pss_bytes": 1500, "rss_bytes": 1700}}},
        ]
        (legacy_cell / "live.jsonl").write_text(
            "\n".join(json.dumps(row) for row in rows) + "\n")
        (legacy_cell / "live.summary.json").write_text(json.dumps({
            "matches": ["/scope"], "sample_count": 2, "nonempty_samples": 2,
            "peak": {"elapsed_ms": 50, "groups": rows[1]["groups"]},
            "max_firecracker_count": 2,
        }) + "\n")
        legacy_evidence = measure.build_evidence(
            legacy_cell, kind="runtime_path", env={}, repo_root=root / "no-git",
            errors=[])
        pss = legacy_evidence["pss"]
        assert pss["available"] is True, pss
        assert pss["computed_from_samples"] is True, pss
        assert pss["sample_count"] == 2, pss
        assert pss["interval_ms"] is None
        assert pss["total_peak"]["pss_bytes"] == 1500, pss
        assert pss["total_peak"]["count"] == 2
        assert pss["role_peaks"]["firecracker"]["pss_bytes"] == 1500, pss
        assert pss["role_peaks"]["firecracker"]["sample_seq"] == 1
        assert legacy_evidence["runtime_path_evidence"] is True
    print("PASS phase0_measure env fallback labels, kind separation and PSS fallback")


def test_phase0_measure_parser_helpers():
    record = measure._parse_memstore_open_line(
        "memstore open: 4.25 ms (base 12 entries, delta 3 entries) "
        "pid=77 role=memsnap root=/x/store label=c9", "split-c9.stderr.log", 4)
    assert record["ms"] == 4.25, record
    assert record["base_entries"] == 12 and record["delta_entries"] == 3
    assert record["pid"] == 77 and record["role"] == "memsnap"
    assert record["root"] == "/x/store" and record["label"] == "c9"
    json_record = measure._parse_memstore_open_line(
        json.dumps({"event": "memstore_open", "ms": 2.5,
                    "base_entries": 4, "delta_entries": 1, "pid": 9,
                    "role": "nydusd"}), "nydusd.stderr.log", 1)
    assert json_record["ms"] == 2.5 and json_record["base_entries"] == 4
    assert json_record["delta_entries"] == 1 and json_record["role"] == "nydusd"
    assert measure._parse_memstore_open_line("noise", "x.log", 1) is None
    episodes = measure.parse_split_legs is not None
    assert episodes
    assert measure._event_action("pause_window") == ("pause_window", "point")
    assert measure._event_action("child_done") == ("child_done", "point")
    assert measure._event_action("checkpoint_start") == ("checkpoint", "start")
    assert measure._event_action("checkpoint_end") == ("checkpoint", "end")
    assert measure._event_action("nydusd_start") == ("nydusd", "start")
    assert measure._event_action("nydusd_end") == ("nydusd", "end")
    assert measure._event_action("nydusd_start_start") == (
        "nydusd_start", "start")
    assert measure._event_action("fc_start") == ("fc", "start")
    pause_window = measure._extract_pause_window({
        "full_pause_window_us": 10, "paused_interval_us": 8,
        "breakdown": {"pause_patch_us": 2, "fs_checkpoint_us": 5,
                      "resume_patch_us": 1}})
    assert pause_window["breakdown_us"]["fs_checkpoint"] == 5
    pause = measure._build_pause({"pause_window": pause_window}, {})
    assert pause["breakdown_us"]["fs_checkpoint"] == 5, pause
    assert pause["breakdown_us"]["snapshot_create"] is None, pause
    print("PASS phase0_measure parser helpers (memstore lines, event actions)")


def test_phase0_measure_sequential_verb_disambiguation():
    verbs = [
        {"verb": "rollback", "label": "c1", "seq": 10},
        {"verb": "rollback", "label": "c1", "seq": 11},
    ]
    events = [
        measure.normalize_event(_event(1.0, "rollback", "rollback_start",
                                       "c1", mode="inplace_fs"), 1),
        measure.normalize_event(_event(1.01, "rollback", "drain_wait_start",
                                       "c1"), 2),
        measure.normalize_event(_event(1.02, "rollback", "drain_wait_end",
                                       "c1", duration_us=100), 3),
        measure.normalize_event(_event(1.03, "rollback", "rollback_end",
                                       "c1", duration_us=300,
                                       mode="inplace_fs"), 4),
        measure.normalize_event(_event(2.0, "rollback", "rollback_start",
                                       "c1", mode="inplace_fs"), 5),
        measure.normalize_event(_event(2.01, "rollback", "drain_wait_start",
                                       "c1"), 6),
        measure.normalize_event(_event(2.02, "rollback", "drain_wait_end",
                                       "c1", duration_us=200), 7),
        measure.normalize_event(_event(2.03, "rollback", "rollback_end",
                                       "c1", duration_us=400,
                                       mode="inplace_fs"), 8),
    ]
    processed = measure.process_event_stream(events, verbs)
    first = processed["verb_states"][0]["timings"]
    second = processed["verb_states"][1]["timings"]
    assert first["drain_wait"] == 100, first
    assert first["rollback"] == 300, first
    assert second["drain_wait"] == 200, second
    assert second["rollback"] == 400, second
    assert processed["observed_modes"]["rollback"] == {"inplace_fs"}

    fence_events = [
        measure.normalize_event(_event(3.0, "checkpoint", "checkpoint_start",
                                       "c1", mode="live_defer",
                                       labels={"restore_mode": "uffd",
                                               "rollback_mode": "inplace_fs",
                                               "ckpt_mode": "live_defer"}),
                                1),
        measure.normalize_event(_event(3.01, "checkpoint",
                                       "resume_fence_start", "c1"), 2),
        measure.normalize_event(_event(3.02, "checkpoint",
                                       "resume_fence_end", "c1",
                                       duration_us=1234, error="boom"), 3),
        measure.normalize_event(_event(3.1, "checkpoint", "checkpoint_end",
                                       "c1", duration_us=5000,
                                       mode="live_defer"), 4),
    ]
    fence_processed = measure.process_event_stream(
        fence_events, [{"verb": "checkpoint", "label": "c1", "seq": 1}])
    state = fence_processed["verb_states"][0]
    assert state["timings"]["resume_fence"] == 1234, state
    assert state["resume_fence"]["fields"]["error"] == "boom", state
    assert state["timings"]["checkpoint"] == 5000, state
    print("PASS phase0_measure repeated-label sequential pairing and resume_fence span")


def _write_fake_harness(root):
    fake_harness = root / "fake_harness.py"
    fake_harness.write_text(
        "#!/usr/bin/env python3\n"
        "import argparse, json, os\n"
        "from pathlib import Path\n"
        "p = argparse.ArgumentParser()\n"
        "for name in ('--adapter', '--instance', '--shape', '--out-dir',\n"
        "             '--frozen', '--think-cap'):\n"
        "    p.add_argument(name)\n"
        "p.add_argument('--cumulative', action='store_true')\n"
        "a = p.parse_args()\n"
        "cell = Path(a.out_dir) / f'{a.instance}.{a.adapter}.{a.shape}'\n"
        "(cell / 'run').mkdir(parents=True, exist_ok=True)\n"
        "(cell / 'summary.json').write_text(json.dumps({\n"
        "    'instance': a.instance, 'adapter': a.adapter,\n"
        "    'shape': a.shape, 'wall_s': 1.0, 'verbs': 1}) + '\\n')\n"
        "(cell / 'prepare.json').write_text(json.dumps({\n"
        "    'prepare_s': 0.5}) + '\\n')\n"
        "(cell / 'env.json').write_text(json.dumps({\n"
        "    k: os.environ.get(k) for k in (\n"
        "        'AGENTVFS_PHASE0_METRICS', 'AGENTVFS_MEM_OPEN_TIMING',\n"
        "        'AGENTVFS_SPLIT_TIMING_LOG')}) + '\\n')\n"
        "labels = {'restore_mode': 'uffd', 'rollback_mode': 'inplace_fs',\n"
        "          'ckpt_mode': 'live_defer', 'block': False, 'dax': True,\n"
        "          'live': True, 'track_dirty': True,\n"
        "          'live_prefault': True, 'async_land': True,\n"
        "          'sparse': True, 'pool_size': 1}\n"
        "events = [\n"
        "    {'ts': 1.0, 'phase': 'prepare', 'event': 'prepare_start',\n"
        "     'label': 'prepare', 'labels': labels},\n"
        "    {'ts': 1.2, 'phase': 'prepare', 'event': 'prepare_end',\n"
        "     'label': 'prepare', 'duration_us': 500000, 'labels': labels},\n"
        "    {'ts': 2.0, 'phase': 'checkpoint',\n"
        "     'event': 'checkpoint_start', 'label': 'c1',\n"
        "     'mode': 'live_defer', 'labels': labels},\n"
        "    {'ts': 2.1, 'phase': 'checkpoint', 'event': 'checkpoint_end',\n"
        "     'label': 'c1', 'duration_us': 100000,\n"
        "     'mode': 'live_defer', 'labels': labels},\n"
        "    {'ts': 2.05, 'phase': 'checkpoint', 'event': 'pause_window',\n"
        "     'label': 'c1', 'full_pause_window_us': 90000,\n"
        "     'paused_interval_us': 80000, 'breakdown': {\n"
        "         'pause_patch_us': 2000, 'snapshot_create_us': 3000,\n"
        "         'capture_split_us': 50000, 'resume_patch_us': 2000}},\n"
        "]\n"
        "(cell / 'phase0-events.jsonl').write_text(\n"
        "    '\\n'.join(json.dumps(e) for e in events) + '\\n')\n"
        "(cell / 'verbs-detail.jsonl').write_text(json.dumps({\n"
        "    'verb': 'checkpoint', 'label': 'c1', 'seq': 1,\n"
        "    'latency_us': 100000, 'live': True, 'snap_type': 'Diff',\n"
        "    'store_bytes_delta': 10, 'rss_bytes_delta': 0,\n"
        "    'status': 'ok'}) + '\\n')\n"
        "(cell / 'perop.csv').write_text(\n"
        "    'baseline,instance,shape,seq,verb,latency_us,store_bytes_delta,rss_bytes_delta,status\\n'\n"
        "    + f'{a.adapter},{a.instance},{a.shape},1,checkpoint,100000,10,0,ok\\n')\n"
        "(cell / 'run' / 'split-legs.log').write_text(\n"
        "    'parent_head 1.0\\nhash_walk 2.0\\n')\n"
        "(cell / 'run' / 'nydusd.stderr.log').write_text(\n"
        "    'memstore open: 1.0 ms (base 1 entries, delta 0 entries)\\n')\n"
        "raise SystemExit(0)\n"
    )
    return fake_harness


FAKE_MONITOR_SOURCE = r"""#!/usr/bin/env python3
import argparse
import json
import os
import time
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("--out")
parser.add_argument("--summary-out")
args, _ = parser.parse_known_args()
mode = os.environ.get("FAKE_MONITOR_MODE", "ok")
if mode in ("ok", "stale"):
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    row = {
        "schema_version": "phase0-pss-sample-v1",
        "sample_seq": 0, "elapsed_ms": 0, "ts_mono_ms": 0,
        "ts_unix_ms": 1, "interval_ms": 50, "processes": [],
        "roles": {}, "total": {"count": 0, "pss_bytes": 0, "rss_bytes": 0},
        "groups": {"total": {"count": 0, "pss_bytes": 0, "rss_bytes": 0}},
    }
    out.write_text(json.dumps(row) + "\n")
    summary_path = Path(args.summary_out)
    summary = {
        "schema_version": "phase0-pss-summary-v1",
        "sample_count": 1, "nonempty_samples": 0, "interval_ms": 50,
        "peak": None, "total_peak": None, "role_peaks": {},
        "max_firecracker_count": 0, "matches": [],
    }
    summary_path.write_text(json.dumps(summary) + "\n")
    if mode == "stale":
        old = time.time() - 3600
        os.utime(out, (old, old))
        os.utime(summary_path, (old, old))
raise SystemExit(int(os.environ.get("FAKE_MONITOR_EXIT", "0")))
"""


def _write_fake_monitor(root):
    path = root / "fake_monitor.py"
    path.write_text(FAKE_MONITOR_SOURCE)
    return path


def test_phase0_measure_run_mode_driver():
    with temp_root("phase0-measure-run-") as root:
        fake_harness = _write_fake_harness(root)
        out_dir = root / "out"
        env = {key: value for key, value in os.environ.items()
               if not key.startswith(("AGENTVFS_", "AS_"))}
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        result = subprocess.run(
            [sys.executable, str(Path(measure.__file__)),
             "--adapter", "agentvfs-fc", "--instance", "fake-inst",
             "--shape", "reset", "--out-dir", str(out_dir),
             "--kind", "runtime_path", "--no-pss",
             "--harness", str(fake_harness),
             "--repo-root", str(root), "--quiet"],
            capture_output=True, text=True, env=env, timeout=60)
        assert result.returncode == 0, result.stderr + result.stdout
        cell = out_dir / "fake-inst.agentvfs-fc.reset"
        evidence_path = cell / "phase0-evidence.json"
        assert evidence_path.is_file(), evidence_path
        evidence = json.loads(evidence_path.read_text())
        assert evidence["kind"] == "runtime_path"
        assert evidence["runtime_path_evidence"] is True
        assert evidence["driver"]["mode"] == "run"
        assert evidence["driver"]["harness_returncode"] == 0
        env_check = json.loads((cell / "env.json").read_text())
        assert env_check["AGENTVFS_PHASE0_METRICS"] == "1", env_check
        assert env_check["AGENTVFS_MEM_OPEN_TIMING"] == "1", env_check
        assert env_check["AGENTVFS_SPLIT_TIMING_LOG"].endswith(
            "fake-inst.agentvfs-fc.reset/run/split-legs.log"), env_check
        assert evidence["provenance"]["env"]["AGENTVFS_PHASE0_METRICS"] == "1"
        assert evidence["prepare"]["total_us"] == 500000
        assert evidence["verbs"][0]["pause"]["full_pause_window_us"] == 90000
        assert evidence["verbs"][0]["split_legs_ms"]["hash_walk"] == 2
        assert evidence["store_opens"]["count"] == 1
        assert evidence["labels"]["ckpt_mode"] == "live_defer"
        assert evidence["labels"]["kind_source"] == "cli"
        assert evidence["pss"]["available"] is False
        # default run without --binary/--fixture still resolves adapter defaults
        provenance = evidence["provenance"]
        for role in ("firecracker", "nydusd", "memsnap", "store_dump"):
            assert role in provenance["binaries"], role
            entry = provenance["binaries"][role]
            assert entry["path"], entry
            if Path(entry["path"]).is_file():
                assert entry["exists"] is True
                assert len(entry["sha256"]) == 64
            else:
                assert entry["exists"] is False
                assert entry.get("error")
        fixture_root = provenance["fixtures"]["root"]
        assert fixture_root["path"].endswith(
            "/mnt/disk/agentstate/fc-fixture/fake-inst"), fixture_root
        assert fixture_root["exists"] is False, fixture_root
        assert fixture_root.get("error") == "not found", fixture_root
        assert any(item["kind"] == "fixture" and item["name"] == "root"
                   for item in provenance["missing_inputs"])
        assert provenance["default_inputs"]["applicable"] is True
        assert provenance["default_inputs"]["source"].endswith(
            "adapters_fc.py")
    print("PASS phase0_measure run mode sets Phase0 envs, drives harness and aggregates")


def test_phase0_measure_env_redaction_allowlist():
    with temp_root("phase0-measure-env-") as root:
        cell = root / "cell.agentvfs-fc.linear"
        cell.mkdir()
        env = {
            "AGENTVFS_RUNTIME_TOKEN": "FAKE_RUNTIME_TOKEN_VALUE",
            "AGENTVFS_REMOTE_TOKEN": "FAKE_REMOTE_TOKEN_VALUE",
            "AGENTVFS_SECRET_MODE": "FAKE_SECRET_VALUE",
            "AGENTVFS_AUTH_MODE": "FAKE_AUTH_VALUE",
            "AGENTVFS_PASSWORD_KNOB": "FAKE_PASSWORD_VALUE",
            "AGENTVFS_FC_RESTORE": "uffd",
            "AGENTVFS_FC_POOL": "2",
            "AGENTVFS_UNRELATED_KNOB": "FAKE_UNRELATED_VALUE",
            "AS_CUMULATIVE": "1",
            "PATH": "/usr/bin",
        }
        evidence = measure.build_evidence(
            cell, labels={"adapter": "agentvfs-fc"}, env=env,
            repo_root=root / "no-git", errors=[])
        prov_env = evidence["provenance"]["env"]
        serialized = json.dumps(evidence)
        for secret in ("FAKE_RUNTIME_TOKEN_VALUE",
                       "FAKE_REMOTE_TOKEN_VALUE", "FAKE_SECRET_VALUE",
                       "FAKE_AUTH_VALUE", "FAKE_PASSWORD_VALUE",
                       "FAKE_UNRELATED_VALUE"):
            assert secret not in serialized
        for key in ("AGENTVFS_RUNTIME_TOKEN", "AGENTVFS_REMOTE_TOKEN",
                    "AGENTVFS_SECRET_MODE", "AGENTVFS_AUTH_MODE",
                    "AGENTVFS_PASSWORD_KNOB", "AGENTVFS_UNRELATED_KNOB",
                    "PATH"):
            assert key not in prov_env, key
        assert prov_env["AGENTVFS_FC_RESTORE"] == "uffd"
        assert prov_env["AGENTVFS_FC_POOL"] == "2"
        assert prov_env["AS_CUMULATIVE"] == "1"
        assert measure._is_sensitive_env_key("AGENTVFS_RUNTIME_TOKEN")
        assert measure._is_sensitive_env_key("AGENTVFS_REMOTE_TOKEN")
        assert measure._is_sensitive_env_key("X_PASSWORD_Y")
        assert measure._is_sensitive_env_key("SOME_ACCESS_KEY")
        assert measure._is_sensitive_env_key("AUTH_HEADER")
        assert not measure._is_sensitive_env_key("AGENTVFS_FC_RESTORE")
    print("PASS phase0_measure allowlisted env provenance and secret redaction")


def test_phase0_measure_default_binary_fixture_hashes():
    with temp_root("phase0-measure-defaults-") as root:
        resolved = measure.resolve_adapter_default_inputs(
            "agentvfs-fc", "phase0-test-missing-instance", {})
        assert resolved["applicable"] is True
        assert resolved["errors"] == []
        expected_bins = {
            "firecracker":
                "/home/zzh/agentvfs-public/thirdparty/firecracker/"
                "build/cargo_target/release/firecracker",
            "nydusd": "/home/zzh/agentvfs-public/target/release/nydusd",
            "memsnap": "/home/zzh/agentvfs-public/target/release/memsnap",
            "store_dump":
                "/home/zzh/agentvfs-public/target/release/store_dump",
        }
        assert resolved["binaries"] == expected_bins, resolved["binaries"]
        assert resolved["fixtures"]["root"] == (
            "/mnt/disk/agentstate/fc-fixture/phase0-test-missing-instance")

        # No --binary/--fixture inputs: adapter defaults are resolved/hashed
        cell = root / "cell.agentvfs-fc.linear"
        cell.mkdir()
        instance = "phase0-test-missing-instance"
        (cell / "summary.json").write_text(json.dumps({
            "instance": instance, "adapter": "agentvfs-fc",
            "shape": "linear"}) + "\n")
        evidence = measure.build_evidence(
            cell, env={}, repo_root=root / "no-git", errors=[])
        provenance = evidence["provenance"]
        binaries = provenance["binaries"]
        for role, expected_path in expected_bins.items():
            assert role in binaries, role
            entry = binaries[role]
            assert entry["path"] == expected_path, entry
            if Path(expected_path).is_file():
                digest, size = measure._sha256_file(expected_path)
                assert entry["exists"] is True, entry
                assert entry["sha256"] == digest, entry
                assert entry["size_bytes"] == size, entry
            else:
                assert entry["exists"] is False, entry
                assert entry.get("error"), entry
        fixture_entry = provenance["fixtures"]["root"]
        assert fixture_entry["path"] == (
            f"/mnt/disk/agentstate/fc-fixture/{instance}"), fixture_entry
        assert fixture_entry["exists"] is False, fixture_entry
        assert fixture_entry.get("error") == "not found", fixture_entry
        assert any(item["kind"] == "fixture" and item["name"] == "root"
                   and item["error"] == "not found"
                   for item in provenance["missing_inputs"])
        assert provenance["default_inputs"]["applicable"] is True
        assert provenance["default_inputs"]["source"].endswith(
            "adapters_fc.py")
        assert provenance["default_inputs"]["errors"] == []

        # Fixture default via AGENTVFS_FC_FIXTURE is FIX/<instance> and hashed
        fake_fix = root / "fake-fixture"
        inst_dir = fake_fix / "inst-y"
        (inst_dir / "sub").mkdir(parents=True)
        (inst_dir / "boot.rafs").write_bytes(b"boot-bytes")
        (inst_dir / "sub" / "blob").write_bytes(b"blob-bytes")
        cell2 = root / "cell-y.agentvfs-fc.linear"
        cell2.mkdir()
        (cell2 / "summary.json").write_text(json.dumps({
            "instance": "inst-y", "adapter": "agentvfs-fc",
            "shape": "linear"}) + "\n")
        evidence2 = measure.build_evidence(
            cell2, env={"AGENTVFS_FC_FIXTURE": str(fake_fix)},
            repo_root=root / "no-git", errors=[])
        root_entry = evidence2["provenance"]["fixtures"]["root"]
        assert root_entry["path"] == str(inst_dir), root_entry
        assert root_entry["exists"] is True, root_entry
        assert root_entry["file_count"] == 2, root_entry
        assert root_entry["sha256"] == measure._hash_path(inst_dir)["sha256"]
        assert not any(item["kind"] == "fixture"
                       for item in evidence2["provenance"]["missing_inputs"])

        # Missing env-overridden binary is explicit, not silently dropped
        cell3 = root / "cell-z.agentvfs-fc.linear"
        cell3.mkdir()
        (cell3 / "summary.json").write_text(json.dumps({
            "instance": "inst-y", "adapter": "agentvfs-fc",
            "shape": "linear"}) + "\n")
        missing_bin = root / "missing-firecracker"
        evidence3 = measure.build_evidence(
            cell3, env={"AGENTVFS_FC_FIXTURE": str(fake_fix),
                        "AGENTVFS_FC_BIN": str(missing_bin)},
            repo_root=root / "no-git", errors=[])
        fc_entry = evidence3["provenance"]["binaries"]["firecracker"]
        assert fc_entry["path"] == str(missing_bin), fc_entry
        assert fc_entry["exists"] is False, fc_entry
        assert fc_entry.get("error") == "not found", fc_entry
        assert any(item["kind"] == "binary" and item["name"] == "firecracker"
                   for item in evidence3["provenance"]["missing_inputs"])
    print("PASS phase0_measure default adapter binary/fixture hashes + explicit missing")


def test_phase0_measure_run_pss_isolation_and_failures():
    with temp_root("phase0-measure-pss-") as root:
        fake_harness = _write_fake_harness(root)
        fake_monitor = _write_fake_monitor(root)
        base_env = {key: value for key, value in os.environ.items()
                    if not key.startswith(("AGENTVFS_", "AS_"))}
        base_env["PYTHONDONTWRITEBYTECODE"] = "1"

        # --no-pss must not discover stale PSS files in cell or parent
        out_dir = root / "out-no-pss"
        instance = "oldpss"
        cell = out_dir / f"{instance}.agentvfs-fc.linear"
        cell.mkdir(parents=True)
        marker = 777777777
        legacy_row = {"elapsed_ms": 0, "groups": {
            "total": {"count": 1, "pss_bytes": marker, "rss_bytes": marker}}}
        legacy_summary = {"sample_count": 1, "peak": {
            "elapsed_ms": 0, "groups": legacy_row["groups"]}}
        for base, prefix in ((cell, ""), (out_dir, f"{cell.name}."),
                             (out_dir, "")):
            (base / f"{prefix}live-pss.jsonl").write_text(
                json.dumps(legacy_row) + "\n")
            (base / f"{prefix}live-pss.summary.json").write_text(
                json.dumps(legacy_summary) + "\n")
            (base / f"{prefix}pss.jsonl").write_text(
                json.dumps(legacy_row) + "\n")
            (base / f"{prefix}pss.summary.json").write_text(
                json.dumps(legacy_summary) + "\n")
        (out_dir / "live.jsonl").write_text(json.dumps(legacy_row) + "\n")
        (out_dir / "live.summary.json").write_text(
            json.dumps(legacy_summary) + "\n")
        result = subprocess.run(
            [sys.executable, str(Path(measure.__file__)),
             "--adapter", "agentvfs-fc", "--instance", instance,
             "--shape", "linear", "--out-dir", str(out_dir),
             "--no-pss", "--harness", str(fake_harness),
             "--repo-root", str(root), "--quiet"],
            capture_output=True, text=True, env=base_env, timeout=60)
        assert result.returncode == 0, result.stderr + result.stdout
        evidence = json.loads(
            (cell / "phase0-evidence.json").read_text())
        assert evidence["driver"]["pss_enabled"] is False
        assert evidence["driver"]["monitor_status"] == "disabled"
        assert evidence["driver"]["monitor_returncode"] is None
        assert evidence["driver"]["pss_freshness"] is None
        assert evidence["driver"]["pss_run_dir"] is None
        assert evidence["driver"]["errors"] == []
        assert evidence["pss"]["available"] is False, evidence["pss"]
        assert evidence["pss"]["peak"] is None
        assert evidence["pss"]["role_peaks"] == {}
        serialized = json.dumps(evidence)
        assert str(marker) not in serialized
        assert evidence["parse_errors"] == []
        raw = evidence["raw_evidence"]
        raw_paths = [entry["path"] for entry in raw["files"]]
        raw_roles = {entry["role"] for entry in raw["files"]}
        for old_name in ("live-pss.jsonl", "live-pss.summary.json",
                         "pss.jsonl", "pss.summary.json", "live.jsonl",
                         "live.summary.json",
                         f"{cell.name}.live-pss.jsonl",
                         f"{cell.name}.live-pss.summary.json"):
            assert not any(old_name in path for path in raw_paths), (
                old_name, raw_paths)
        assert "pss_samples" not in raw_roles
        assert "pss_summary" not in raw_roles
        assert "pss_samples" in raw["missing"]
        assert "pss_summary" in raw["missing"]
        assert raw["disabled_roles"] == ["pss_samples", "pss_summary"]

        # Nonzero monitor exit is an explicit driver/evidence failure
        env23 = dict(base_env)
        env23["FAKE_MONITOR_MODE"] = "none"
        env23["FAKE_MONITOR_EXIT"] = "23"
        out23 = root / "out-23"
        result = subprocess.run(
            [sys.executable, str(Path(measure.__file__)),
             "--adapter", "agentvfs-fc", "--instance", "failmon",
             "--shape", "linear", "--out-dir", str(out23),
             "--harness", str(fake_harness), "--monitor", str(fake_monitor),
             "--repo-root", str(root), "--quiet"],
            capture_output=True, text=True, env=env23, timeout=60)
        assert result.returncode == 23, (result.returncode, result.stderr)
        cell23 = out23 / "failmon.agentvfs-fc.linear"
        evidence23 = json.loads(
            (cell23 / "phase0-evidence.json").read_text())
        driver23 = evidence23["driver"]
        assert driver23["pss_enabled"] is True
        assert driver23["monitor_returncode"] == 23, driver23
        assert driver23["monitor_status"] == "failed", driver23
        assert driver23["pss_freshness"]["fresh"] is False
        assert driver23["pss_freshness"]["sample"]["exists"] is False
        assert driver23["pss_freshness"]["summary"]["exists"] is False
        assert any("returncode 23" in error
                   for error in driver23["errors"]), driver23["errors"]
        assert any("pss monitor" in error and "returncode 23" in error
                   for error in evidence23["parse_errors"])
        assert evidence23["pss"]["available"] is False
        assert not (Path(driver23["pss_run_dir"]) / "stop").exists()

        # Stale output (old mtimes, rc 0) is rejected explicitly
        env_stale = dict(base_env)
        env_stale["FAKE_MONITOR_MODE"] = "stale"
        env_stale["FAKE_MONITOR_EXIT"] = "0"
        out_stale = root / "out-stale"
        result = subprocess.run(
            [sys.executable, str(Path(measure.__file__)),
             "--adapter", "agentvfs-fc", "--instance", "stalemon",
             "--shape", "linear", "--out-dir", str(out_stale),
             "--harness", str(fake_harness), "--monitor", str(fake_monitor),
             "--repo-root", str(root), "--quiet"],
            capture_output=True, text=True, env=env_stale, timeout=60)
        assert result.returncode == 1, (result.returncode, result.stderr)
        cell_stale = out_stale / "stalemon.agentvfs-fc.linear"
        evidence_stale = json.loads(
            (cell_stale / "phase0-evidence.json").read_text())
        driver_stale = evidence_stale["driver"]
        assert driver_stale["monitor_returncode"] == 0
        assert driver_stale["monitor_status"] == "stale", driver_stale
        assert driver_stale["pss_freshness"]["fresh"] is False
        assert driver_stale["pss_freshness"]["sample"]["exists"] is True
        assert driver_stale["pss_freshness"]["sample"]["fresh"] is False
        assert driver_stale["pss_freshness"]["summary"]["exists"] is True
        assert driver_stale["pss_freshness"]["summary"]["fresh"] is False
        assert any("stale" in error for error in driver_stale["errors"])
        assert any("pss monitor" in error
                   for error in evidence_stale["parse_errors"])
        assert evidence_stale["pss"]["available"] is False

        # Healthy fresh monitor succeeds and every run gets a unique output dir
        env_ok = dict(base_env)
        env_ok["FAKE_MONITOR_MODE"] = "ok"
        env_ok["FAKE_MONITOR_EXIT"] = "0"
        out_ok = root / "out-ok"
        runs = []
        for _ in range(2):
            cell_ok = out_ok / "okmon.agentvfs-fc.linear"
            cell_ok.mkdir(parents=True, exist_ok=True)
            (cell_ok / "live-pss.jsonl").write_text(
                json.dumps(legacy_row) + "\n")
            (cell_ok / "live-pss.summary.json").write_text(
                json.dumps(legacy_summary) + "\n")
            (cell_ok / "live.jsonl").write_text(
                json.dumps(legacy_row) + "\n")
            (out_ok / "live-pss.jsonl").write_text(
                json.dumps(legacy_row) + "\n")
            (out_ok / "live-pss.summary.json").write_text(
                json.dumps(legacy_summary) + "\n")
            result = subprocess.run(
                [sys.executable, str(Path(measure.__file__)),
                 "--adapter", "agentvfs-fc", "--instance", "okmon",
                 "--shape", "linear", "--out-dir", str(out_ok),
                 "--harness", str(fake_harness),
                 "--monitor", str(fake_monitor),
                 "--repo-root", str(root), "--quiet"],
                capture_output=True, text=True, env=env_ok, timeout=60)
            assert result.returncode == 0, result.stderr + result.stdout
            cell_ok = out_ok / "okmon.agentvfs-fc.linear"
            evidence_ok = json.loads(
                (cell_ok / "phase0-evidence.json").read_text())
            driver_ok = evidence_ok["driver"]
            assert driver_ok["monitor_status"] == "ok", driver_ok
            assert driver_ok["monitor_returncode"] == 0
            assert driver_ok["pss_freshness"]["fresh"] is True
            assert driver_ok["errors"] == []
            assert evidence_ok["parse_errors"] == []
            assert evidence_ok["pss"]["available"] is True
            assert Path(driver_ok["pss_sample_file"]).is_file()
            assert Path(driver_ok["pss_summary_file"]).is_file()
            assert Path(driver_ok["pss_monitor_log"]).is_file()
            assert not (Path(driver_ok["pss_run_dir"]) / "stop").exists()
            raw_ok = evidence_ok["raw_evidence"]
            by_role = {}
            for entry in raw_ok["files"]:
                if entry["role"] in ("pss_samples", "pss_summary"):
                    by_role.setdefault(entry["role"], []).append(
                        str(Path(entry["path"]).resolve()))
            assert len(by_role.get("pss_samples", [])) == 1, by_role
            assert len(by_role.get("pss_summary", [])) == 1, by_role
            assert by_role["pss_samples"][0] == str(
                Path(driver_ok["pss_sample_file"]).resolve())
            assert by_role["pss_summary"][0] == str(
                Path(driver_ok["pss_summary_file"]).resolve())
            raw_ok_paths = [entry["path"] for entry in raw_ok["files"]]
            assert not any(
                path.endswith("/okmon.agentvfs-fc.linear/live-pss.jsonl")
                or path.endswith(
                    "/okmon.agentvfs-fc.linear/live-pss.summary.json")
                or path.endswith("/okmon.agentvfs-fc.linear/live.jsonl")
                for path in raw_ok_paths), raw_ok_paths
            assert "pss_samples" not in raw_ok["missing"]
            assert "pss_summary" not in raw_ok["missing"]
            assert raw_ok["disabled_roles"] == []
            runs.append(driver_ok)
        assert runs[0]["pss_run_dir"] != runs[1]["pss_run_dir"]
        assert runs[0]["pss_sample_file"] != runs[1]["pss_sample_file"]
        for driver_ok in runs:
            assert driver_ok["pss_run_dir"].startswith(
                str(out_ok / "pss")), driver_ok["pss_run_dir"]

        # Harness failure return code is preserved and stop file cleaned up
        failing_harness = root / "fail_harness.py"
        failing_harness.write_text("raise SystemExit(7)\n")
        out_h7 = root / "out-h7"
        result = subprocess.run(
            [sys.executable, str(Path(measure.__file__)),
             "--adapter", "agentvfs-fc", "--instance", "hfail",
             "--shape", "linear", "--out-dir", str(out_h7),
             "--harness", str(failing_harness),
             "--monitor", str(fake_monitor),
             "--repo-root", str(root), "--quiet"],
            capture_output=True, text=True, env=env_ok, timeout=60)
        assert result.returncode == 7, (result.returncode, result.stderr)
        cell_h7 = out_h7 / "hfail.agentvfs-fc.linear"
        evidence_h7 = json.loads(
            (cell_h7 / "phase0-evidence.json").read_text())
        assert evidence_h7["driver"]["harness_returncode"] == 7
        assert not (Path(evidence_h7["driver"]["pss_run_dir"])
                    / "stop").exists()
    print("PASS phase0_measure run PSS no-pss isolation, monitor rc/freshness and harness failure")


def test_phase0_measure_default_out_dir():
    assert measure.DEFAULT_OUT_DIR == Path(
        "/mnt/disk/pando-sandbox-runtime-phase0")
    with temp_root("phase0-measure-defout-") as root:
        fake_harness = _write_fake_harness(root)
        fake_monitor = _write_fake_monitor(root)
        env = {key: value for key, value in os.environ.items()
               if not key.startswith(("AGENTVFS_", "AS_"))}
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        env["FAKE_MONITOR_MODE"] = "ok"
        env["FAKE_MONITOR_EXIT"] = "0"
        instance = "evidence0-defout-{}-{}".format(
            os.getpid(), time.time_ns() % 10_000_000)
        cell = measure.DEFAULT_OUT_DIR / f"{instance}.agentvfs-fc.linear"
        pss_parent = measure.DEFAULT_OUT_DIR / "pss"
        driver = None
        try:
            result = subprocess.run(
                [sys.executable, str(Path(measure.__file__)),
                 "--adapter", "agentvfs-fc", "--instance", instance,
                 "--shape", "linear", "--harness", str(fake_harness),
                 "--monitor", str(fake_monitor),
                 "--repo-root", str(root), "--quiet"],
                capture_output=True, text=True, env=env, timeout=60)
            assert result.returncode == 0, result.stderr + result.stdout
            evidence_path = cell / "phase0-evidence.json"
            assert evidence_path.is_file(), evidence_path
            evidence = json.loads(evidence_path.read_text())
            driver = evidence["driver"]
            assert driver["out_dir"] == str(measure.DEFAULT_OUT_DIR)
            assert driver["pss_run_dir"].startswith(str(pss_parent))
            assert driver["pss_sample_file"].startswith(
                str(measure.DEFAULT_OUT_DIR))
            assert driver["pss_summary_file"].startswith(
                str(measure.DEFAULT_OUT_DIR))
            assert driver["pss_monitor_log"].startswith(
                str(measure.DEFAULT_OUT_DIR))
            assert driver["split_timing_log"] == str(
                cell / "run" / "split-legs.log")
            assert driver["monitor_status"] == "ok"
            assert evidence["pss"]["available"] is True
            assert Path(driver["pss_monitor_log"]).is_file()
            assert not (Path(driver["pss_run_dir"]) / "stop").exists()
            assert not str(cell).startswith(str(measure.REPO_ROOT))
            assert "/benchmarks/agent-state/out" not in str(cell)
        finally:
            shutil.rmtree(cell, ignore_errors=True)
            if driver is not None and driver.get("pss_run_dir"):
                shutil.rmtree(driver["pss_run_dir"], ignore_errors=True)
            if pss_parent.is_dir():
                for path in pss_parent.glob(f"{cell.name}-*"):
                    shutil.rmtree(path, ignore_errors=True)
                try:
                    pss_parent.rmdir()
                except OSError:
                    pass
    print("PASS phase0_measure run mode defaults to /mnt/disk output root")


def test_phase0_measure_derived_fc_fixture_rules():
    base_fix = "/mnt/disk/agentstate/fc-fixture"
    cases = [
        ("agentvfs-fc", "task001", f"{base_fix}/task001"),
        ("osworld-agentvfs-fc", "task001", f"{base_fix}/osworld-desktop"),
        ("osworld-agentvfs-fc", None, f"{base_fix}/osworld-desktop"),
        ("tb-agentvfs-fc", "task001", f"{base_fix}/tb-task001"),
        ("ta-agentvfs-fc", "task001", f"{base_fix}/ta-task001"),
        ("cg-agentvfs-fc", "task001", f"{base_fix}/cg-task001"),
        ("ab-agentvfs-fc", "task001", f"{base_fix}/ab-task001"),
    ]
    for adapter, instance, expected in cases:
        resolved = measure.resolve_adapter_default_inputs(
            adapter, instance, {})
        assert resolved["applicable"] is True, adapter
        assert resolved["fixtures"]["root"] == expected, (
            adapter, instance, resolved["fixtures"])
        assert resolved["errors"] == [], (adapter, resolved["errors"])
        assert resolved["binaries"]["nydusd"] == (
            "/home/zzh/agentvfs-public/target/release/nydusd"), adapter

    with temp_root("phase0-measure-derived-") as root:
        fake_fix = root / "fixture-root"
        expected_dirs = {
            "agentvfs-fc": fake_fix / "task001",
            "osworld-agentvfs-fc": fake_fix / "osworld-desktop",
            "tb-agentvfs-fc": fake_fix / "tb-task001",
            "ta-agentvfs-fc": fake_fix / "ta-task001",
            "cg-agentvfs-fc": fake_fix / "cg-task001",
            "ab-agentvfs-fc": fake_fix / "ab-task001",
        }
        for adapter, fixture_dir in expected_dirs.items():
            fixture_dir.mkdir(parents=True, exist_ok=True)
            (fixture_dir / "boot.rafs").write_bytes(adapter.encode())
            cell = root / f"cell-{adapter}.linear"
            cell.mkdir()
            (cell / "summary.json").write_text(json.dumps({
                "instance": "task001", "adapter": adapter,
                "shape": "linear"}) + "\n")
            evidence = measure.build_evidence(
                cell, env={"AGENTVFS_FC_FIXTURE": str(fake_fix)},
                repo_root=root / "no-git", errors=[])
            entry = evidence["provenance"]["fixtures"]["root"]
            assert entry["path"] == str(fixture_dir), (adapter, entry)
            assert entry["exists"] is True, (adapter, entry)
            assert entry["sha256"] == measure._hash_path(
                fixture_dir)["sha256"], adapter
            assert not any(
                item["kind"] == "fixture"
                for item in evidence["provenance"]["missing_inputs"]), adapter

        # per-instance arms without an instance are explicitly unresolved
        for adapter in ("agentvfs-fc", "tb-agentvfs-fc", "ta-agentvfs-fc",
                        "cg-agentvfs-fc", "ab-agentvfs-fc"):
            resolved = measure.resolve_adapter_default_inputs(
                adapter, None, {"AGENTVFS_FC_FIXTURE": str(fake_fix)})
            assert resolved["fixtures"]["root"] is None, adapter
            assert any("per-instance" in error
                       for error in resolved["errors"]), (
                adapter, resolved["errors"])

        # unsupported derived arm: explicit unresolved/error, no wrong hash
        adapter = "vendor-agentvfs-fc"
        resolved = measure.resolve_adapter_default_inputs(
            adapter, "task001", {"AGENTVFS_FC_FIXTURE": str(fake_fix)})
        assert resolved["applicable"] is True
        assert resolved["binaries"]["firecracker"], resolved
        assert resolved["fixtures"]["root"] is None, resolved
        assert any("unsupported derived FC adapter fixture rule" in error
                   for error in resolved["errors"]), resolved["errors"]
        wrong_dir = fake_fix / "task001"
        assert wrong_dir.is_dir()
        cell = root / "cell-vendor.linear"
        cell.mkdir()
        (cell / "summary.json").write_text(json.dumps({
            "instance": "task001", "adapter": adapter,
            "shape": "linear"}) + "\n")
        evidence = measure.build_evidence(
            cell, env={"AGENTVFS_FC_FIXTURE": str(fake_fix)},
            repo_root=root / "no-git", errors=[])
        entry = evidence["provenance"]["fixtures"]["root"]
        assert entry["path"] is None, entry
        assert entry["exists"] is False, entry
        assert entry["sha256"] is None, entry
        assert "unsupported derived FC adapter fixture rule" in entry[
            "error"], entry
        assert any(item["kind"] == "fixture" and item["name"] == "root"
                   for item in evidence["provenance"]["missing_inputs"])
        assert evidence["provenance"]["default_inputs"]["errors"]
    print("PASS phase0_measure derived FC fixture rules and unresolved errors")


def test_phase0_measure_upstream_nydusd_is_independent():
    with temp_root("phase0-measure-upstream-") as root:
        upstream = root / "upstream-nydusd"
        upstream.write_bytes(b"upstream-nydusd-content")
        upstream_sha = hashlib.sha256(b"upstream-nydusd-content").hexdigest()
        alt_nydusd = root / "actual-nydusd"
        alt_nydusd.write_bytes(b"actual-nydusd-content")
        alt_sha = hashlib.sha256(b"actual-nydusd-content").hexdigest()
        fake_fix = root / "fixture"
        inst_dir = fake_fix / "task001"
        inst_dir.mkdir(parents=True)
        (inst_dir / "boot.rafs").write_bytes(b"boot")
        cell = root / "cell.linear"
        cell.mkdir()
        (cell / "summary.json").write_text(json.dumps({
            "instance": "task001", "adapter": "agentvfs-fc",
            "shape": "linear"}) + "\n")
        default_nydusd = "/home/zzh/agentvfs-public/target/release/nydusd"
        env = {
            "AGENTVFS_FC_FIXTURE": str(fake_fix),
            "AGENTVFS_UPSTREAM_NYDUSD": str(upstream),
        }
        evidence = measure.build_evidence(
            cell, env=env, repo_root=root / "no-git", errors=[])
        binaries = evidence["provenance"]["binaries"]
        assert binaries["nydusd"]["path"] == default_nydusd, binaries
        if Path(default_nydusd).is_file():
            assert binaries["nydusd"]["sha256"] == measure._sha256_file(
                default_nydusd)[0]
        assert binaries["nydusd"]["path"] != str(upstream)
        assert binaries["upstream_nydusd"]["path"] == str(upstream)
        assert binaries["upstream_nydusd"]["exists"] is True
        assert binaries["upstream_nydusd"]["sha256"] == upstream_sha
        assert not any(item["name"] == "nydusd" and item["kind"] == "binary"
                       and item["error"] for item in
                       evidence["provenance"]["missing_inputs"]
                       if Path(default_nydusd).is_file())

        # explicit AGENTVFS_NYDUSD_BIN drives nydusd; upstream stays separate
        env2 = {
            "AGENTVFS_FC_FIXTURE": str(fake_fix),
            "AGENTVFS_NYDUSD_BIN": str(alt_nydusd),
            "AGENTVFS_UPSTREAM_NYDUSD": str(upstream),
        }
        evidence2 = measure.build_evidence(
            cell, env=env2, repo_root=root / "no-git", errors=[])
        binaries2 = evidence2["provenance"]["binaries"]
        assert binaries2["nydusd"]["path"] == str(alt_nydusd), binaries2
        assert binaries2["nydusd"]["sha256"] == alt_sha
        assert binaries2["upstream_nydusd"]["path"] == str(upstream)
        assert binaries2["upstream_nydusd"]["sha256"] == upstream_sha
        assert "AGENTVFS_UPSTREAM_NYDUSD" in evidence2["provenance"]["env"]
    print("PASS phase0_measure upstream_nydusd does not replace nydusd")


def main():
    test_live_pss_roles_and_pid_detail()
    test_live_pss_peak_sampling_and_cli()
    test_phase0_measure_parser_helpers()
    test_phase0_measure_sequential_verb_disambiguation()
    test_phase0_measure_env_fallback_kind_and_pss_fallback()
    test_phase0_measure_aggregate_end_to_end()
    test_phase0_measure_run_mode_driver()
    test_phase0_measure_env_redaction_allowlist()
    test_phase0_measure_default_binary_fixture_hashes()
    test_phase0_measure_derived_fc_fixture_rules()
    test_phase0_measure_upstream_nydusd_is_independent()
    test_phase0_measure_run_pss_isolation_and_failures()
    test_phase0_measure_default_out_dir()
    print("ALL PHASE0 MEASURE TESTS PASS")


if __name__ == "__main__":
    main()
