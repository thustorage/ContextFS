#!/usr/bin/env python3
"""Wedge-watch (p99) host-side tests: the _wedge_lines scanner contract and
wait_done's fail-fast on a wedged guest — no Firecracker, no daemon; the
guest's serial log is a plain file the adapter polls.
"""
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from adapters_fc import (FcAgentvfsAdapter, _wedge_lines,  # noqa: E402
                         _scan_fork_children, _WEDGE_DAXPROBE_MIN)

DAX = ('[  123.456] daxprobe[worker]: free=0 busy=131072 nr=131072 '
       'inflight_rm=0 rm_sent=3 rm_done=3 passes=41 skip_ref=12 '
       'skip_igrab=5 maxref=3 waits=9 wakes=9 stage=4 idx=0')
DAX_UMOUNT = ('[  200.000] daxprobe[umount]: free=3 busy=13 nr=131072 '
              'inflight_rm=0 rm_sent=9 rm_done=9 passes=100 skip_ref=40 '
              'skip_igrab=2 maxref=0 waits=4 wakes=4 stage=0 idx=0 '
              'skip_busy=7')
DAX_SKIP = ('[  201.000] daxprobe[skip]: skip_busy=7 free=5 busy=251 '
            'passes=100 rm_sent=9 rm_done=9')
HUNG = ('[  500.000] INFO: task python3:1234 blocked for more than '
        '122 seconds.')


def test_scanner():
    # clean text: no hits, offset advances past complete lines
    off, d, h = _wedge_lines("boot line one\nboot line two\n", 0)
    assert (d, h) == ([], []) and off == len("boot line one\nboot line two\n")
    # a trailing PARTIAL line is not consumed until its newline lands
    off0 = off
    off, d, h = _wedge_lines("boot line one\nboot line two\n" + DAX[:40], off0)
    assert (d, h, off) == ([], [], off0)
    # ... and the completed line is then matched
    off, d, h = _wedge_lines("boot line one\nboot line two\n" + DAX + "\n", off0)
    assert d == [DAX] and h == [] and off > off0
    # hung-task signature
    _, d, h = _wedge_lines(HUNG + "\n", 0)
    assert h == [HUNG] and d == []
    # mixed chunk, both kinds, order preserved per kind
    text = f"x\n{DAX}\ny\n{HUNG}\n{DAX}\n"
    _, d, h = _wedge_lines(text, 0)
    assert d == [DAX, DAX] and h == [HUNG]
    # the end-of-life counters dump (site "umount") and the skip-busy
    # report (site "skip") are evidence, not wedge signals — never counted
    _, d, h = _wedge_lines(f"{DAX_UMOUNT}\n{DAX_UMOUNT}\n", 0)
    assert (d, h) == ([], [])
    _, d, h = _wedge_lines(f"{DAX_UMOUNT}\n{DAX}\n", 0)
    assert d == [DAX]
    _, d, h = _wedge_lines(f"{DAX_SKIP}\n{DAX_SKIP}\n", 0)
    assert (d, h) == ([], [])
    _, d, h = _wedge_lines(f"{DAX_SKIP}\n{DAX}\n", 0)
    assert d == [DAX]
    print("scanner: ok")


def _fake_children(tmp, specs):
    """specs: {idx: (log_text, done_seen)} — child dicts with log dirs."""
    run_dir = Path(tmp) / "cell"
    (run_dir / "run").mkdir(parents=True, exist_ok=True)
    children = []
    for idx, (log, done_seen) in specs.items():
        d = Path(tmp) / f"f1-c{idx}"
        d.mkdir(parents=True, exist_ok=True)
        (d / "guest.log").write_text(log)
        c = {"idx": idx, "dir": d, "fc": None, "nydusd": None,
             "serve": None, "load_us": 0, "load_resp": ""}
        if done_seen:
            c["done_seen"] = True
        children.append(c)
    return children, run_dir


