#!/usr/bin/env python3
"""Checkpoint fail-closed + resume-fence host tests (no Firecracker, no
daemon): the verb runs end-to-end through the PUBLIC seam
(`FcAgentvfsAdapter.at_verb("checkpoint", ...)` — the same entry the
harness's watch_verbs drives) with only the VM/control-plane boundaries
faked (the fc socket, memsnap/store_dump subprocesses, the brokered
memfd). What is asserted is the verb's outward behavior — the raised
error, the fc PATCH Paused/Resumed wire calls, whether the memsnap split
started, and whether the manifest lineage advanced — never a private
helper's return value.

Covers (p56 fail-closed + the checkpoint resume fence):
  - AGENTVFS_FC_LIVE_PREFAULT default ON; =0/false/off = legacy opt-out
  - swap-clean empty plan: proven-safe abstention, split proceeds
  - any non-empty prefault_skipped (plan exit != 0, plan not JSON,
    pre-fault API error envelope, broker exception) fails the checkpoint
    CLOSED before the split: no split, no manifest/mem_base promotion,
    and the guest gets its Resumed despite the raise
  - a failed split likewise resumes the guest (the fence is not
    prefault-specific)
  - resume-PATCH and diagnostic-log failures never replace the original
    checkpoint exception
  - a raise BEFORE the pause never sends a stray Resumed
  - success sends exactly ONE Resumed (no fence double-fire)
"""
import contextlib
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import adapters_fc  # noqa: E402
from adapters_fc import FcAgentvfsAdapter  # noqa: E402

PARENT = "2" * 64          # mem_base: the previous landed manifest
MANIFEST = "b" * 64        # the fake split's stdout (the new mhash)
FS_ROOT = "cafe1234"       # runtime/prepare's workspace root


@contextlib.contextmanager
def _env(**kv):
    """Pin env for the test (None removes the key); restores after."""
    saved = {k: os.environ.get(k) for k in kv}
    try:
        for k, v in kv.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        yield
    finally:
        for k, old in saved.items():
            if old is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = old


# The flow's knob set, pinned to the plain fs-arm live Diff path: no
# block arm, no async harvest, the sync split, the mincore census (the
# TRACK dirty-log leg rides a raw curl we do not fake).
_BASE_ENV = {
    "AGENTVFS_FC_LIVE": "1",
    "AGENTVFS_FC_BLOCK": "0",
    "AGENTVFS_FC_ASYNC_HARVEST": "0",
    "AGENTVFS_FC_ASYNC_LAND": "0",
    "AGENTVFS_FC_TRACK": "0",
    "AGENTVFS_FC_CKPT": "full",
    "AGENTVFS_FC_FULL_EVERY": None,
    "AGENTVFS_FC_STORE_BASE": None,
    "AGENTVFS_FC_HUGEPAGES": None,
    "AGENTVFS_FC_LIVE_PREFAULT": None,   # per-test override below
    "AGENTVFS_DEBUG_CK_RM_HOLD_MS": "0",
    "AS_CUMULATIVE": None,
}


