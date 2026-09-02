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
                         _WEDGE_DAXPROBE_MIN)

DAX = ('[  123.456] daxprobe[worker]: free=0 busy=131072 nr=131072 '
       'inflight_rm=0 rm_sent=3 rm_done=3 passes=41 skip_ref=12 '
       'skip_igrab=5 maxref=3 waits=9 wakes=9 stage=4 idx=0')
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
    print("scanner: ok")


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
        test_failfast_daxprobe(tmp)
    with tempfile.TemporaryDirectory() as tmp:
        test_failfast_hungtask(tmp)
    with tempfile.TemporaryDirectory() as tmp:
        test_below_threshold_then_done(tmp)
    with tempfile.TemporaryDirectory() as tmp:
        test_clean_done(tmp)
    print("wedge_scan_test: ALL PASS")