def test_fork_scan(tmp):
    # clean children: nobody wedged, offsets advanced
    kids, run_dir = _fake_children(tmp, {1: ("boot\n", False),
                                         2: ("boot\n", False)})
    assert _scan_fork_children(kids, "f1", run_dir) == []
    assert not any(k.get("wedged") for k in kids)
    # a wedged child: 2 daxprobe lines -> marked + evidence file
    kids, run_dir = _fake_children(
        tmp, {1: ("boot\n", False), 2: (f"boot\n{DAX}\n{DAX}\n", False)})
    wedged = _scan_fork_children(kids, "f1", run_dir)
    assert [k["idx"] for k in wedged] == [2]
    assert kids[1]["wedged"] is True and not kids[0].get("wedged")
    ev = run_dir / "run" / "wedge-evidence-f1-c2.txt"
    assert ev.exists() and ev.read_text().count("daxprobe[") >= 2
    # ...and a single line is below threshold everywhere
    kids, run_dir = _fake_children(tmp, {1: (f"{DAX}\n", False)})
    assert _scan_fork_children(kids, "f1", run_dir) == []
    # a completed child's post-DONE umount dump is skipped (done_seen)
    kids, run_dir = _fake_children(
        tmp, {1: (f"boot\n{DAX_UMOUNT}\n{DAX_UMOUNT}\n", True)})
    assert _scan_fork_children(kids, "f1", run_dir) == []
    # a wedged child stays wedged (sticky) and is not re-reported
    kids, run_dir = _fake_children(tmp, {1: (f"{DAX}\n{DAX}\n", False)})
    assert len(_scan_fork_children(kids, "f1", run_dir)) == 1
    assert _scan_fork_children(kids, "f1", run_dir) == []
    print("fork scan: ok")


def _fake_adapter(tmp):
    run_dir = Path(tmp) / "cell"
    (run_dir / "run").mkdir(parents=True)
    a = FcAgentvfsAdapter({"instance": "i", "shape": "linear",
                           "run_dir": run_dir, "think_cap": 0,
                           "mirror": tmp, "driver": tmp})
    a.sandbox = Path(tmp) / "sandbox"
    a.sandbox.mkdir()
    a.fc_proc = subprocess.Popen(["sleep", "120"])
    return a


def _stop(a):
    a.fc_proc.kill()
    a.fc_proc.wait()


def test_failfast_daxprobe(tmp):
    a = _fake_adapter(tmp)
    try:
        (a.sandbox / "guest.log").write_text(f"boot\n{DAX}\n{DAX}\n")
        t0 = time.time()
        try:
            a.wait_done()
            raise AssertionError("wait_done did not raise")
        except RuntimeError as e:
            assert "wedge self-report" in str(e), e
        assert time.time() - t0 < 30, "fail-fast was not fast"
        ev = a.run_dir / "run" / "wedge-evidence.txt"
        assert ev.exists() and ev.read_text().count("daxprobe[") >= 2
    finally:
        _stop(a)
    print("failfast daxprobe: ok")


def test_failfast_hungtask(tmp):
    a = _fake_adapter(tmp)
    try:
        # ONE hung-task line suffices (the pre-probe wedge trace)
        (a.sandbox / "guest.log").write_text(f"boot\n{HUNG}\n")
        try:
            a.wait_done()
            raise AssertionError("wait_done did not raise")
        except RuntimeError as e:
            assert "hung-task" in str(e), e
    finally:
        _stop(a)
    print("failfast hung-task: ok")


def test_below_threshold_then_done(tmp):
    a = _fake_adapter(tmp)
    try:
        # a single daxprobe line (transient free==0, below the sustained
        # threshold) must NOT fail the cell; a later ASRUN_DONE completes it
        (a.sandbox / "guest.log").write_text(f"boot\n{DAX}\n")
        assert _WEDGE_DAXPROBE_MIN == 2
        box = {}

        def run():
            try:
                a.wait_done()
                box["rc"] = "returned"
            except Exception as e:  # noqa: BLE001
                box["rc"] = f"raised {type(e).__name__}: {e}"

        t = threading.Thread(target=run, daemon=True)
        t.start()
        time.sleep(2.5)
        assert t.is_alive(), "wait_done raised on a sub-threshold sighting"
        with open(a.sandbox / "guest.log", "a") as f:
            f.write("ASRUN_DONE rc=0\n")
        t.join(timeout=10)
        assert box.get("rc") == "returned", box
    finally:
        _stop(a)
    print("below-threshold completes: ok")


def test_clean_done(tmp):
    a = _fake_adapter(tmp)
    try:
        (a.sandbox / "guest.log").write_text("boot\nASRUN_DONE rc=0\n")
        a.wait_done()  # returns, no raise
    finally:
        _stop(a)
    print("clean done: ok")


if __name__ == "__main__":
    test_scanner()
    with tempfile.TemporaryDirectory() as tmp:
        test_fork_scan(tmp)
    with tempfile.TemporaryDirectory() as tmp:
        test_failfast_daxprobe(tmp)
    with tempfile.TemporaryDirectory() as tmp:
        test_failfast_hungtask(tmp)
    with tempfile.TemporaryDirectory() as tmp:
        test_below_threshold_then_done(tmp)
    with tempfile.TemporaryDirectory() as tmp:
        test_clean_done(tmp)
    print("wedge_scan_test: ALL PASS")