class _FakeRuns:
    """subprocess.run stand-in for the verb's child processes: memsnap
    (prefault-plan / split), store_dump (the branch-root read), du (the
    store census). Records every argv so tests can assert whether the
    split was started and whether the census ran."""

    def __init__(self, plan=None, split=None):
        self.calls = []
        self.plan = plan or (0, json.dumps({"ranges": []}), "")
        self.split = split or (0, MANIFEST + "\n", "")

    def __call__(self, argv, **kw):
        argv = list(argv)
        self.calls.append(argv)
        exe = os.path.basename(argv[0]) if argv else ""
        if exe == "store_dump":
            return subprocess.CompletedProcess(
                argv, 0, f"branch=main root={FS_ROOT}", "")
        if exe == "du":
            return subprocess.CompletedProcess(argv, 0, "0\t/store", "")
        if exe == "firecracker" and argv[1:] == ["--version"]:
            return subprocess.CompletedProcess(
                argv, 0, "Firecracker v1.17.0-dev\n", "")
        if exe == "curl" and argv[-1].endswith("/runtime/prepare"):
            return subprocess.CompletedProcess(
                argv, 0, json.dumps({"tree": FS_ROOT, "expected_old": None}), "")
        if exe == "curl" and argv[-1].endswith("/runtime/publish"):
            return subprocess.CompletedProcess(
                argv, 0, json.dumps({"commit": FS_ROOT}), "")
        if exe == "memsnap" and len(argv) > 1:
            if argv[1] == "prefault-plan":
                rc, out, err = self.plan
                return subprocess.CompletedProcess(argv, rc, out, err)
            if argv[1] == "split":
                rc, out, err = self.split
                return subprocess.CompletedProcess(argv, rc, out, err)
        raise AssertionError(f"unexpected subprocess call: {argv}")

    def splits(self):
        return [c for c in self.calls
                if os.path.basename(c[0]) == "memsnap" and "split" in c[1:2]]

    def plans(self):
        return [c for c in self.calls
                if os.path.basename(c[0]) == "memsnap"
                and "prefault-plan" in c[1:2]]


def _mk_adapter(root, responses=None, env_over=None):
    """A real FcAgentvfsAdapter with only the VM boundaries faked, then
    ONE checkpoint verb driven through the public at_verb seam. Returns
    (adapter, fc_calls, runs)."""
    env = dict(_BASE_ENV)
    env.update(env_over or {})
    run_dir = Path(root) / "cell"
    (run_dir / "run").mkdir(parents=True, exist_ok=True)
    a = FcAgentvfsAdapter({"instance": "i", "shape": "linear",
                           "run_dir": run_dir, "think_cap": 0,
                           "mirror": str(root), "driver": str(root)})
    a.sandbox = Path(root) / "sandbox"
    a.act = a.sandbox
    # a prior landed checkpoint: the live Diff chains against it (full
    # = False), which is exactly the arm the pre-fault leg guards
    a.mem_base = PARENT
    a.mem_depth = 1
    # the "FC process" is ourselves: /proc/<pid>/pagemap and smaps (the
    # census broker) open for real on our own pid
    a.fc_proc = mock.Mock(pid=os.getpid())
    a._machine_cfg = lambda: {"vcpu_count": 1, "mem_size_mib": 2,
                              "track_dirty_pages": False}

    def live_memfd():
        fd = os.memfd_create("guest_mem", 0)   # the census mincores it
        os.ftruncate(fd, 2 * 1024 * 1024)
        return fd

    a._live_memfd = live_memfd

    fc_calls = []

    def fc(method, path, body):
        fc_calls.append((method, path, body))
        return (responses or {}).get(path, "")

    a.fc = fc
    return a, fc_calls


def _verb(a, runs, label="c1", seq=7):
    with mock.patch.object(adapters_fc.subprocess, "run", runs):
        return a.at_verb("checkpoint", {"label": label, "seq": seq})


def _resumed(fc_calls):
    return [c for c in fc_calls
            if c[0] == "PATCH" and c[1] == "/vm"
            and c[2] == {"state": "Resumed"}]


def _paused(fc_calls):
    return [c for c in fc_calls
            if c[0] == "PATCH" and c[1] == "/vm"
            and c[2] == {"state": "Paused"}]


def _plan(rc, out, err):
    return (rc, out, err)


def _assert_not_advanced(a):
    assert a.mem_base == PARENT, f"mem_base advanced: {a.mem_base}"
    assert a.ckpt_manifest == {}, f"manifest promoted: {a.ckpt_manifest}"
    assert a.ckpt_root == {}, f"fs root committed: {a.ckpt_root}"


def test_live_prefault_knob_parsing(_tmp=None):
    with _env(AGENTVFS_FC_LIVE_PREFAULT=None):
        assert FcAgentvfsAdapter._live_prefault() is True, \
            "prefault must default ON (fail-closed)"
    for off in ("0", "false", "off"):
        with _env(AGENTVFS_FC_LIVE_PREFAULT=off):
            assert FcAgentvfsAdapter._live_prefault() is False
    for on in ("1", "", "true", "yes"):
        with _env(AGENTVFS_FC_LIVE_PREFAULT=on):
            assert FcAgentvfsAdapter._live_prefault() is True


