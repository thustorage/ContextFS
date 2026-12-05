#!/usr/bin/env python3
import os
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from replay_driver import Driver  # noqa: E402
from adapters_agentenv import AgentenvFcAdapter  # noqa: E402


def main():
    steps = [
        {"kind": "verb", "verb": "fork", "label": "f1"},
        {"kind": "think", "seconds": 0, "orig": 0},
        {"kind": "think", "seconds": 0, "orig": 1},
        {"kind": "probe", "name": "test-only"},
        {"kind": "think", "seconds": 0, "orig": 2},
        {"kind": "verb", "verb": "checkpoint", "label": "c2"},
        {"kind": "think", "seconds": 0, "orig": 3},
        {"kind": "verb", "verb": "fork", "label": "f2"},
        {"kind": "think", "seconds": 0, "orig": 4},
    ]
    with tempfile.TemporaryDirectory(prefix="pando-fork-suffix-") as root:
        driver = Driver(steps, Path(root), Path(root), 0, dict(os.environ))
        calls = []

        def wait_go(verb, extra):
            calls.append(extra["label"])
            if extra["label"] == "f1":
                return {"ok": True, "resume_step": 1, "fork_len": 5}
            return {"ok": True}

        driver.wait_go = wait_go
        assert driver.run() == 0
        assert calls == ["f1"], calls
        assert [row[1] for row in driver.log_rows[1:]] == list(range(5)), driver.log_rows
        assert all(row[3] not in ("probe", "verb") for row in driver.log_rows[1:]), driver.log_rows
        assert driver.pc == len(steps), driver.pc
        adapter = AgentenvFcAdapter({"instance": "test", "run_dir": Path(root)})
        adapter.driver_error = "fork failed: synthetic"
        adapter.sid = "source"
        adapter._archive_run_logs = lambda: None

        def unexpected_exec(*args, **kwargs):
            raise AssertionError("wait_done polled the guest after a verb failure")

        adapter._exec = unexpected_exec
        try:
            adapter.wait_done()
        except RuntimeError as error:
            assert str(error) == adapter.driver_error
        else:
            raise AssertionError("wait_done ignored a verb failure")
    print("PASS fork suffix executes every original step without nested verbs")
    print("PASS AgentENV verb failures propagate without polling")


if __name__ == "__main__":
    main()