def test_default_on_swapclean_continues(tmp):
    """Env unset: the census runs by default; a swap-clean empty plan is
    a proven-safe abstention — the split proceeds, the record carries the
    proof, and the verb sends exactly one Paused + one Resumed."""
    with _env(**_BASE_ENV):
        a, fc_calls = _mk_adapter(tmp)
        runs = _FakeRuns(plan=_plan(
            0, json.dumps({"ranges": []}),
            "proof=swap-clean scope=global\n"))
        m = _verb(a, runs)
        assert len(runs.plans()) == 1, "prefault census did not run by default"
        assert len(runs.splits()) == 1, "swap-clean plan must proceed to split"
        assert not any(c[1] == "/vm/pre-fault-memory" for c in fc_calls), \
            "an empty plan must not PUT"
        assert m["prefault_skipped"] is None
        assert m["prefault_proof"] == "swap-clean"
        assert m["prefault_ranges"] == 0
        assert m["status"] == "ok"
        assert m["manifest"] == MANIFEST
        assert a.mem_base == MANIFEST and a.ckpt_manifest["c1"] == MANIFEST
        assert len(_paused(fc_calls)) == 1
        assert len(_resumed(fc_calls)) == 1, \
            "success path must send exactly one Resumed"


def test_default_on_armed_faulted_continues(tmp):
    """Env unset + a non-empty plan + a clean 204 PUT: the armed-and-
    faulted success path (the guest-resident re-fault before the split)."""
    with _env(**_BASE_ENV):
        a, fc_calls = _mk_adapter(tmp)
        runs = _FakeRuns(plan=_plan(
            0, json.dumps({"ranges": [{"gpa": 4096, "offset": 4096,
                                       "size": 8192}]}), ""))
        m = _verb(a, runs)
        put = [c for c in fc_calls if c[1] == "/vm/pre-fault-memory"]
        assert len(put) == 1 and put[0][0] == "PUT", "plan ranges not faulted"
        assert m["prefault_skipped"] is None and m["prefault_proof"] is None
        assert m["prefault_ranges"] == 1 and m["prefault_pages"] == 2
        assert len(runs.splits()) == 1 and m["status"] == "ok"
        assert a.mem_base == MANIFEST
        assert len(_resumed(fc_calls)) == 1


def test_plan_nonzero_fails_closed(tmp):
    with _env(**_BASE_ENV):
        a, fc_calls = _mk_adapter(tmp)
        runs = _FakeRuns(plan=_plan(
            7, "", "prefault-plan: pre-fault set 300 MiB > gate 256 MiB\n"))
        try:
            _verb(a, runs)
            raise AssertionError("a nonzero census exit must fail the verb")
        except RuntimeError as e:
            assert "prefault" in str(e) and "plan-exit-7" in str(e), e
        assert runs.splits() == [], "split started after a skipped prefault"
        assert not any(c[1] == "/vm/pre-fault-memory" for c in fc_calls)
        _assert_not_advanced(a)
        assert len(_paused(fc_calls)) == 1
        assert len(_resumed(fc_calls)) == 1, \
            "the paused guest must be Resumed despite the failure"


def test_plan_not_json_fails_closed(tmp):
    with _env(**_BASE_ENV):
        a, fc_calls = _mk_adapter(tmp)
        runs = _FakeRuns(plan=_plan(0, "<html>gateway timeout</html>", ""))
        try:
            _verb(a, runs)
            raise AssertionError("a non-JSON census body must fail the verb")
        except RuntimeError as e:
            assert "prefault" in str(e) and "plan-not-json" in str(e), e
        assert runs.splits() == []
        _assert_not_advanced(a)
        assert len(_resumed(fc_calls)) == 1


def test_prefault_api_error_fails_closed(tmp):
    with _env(**_BASE_ENV):
        a, fc_calls = _mk_adapter(
            tmp, responses={"/vm/pre-fault-memory":
                            '{"fault": "CapabilityMissing"}'})
        runs = _FakeRuns(plan=_plan(
            0, json.dumps({"ranges": [{"gpa": 0, "offset": 0,
                                       "size": 4096}]}), ""))
        try:
            _verb(a, runs)
            raise AssertionError("a pre-fault API error must fail the verb")
        except RuntimeError as e:
            assert "prefault" in str(e) and "api-error" in str(e), e
        assert len([c for c in fc_calls
                    if c[1] == "/vm/pre-fault-memory"]) == 1, \
            "the PUT itself must have been attempted"
        assert runs.splits() == []
        _assert_not_advanced(a)
        assert len(_resumed(fc_calls)) == 1


def test_broker_exception_fails_closed(tmp):
    with _env(**_BASE_ENV):
        a, fc_calls = _mk_adapter(tmp)
        runs = _FakeRuns()

        real_open = os.open

        def deny_pagemap(path, *args, **kw):
            if "pagemap" in str(path):
                raise PermissionError(13, "yama denied")
            return real_open(path, *args, **kw)

        with mock.patch.object(adapters_fc.os, "open",
                               side_effect=deny_pagemap):
            try:
                _verb(a, runs)
                raise AssertionError("a broker exception must fail the verb")
            except RuntimeError as e:
                assert "prefault" in str(e) and "plan-failed" in str(e), e
        assert runs.plans() == [], "census spawned without the brokered fd"
        assert runs.splits() == []
        _assert_not_advanced(a)
        assert len(_resumed(fc_calls)) == 1


def test_explicit_zero_opts_out(tmp):
    with _env(**dict(_BASE_ENV, AGENTVFS_FC_LIVE_PREFAULT="0")):
        a, fc_calls = _mk_adapter(tmp)
        runs = _FakeRuns()   # any plan here would trip the fail-closed gate
        m = _verb(a, runs)
        assert runs.plans() == [], "=0 must not run the census"
        assert len(runs.splits()) == 1
        assert not any("prefault" in k for k in m), \
            f"legacy record shape must not carry prefault fields: {m}"
        assert m["status"] == "ok" and a.mem_base == MANIFEST
        assert len(_resumed(fc_calls)) == 1


def test_split_failure_resumes_guest(tmp):
    """The fence is not prefault-specific: any post-pause raise (here the
    split itself) resumes the guest and propagates."""
    with _env(**_BASE_ENV):
        a, fc_calls = _mk_adapter(tmp)
        runs = _FakeRuns(
            plan=_plan(0, json.dumps({"ranges": []}),
                       "proof=swap-clean scope=guest\n"),
            split=(1, "", "EIO: store append\n"))
        try:
            _verb(a, runs)
            raise AssertionError("a failed split must fail the verb")
        except RuntimeError as e:
            assert "live memsnap split failed" in str(e), e
        _assert_not_advanced(a)
        assert len(_resumed(fc_calls)) == 1, \
            "the paused guest must be Resumed despite the failed split"


def test_base_exception_also_resumes_guest(tmp):
    """KeyboardInterrupt is BaseException, not Exception: the fence must
    repair the pause window and then propagate the original interrupt."""
    class SplitInterrupt(_FakeRuns):
        def __call__(self, argv, **kw):
            if len(argv) > 1 and argv[1] == "split":
                raise KeyboardInterrupt()
            return super().__call__(argv, **kw)

    with _env(**_BASE_ENV):
        a, fc_calls = _mk_adapter(tmp)
        runs = SplitInterrupt()
        try:
            _verb(a, runs)
            raise AssertionError("KeyboardInterrupt must propagate")
        except KeyboardInterrupt:
            pass
        _assert_not_advanced(a)
        assert len(_resumed(fc_calls)) == 1, \
            "KeyboardInterrupt must not leave the guest Paused"


def test_resume_fence_diagnostics_never_mask_the_checkpoint_error(tmp):
    """A failed resume PATCH and a closed diagnostic pipe are both
    best-effort: neither may replace the split error that opened the fence."""
    with _env(**_BASE_ENV):
        for fail_resume in (False, True):
            a, fc_calls = _mk_adapter(Path(tmp) / str(fail_resume))
            runs = _FakeRuns(split=(1, "", "EIO: store append\n"))
            real_fc = a.fc

            def fc(method, path, body, real_fc=real_fc):
                if fail_resume and body == {"state": "Resumed"}:
                    fc_calls.append((method, path, body))
                    raise OSError("resume transport closed")
                return real_fc(method, path, body)

            a.fc = fc
            with mock.patch("builtins.print",
                            side_effect=BrokenPipeError("log pipe closed")):
                try:
                    _verb(a, runs)
                    raise AssertionError("the split failure must propagate")
                except RuntimeError as e:
                    assert "live memsnap split failed" in str(e), e
                    assert "log pipe closed" not in str(e), e
                    assert "resume transport closed" not in str(e), e
            assert a.ckpt_paused is False
            assert len(_resumed(fc_calls)) == 1
            _assert_not_advanced(a)


def test_raise_before_pause_never_resumes(tmp):
    """A pre-pause raise (the guest is RUNNING) must not send a stray
    Resumed."""
    with _env(**_BASE_ENV):
        a, fc_calls = _mk_adapter(tmp)
        runs = _FakeRuns()

        def dead_fc(method, path, body):
            fc_calls.append((method, path, body))
            if body == {"state": "Paused"}:
                raise RuntimeError("curl: (7) fc.sock: No such file")
            return ""

        a.fc = dead_fc
        try:
            _verb(a, runs)
            raise AssertionError("the FC failure must fail the verb")
        except RuntimeError as e:
            assert "fc.sock" in str(e), e
        assert _resumed(fc_calls) == [], "stray Resumed on a pre-pause raise"


def test_fs_only_checkpoint_fence(tmp):
    """The RAM-free arm shares the same public seam: a daemon failure
    after the pause resumes the guest; success resumes exactly once."""
    fs_env = dict(_BASE_ENV, AGENTVFS_FC_CKPT="fs",
                  AGENTVFS_FC_ROLLBACK="inplace")
    with _env(**fs_env):
        a, fc_calls = _mk_adapter(tmp)

        def dead_daemon(method, path, body=None):
            raise RuntimeError("daemon socket died")

        a.api = dead_daemon
        try:
            _verb(a, _FakeRuns())
            raise AssertionError("a failed fs verb must fail the checkpoint")
        except RuntimeError as e:
            assert "daemon socket died" in str(e), e
        assert len(_paused(fc_calls)) == 1
        assert len(_resumed(fc_calls)) == 1, \
            "fs-only arm: the paused guest must be Resumed on failure"

        a2, fc_calls2 = _mk_adapter(tmp)

        def daemon(method, path, body=None):
            assert path == "/api/v2/agentvfs/checkpoint"
            return '{"root": "r-1", "harvest": {}}'

        a2.api = daemon
        m = _verb(a2, _FakeRuns())
        assert m["status"] == "ok" and m["ram_free"] is True
        assert a2.ckpt_root["c1"] == "r-1"
        assert len(_resumed(fc_calls2)) == 1


def main():
    tests = [(k, v) for k, v in sorted(globals().items())
             if k.startswith("test_") and callable(v)]
    failed = []
    for name, fn in tests:
        try:
            with tempfile.TemporaryDirectory() as tmp:
                fn(tmp)
        except Exception as e:  # noqa: BLE001 — report all, then exit red
            failed.append((name, e))
            print(f"FAIL {name}: {type(e).__name__}: {e}")
        else:
            print(f"pass {name}")
    if failed:
        print(f"fc_checkpoint_test: {len(failed)}/{len(tests)} FAILED")
        sys.exit(1)
    print(f"fc_checkpoint_test: ALL PASS ({len(tests)} tests)")


if __name__ == "__main__":
    main()
