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
import io
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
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
    "AGENTVFS_PHASE0_METRICS": None,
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


def _read_jsonl(path):
    p = Path(path)
    if not p.exists():
        return []
    return [json.loads(line) for line in p.read_text().splitlines() if line]


def _assert_event_shape(events, phase=None, labels=None):
    last = None
    for e in events:
        assert isinstance(e.get("ts"), (int, float)), e
        assert "phase" in e and "event" in e and "label" in e, e
        if phase is not None:
            assert e["phase"] == phase, e
        if labels is not None:
            assert e["label"] in labels, e
        if last is not None:
            assert e["ts"] >= last, f"non-monotonic ts: {e} after {last}"
        last = e["ts"]


class _FakeProc:
    def __init__(self):
        self.rc = None
        self.killed = False

    def poll(self):
        return self.rc

    def kill(self):
        self.killed = True
        self.rc = -9

    def wait(self, timeout=None):
        return 0 if self.rc is None else self.rc


def test_phase0_gate_values(_tmp=None):
    for val, expect in ((None, False), ("0", False), ("true", False),
                        ("yes", False), ("1", True)):
        with _env(AGENTVFS_PHASE0_METRICS=val):
            assert adapters_fc.phase0_enabled() is expect, (val, expect)


def test_phase0_default_off_no_difference(tmp):
    def run_case(root, env_extra):
        with _env(**dict(_BASE_ENV, **env_extra)):
            a, fc_calls = _mk_adapter(root)
            runs = _FakeRuns(
                plan=_plan(0, json.dumps({"ranges": []}),
                           "proof=swap-clean scope=global\n"),
                split=(0, MANIFEST + "\n",
                       "memstore open: 5 ms (base 1 entries, delta 0 entries)\n"))
            m = _verb(a, runs)
            files = sorted(str(p.relative_to(root))
                           for p in Path(root).rglob("*") if p.is_file())
            return m, files

    off_root = Path(tmp) / "off"
    off_root.mkdir()
    m_off, files_off = run_case(off_root, {})
    assert not [f for f in files_off
                if "phase0" in f or f.endswith("prepare.json")
                or f.endswith(".stderr.log")], files_off
    off0_root = Path(tmp) / "off0"
    off0_root.mkdir()
    m_off0, files_off0 = run_case(off0_root,
                                  {"AGENTVFS_PHASE0_METRICS": "0"})
    assert set(m_off) == set(m_off0)
    assert files_off == files_off0
    on_root = Path(tmp) / "on"
    on_root.mkdir()
    m_on, files_on = run_case(on_root, {"AGENTVFS_PHASE0_METRICS": "1"})
    assert set(m_off.keys()) == set(m_on.keys()), (
        set(m_off) ^ set(m_on))
    timing_keys = {"latency_us", "dump_us", "fs_us", "live_hash_us",
                   "prefault_us", "dirty_fetch_us"}
    for k in m_off:
        if k in timing_keys:
            continue
        assert m_off[k] == m_on[k], (k, m_off[k], m_on[k])
    assert "cell/phase0-events.jsonl" in files_on
    assert "cell/run/split-c1.stderr.log" in files_on
    assert "cell/run/prefault-plan-c1.stderr.log" in files_on
    assert "memstore open: 5 ms" in (
        on_root / "cell" / "run" / "split-c1.stderr.log").read_text()
    assert not any("phase0-watch" in f or "prepare.json" in f
                   for f in files_on)


def test_phase0_prepare_events_and_prepare_json(tmp):
    root = Path(tmp)
    fixture = root / "fixture"
    fixture.mkdir()
    (fixture / "boot.rafs").write_bytes(b"x")
    run_dir = root / "cell"
    (run_dir / "run").mkdir(parents=True)
    env = dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1",
               AGENTVFS_FC_DAX="0", AGENTVFS_FC_POOL="0")
    with _env(**env):
        a = FcAgentvfsAdapter({"instance": "i", "shape": "linear",
                               "run_dir": run_dir, "think_cap": 0,
                               "mirror": str(root), "driver": str(root)})
        a.sandbox = root / "sandbox"
        a.act = a.sandbox
        a._fixture_dir = lambda: fixture
        a._build_fixture = mock.Mock()
        a._write_cfg = mock.Mock()
        a._start_nydusd = mock.Mock(return_value=mock.Mock(pid=111))
        a._start_fc = mock.Mock(return_value=(mock.Mock(pid=222), 99))
        a.fc = mock.Mock(return_value="")
        a._glog_tail = mock.Mock()
        a._baseline_full = mock.Mock()
        with mock.patch.object(adapters_fc.os, "access", return_value=True):
            a.prepare()
        assert isinstance(a.prepare_s, float) and a.prepare_s >= 0
        assert a._build_fixture.call_count == 0
        prep = json.loads((run_dir / "prepare.json").read_text())
        assert prep["prepare_s"] == a.prepare_s
        events = _read_jsonl(run_dir / "phase0-events.jsonl")
        _assert_event_shape(events, phase="prepare", labels={"prepare"})
        starts = [e["event"] for e in events if e["event"].endswith("_start")]
        assert starts == [
            "prepare_start", "fixture_check_start", "uffd_check_start",
            "sandbox_setup_start", "cfg_write_start", "nydusd_start",
            "fc_start", "fc_config_start", "boot_wait_start",
            "settled_wait_start", "baseline_start",
        ], starts
        assert events[0]["event"] == "prepare_start"
        assert events[0]["labels"]["restore_mode"] == "uffd"
        assert events[0]["labels"]["ckpt_mode"] == "live_sync"
        assert events[-1]["event"] == "prepare_end"
        assert events[-1]["prepare_s"] == a.prepare_s
        assert isinstance(events[-1]["duration_us"], int)
        assert all(e.get("duration_us", 0) >= 0 for e in events
                   if e["event"].endswith("_end"))


def test_phase0_prepare_failure_flushes_events(tmp):
    root = Path(tmp)
    fixture = root / "fixture"
    fixture.mkdir()
    (fixture / "boot.rafs").write_bytes(b"x")
    env = dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1",
               AGENTVFS_FC_DAX="0", AGENTVFS_FC_POOL="0")

    def make_adapter(cell):
        run_dir = root / cell
        (run_dir / "run").mkdir(parents=True)
        a = FcAgentvfsAdapter({"instance": "i", "shape": "linear",
                               "run_dir": run_dir, "think_cap": 0,
                               "mirror": str(root), "driver": str(root)})
        a.sandbox = root / f"{cell}-sandbox"
        a.act = a.sandbox
        a._fixture_dir = lambda: fixture
        a._build_fixture = mock.Mock()
        return a, run_dir

    with _env(**env):
        a, run_dir = make_adapter("cell")
        with mock.patch.object(adapters_fc.os, "access", return_value=False):
            try:
                a.prepare()
                raise AssertionError("UFFD permission failure must raise")
            except RuntimeError as e:
                assert "/dev/userfaultfd not accessible" in str(e), e
        events = _read_jsonl(run_dir / "phase0-events.jsonl")
        _assert_event_shape(events, phase="prepare", labels={"prepare"})
        assert [e["event"] for e in events] == [
            "prepare_start", "fixture_check_start", "fixture_check_end",
            "uffd_check_start", "prepare_error", "prepare_end",
        ]
        err = [e for e in events if e["event"] == "prepare_error"][0]
        assert "RuntimeError" in err["error"]
        assert "/dev/userfaultfd" in err["error"]
        end = events[-1]
        assert end["status"] == "failed"
        assert "/dev/userfaultfd" in end["error"]
        assert isinstance(a.prepare_s, float) and a.prepare_s >= 0
        prep = json.loads((run_dir / "prepare.json").read_text())
        assert prep["prepare_s"] == a.prepare_s
        # a failing instrumentation flush must not mask the original error
        b, run_b = make_adapter("cell2")
        with mock.patch.object(adapters_fc.os, "access", return_value=False), \
                mock.patch.object(FcAgentvfsAdapter, "_phase0_flush",
                                  side_effect=RuntimeError("flush boom")):
            try:
                b.prepare()
                raise AssertionError("UFFD permission failure must raise")
            except RuntimeError as e:
                assert "/dev/userfaultfd not accessible" in str(e), e
                assert "flush boom" not in str(e)
        assert run_b.exists()


def test_phase0_watch_join_timeout_snapshot(tmp):
    import harness
    root = Path(tmp)
    run_dir = root / "cell"
    (run_dir / "run").mkdir(parents=True)

    class _SlowPostAdapter:
        def __init__(self):
            self.entered = threading.Event()
            self.release = threading.Event()
            self.calls = []
            self._phase0_queue_depth = 0

        def verb_events(self, stop):
            yield {"seq": 1, "verb": "checkpoint", "label": "c1"}

        def at_verb(self, verb, req):
            self.calls.append(("at", verb))
            return {"verb": verb, "latency_us": 5, "status": "ok",
                    "store_bytes_delta": 0, "rss_bytes_delta": 0}

        def respond(self, req, ok, extra=None):
            self.calls.append(("respond", req["seq"], ok))

        def post_verb(self, req, m):
            self.calls.append(("post-start", req["seq"]))
            self.entered.set()
            assert self.release.wait(timeout=5), "release not signaled"
            self.calls.append(("post-end", req["seq"]))

    env = dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1")
    with _env(**env):
        adapter = _SlowPostAdapter()
        metrics = []
        stop = threading.Event()
        journal = harness._WatchJournal(run_dir / "phase0-watch.jsonl")
        watcher = threading.Thread(
            target=harness.watch_verbs,
            args=(adapter, run_dir, metrics, stop, journal), daemon=True)
        watcher.start()
        assert adapter.entered.wait(timeout=2), "post_verb never started"
        # main's join(5) times out while post_verb blocks the watcher
        harness._stop_watch_verbs(watcher, stop, journal, join_timeout=0.1)
        assert watcher.is_alive(), "post_verb should still block the watcher"
        lines = [json.loads(ln) for ln in
                 (run_dir / "phase0-watch.jsonl").read_text().splitlines()
                 if ln]
        _assert_event_shape(lines, phase="watch")
        assert [e["event"] for e in lines] == [
            "event_yield", "handler_start", "handler_end",
            "respond_start", "respond_end", "post_verb_start"], lines
        adapter.release.set()
        watcher.join(timeout=2)
        assert not watcher.is_alive()
        lines2 = [json.loads(ln) for ln in
                  (run_dir / "phase0-watch.jsonl").read_text().splitlines()
                  if ln]
        _assert_event_shape(lines2, phase="watch")
        assert [e["event"] for e in lines2] == [
            "event_yield", "handler_start", "handler_end",
            "respond_start", "respond_end", "post_verb_start",
            "post_verb_end", "next_loop"], [e["event"] for e in lines2]
        assert len(lines2) == 8
        assert len({e["event"] for e in lines2}) == 8
        assert len(metrics) == 1


def test_phase0_fork_child_done_ts_excludes_cleanup(tmp):
    root = Path(tmp)
    env = dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1",
               AGENTVFS_FC_POOL="0")
    with _env(**env):
        a, _ = _mk_adapter(root)
        a.fixture = root / "fixture"
        a.sandbox = root / "sandbox"
        a.sandbox.mkdir(parents=True)
        a.act = a.sandbox
        a.ckpt_snap["c1"] = root / "snap-c1.vmstate"
        a.ckpt_manifest["c1"] = "b" * 64
        a.ckpt_seq = {"c1": 2}
        a.last_ckpt = "c1"
        a._mem_depth_promote = mock.Mock(return_value=1)
        a._start_serve_family = mock.Mock(return_value=_FakeProc())
        a._start_nydusd = mock.Mock(return_value=_FakeProc())

        def fake_start_fc(dir, glog_path=None):
            d = Path(dir)
            d.mkdir(parents=True, exist_ok=True)
            (d / "store").mkdir(exist_ok=True)
            gp = Path(glog_path or (d / "guest.log"))
            gp.parent.mkdir(parents=True, exist_ok=True)
            gp.write_text("ASRUN_DONE\n")
            fd = os.open(os.devnull, os.O_WRONLY)
            return _FakeProc(), fd

        a._start_fc = fake_start_fc
        du_times = []

        def slow_sh_out(cmd, **kw):
            assert os.path.basename(cmd[0]) == "du", cmd
            du_times.append(time.monotonic())
            time.sleep(0.35)
            du_times.append(time.monotonic())
            return "0\t/store"

        with mock.patch.object(
                adapters_fc.subprocess, "run",
                return_value=subprocess.CompletedProcess([], 0, "", "")), \
                mock.patch.object(adapters_fc, "sh_out",
                                  side_effect=slow_sh_out):
            m = a.at_verb("fork", {"label": "f1", "n": 1, "pc": 10,
                                   "seq": 3})
        assert m["status"] == "ok"
        assert len(du_times) == 2
        assert du_times[1] - du_times[0] >= 0.3
        events = _read_jsonl(root / "cell" / "phase0-events.jsonl")
        _assert_event_shape(events, phase="fork", labels={"f1"})
        cd = [e for e in events if e["event"] == "child_done"][0]
        assert cd["ts"] <= du_times[0], (cd["ts"], du_times)
        assert cd["ts"] < du_times[1] - 0.25, (cd["ts"], du_times)
        fork_start = events[0]
        assert fork_start["event"] == "fork_start"
        diff = (cd["ts"] - fork_start["ts"]) - cd["done_us"] / 1e6
        assert abs(diff) < 0.05, (diff, cd["done_us"])
        assert cd["done_us"] == m["children"][0]["done_us"]


def test_phase0_baseline_events_and_stderr(tmp):
    root = Path(tmp)
    env = dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1")
    with _env(**env):
        a, _ = _mk_adapter(root)
        a.sandbox = root / "sandbox"
        a.sandbox.mkdir(parents=True)
        a.act = a.sandbox
        (a.sandbox / "snap-baseline.mem").write_bytes(b"x")
        fc_calls = []
        a.fc = lambda method, path, body: (
            fc_calls.append((method, path, body)) or "")

        def fake_run(argv, **kw):
            exe = os.path.basename(argv[0])
            if exe == "store_dump":
                return subprocess.CompletedProcess(
                    argv, 0, "branch=main root=abc\n", "")
            if exe == "memsnap":
                return subprocess.CompletedProcess(
                    argv, 0, MANIFEST + "\n",
                    "memstore open: 4 ms (base 1 entries, delta 0 entries)\n")
            if exe == "du":
                return subprocess.CompletedProcess(argv, 0, "1234\t/store\n", "")
            raise AssertionError(f"unexpected subprocess call: {argv}")

        with mock.patch.object(adapters_fc.subprocess, "run",
                               side_effect=fake_run):
            a._baseline_full()
        a._phase0_flush()
        assert a.mem_base == MANIFEST
        rec = json.loads((a.run_dir / "run"
                          / "prepare-baseline.json").read_text())
        assert rec["manifest"] == MANIFEST
        assert rec["fs_root"] == "abc"
        assert rec["store_bytes"] == 1234
        assert isinstance(rec["snap_us"], int) and isinstance(rec["split_us"], int)
        events = _read_jsonl(a.run_dir / "phase0-events.jsonl")
        _assert_event_shape(events, phase="prepare", labels={"prepare"})
        assert [e["event"] for e in events] == [
            "baseline_pause_patch_start", "baseline_pause_patch_end",
            "baseline_snapshot_create_start", "baseline_snapshot_create_end",
            "baseline_resume_patch_start", "baseline_resume_patch_end",
            "baseline_store_dump_start", "baseline_store_dump_end",
            "baseline_split_start", "baseline_split_end",
            "baseline_store_du_start", "baseline_store_du_end",
        ]
        assert [c[1] for c in fc_calls] == [
            "/vm", "/snapshot/create", "/vm"]
        assert fc_calls[0][2] == {"state": "Paused"}
        assert fc_calls[2][2] == {"state": "Resumed"}
        assert (a.run_dir / "run" / "split-baseline.stderr.log").read_text() \
            == "memstore open: 4 ms (base 1 entries, delta 0 entries)\n"


def test_phase0_checkpoint_events_and_pause_window(tmp):
    env = dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1")
    with _env(**env):
        a, fc_calls = _mk_adapter(tmp)
        runs = _FakeRuns(
            plan=_plan(0, json.dumps({"ranges": []}),
                       "proof=swap-clean scope=global\n"),
            split=(0, MANIFEST + "\n",
                   "memstore open: 12 ms (base 2 entries, delta 1 entries)\n"))
        m = _verb(a, runs, label="c1", seq=7)
        assert m["status"] == "ok" and m["snap_type"] == "Diff"
        events = _read_jsonl(Path(tmp) / "cell" / "phase0-events.jsonl")
        _assert_event_shape(events, phase="checkpoint", labels={"c1"})
        names = [e["event"] for e in events]
        assert names == [
            "checkpoint_start", "pause_patch_start", "pause_patch_end",
            "snapshot_create_start", "snapshot_create_end",
            "runtime_prepare_start", "runtime_prepare_end",
            "live_memfd_start", "live_memfd_end",
            "prefault_start", "prefault_end",
            "capture_split_start", "capture_split_end",
            "present_census_start", "present_census_end",
            "resume_patch_start", "resume_patch_end", "pause_window",
            "runtime_publish_start", "runtime_publish_end",
            "store_du_start", "store_du_end", "checkpoint_end",
        ], names
        start = events[0]
        assert start["mode"] == "live_sync"
        assert start["labels"]["restore_mode"] == "uffd"
        assert start["labels"]["rollback_mode"] in ("restore_uffd",
                                                    "inplace_fs")
        assert start["labels"]["ckpt_mode"] == "live_sync"
        end = events[-1]
        assert end["mode"] == "live_sync"
        assert end["status"] == "ok" and end["snap_type"] == "Diff"
        assert end["latency_us"] == m["latency_us"]
        assert end["live"] is True and end["full"] is False
        assert end["defer"] is False
        pw = [e for e in events if e["event"] == "pause_window"][0]
        assert pw["label"] == "c1"
        assert isinstance(pw["full_pause_window_us"], int)
        assert isinstance(pw["paused_interval_us"], int)
        assert 0 <= pw["paused_interval_us"] <= pw["full_pause_window_us"]
        bd = pw["breakdown"]
        for k in ("pause_patch_us", "snapshot_create_us",
                  "runtime_prepare_us", "dirty_fetch_us", "prefault_us",
                  "capture_split_us", "file_split_us",
                  "present_census_us", "resume_patch_us"):
            assert k in bd, k
        for k in ("pause_patch_us", "snapshot_create_us",
                  "runtime_prepare_us", "prefault_us",
                  "capture_split_us", "present_census_us",
                  "resume_patch_us"):
            assert isinstance(bd[k], int) and bd[k] >= 0, (k, bd[k])
        assert bd["dirty_fetch_us"] is None and bd["file_split_us"] is None
        split_err = (Path(tmp) / "cell" / "run"
                     / "split-c1.stderr.log").read_text()
        assert "memstore open: 12 ms" in split_err
        pf_err = (Path(tmp) / "cell" / "run"
                  / "prefault-plan-c1.stderr.log").read_text()
        assert "proof=swap-clean" in pf_err


def test_phase0_checkpoint_failure_fence_events(tmp):
    env = dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1")
    with _env(**env):
        a, fc_calls = _mk_adapter(tmp)
        runs = _FakeRuns(plan=_plan(7, "", "gate\n"))
        try:
            _verb(a, runs, label="c1", seq=7)
            raise AssertionError("a nonzero census exit must fail the verb")
        except RuntimeError as e:
            assert "plan-exit-7" in str(e), e
        events = _read_jsonl(Path(tmp) / "cell" / "phase0-events.jsonl")
        _assert_event_shape(events, phase="checkpoint", labels={"c1"})
        names = [e["event"] for e in events]
        assert names[0] == "checkpoint_start"
        assert "prefault_end" in names
        assert "resume_fence_start" in names and "resume_fence_end" in names
        assert names.index("resume_fence_start") > names.index("prefault_end")
        assert names[-1] == "resume_fence_end"


def test_phase0_fs_only_checkpoint_events(tmp):
    env = dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1",
               AGENTVFS_FC_CKPT="fs", AGENTVFS_FC_ROLLBACK="inplace")
    with _env(**env):
        a, fc_calls = _mk_adapter(tmp)

        def daemon(method, path, body=None):
            assert path == "/api/v2/agentvfs/checkpoint"
            return '{"root": "r-1", "harvest": {}}'

        a.api = daemon
        m = _verb(a, _FakeRuns())
        assert m["snap_type"] == "fs-only" and m["ram_free"] is True
        events = _read_jsonl(Path(tmp) / "cell" / "phase0-events.jsonl")
        _assert_event_shape(events, phase="checkpoint", labels={"c1"})
        names = [e["event"] for e in events]
        assert names == [
            "checkpoint_start", "pause_patch_start", "pause_patch_end",
            "fs_checkpoint_start", "fs_checkpoint_end",
            "resume_patch_start", "resume_patch_end", "pause_window",
            "store_du_start", "store_du_end", "checkpoint_end",
        ], names
        assert events[0]["mode"] == "fs_only"
        assert events[0]["labels"]["ckpt_mode"] == "fs_only"
        assert events[-1]["snap_type"] == "fs-only"
        pw = [e for e in events if e["event"] == "pause_window"][0]
        assert isinstance(pw["breakdown"]["fs_checkpoint_us"], int)
        assert 0 <= pw["paused_interval_us"] <= pw["full_pause_window_us"]


def test_phase0_rollback_events_and_modes(tmp):
    root = Path(tmp)
    env = dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1",
               AGENTVFS_FC_ROLLBACK="restore", AGENTVFS_FC_POOL="0")
    with _env(**env):
        a, fc_calls = _mk_adapter(root / "restore")
        a.restore_mode = "uffd"
        a.ckpt_root["c1"] = "/root-1"
        a.ckpt_snap["c1"] = root / "snap.vmstate"
        a.ckpt_manifest["c1"] = "a" * 64
        a.ckpt_seq = {"c1": 4}
        a.last_ckpt = "c1"
        fd0 = os.open(root / "fifo0", os.O_RDWR | os.O_CREAT)
        fd1 = os.open(root / "fifo1", os.O_RDWR | os.O_CREAT)
        a.fifo_fd = fd0
        act = root / "act"
        act.mkdir()
        a.api = mock.Mock(return_value='{"ok": true}')
        a._kill_active = mock.Mock()
        a._pool_claim = mock.Mock(return_value={
            "dir": act, "fc": _FakeProc(), "fifo_fd": fd1})
        a._serve_claim = mock.Mock(return_value=(act, _FakeProc(), True))
        a._write_cfg = mock.Mock()
        a._start_nydusd = mock.Mock(return_value=_FakeProc())
        a.fc = mock.Mock(return_value="")
        a._mem_depth_promote = mock.Mock()
        m = a.at_verb("rollback", {"label": "c1", "seq": 5,
                                   "resume_step": 6})
        assert m["status"] == "ok" and m["fs_us"] >= 0
        events = _read_jsonl(root / "restore" / "cell"
                             / "phase0-events.jsonl")
        _assert_event_shape(events, phase="rollback", labels={"c1"})
        names = [e["event"] for e in events]
        assert names == [
            "rollback_start", "fs_rollback_api_start",
            "fs_rollback_api_end", "kill_active_start", "kill_active_end",
            "pool_claim_start", "pool_claim_end",
            "serve_claim_start", "serve_claim_end",
            "cfg_write_start", "cfg_write_end",
            "nydusd_start", "nydusd_end",
            "pin_rollback_api_start", "pin_rollback_api_end",
            "snapshot_load_start", "snapshot_load_end",
            "go_write_start", "go_write_end",
            "mem_depth_promote_start", "mem_depth_promote_end",
            "rollback_end",
        ], names
        assert events[0]["mode"] == "restore_uffd"
        assert events[0]["labels"]["restore_mode"] == "uffd"
        assert events[0]["labels"]["rollback_mode"] == "restore_uffd"
        assert events[-1]["mode"] == "restore_uffd"
        assert events[-1]["latency_us"] == m["latency_us"]
        assert events[-1]["status"] == "ok"
        os.close(fd1)

    env2 = dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1",
                AGENTVFS_FC_ROLLBACK="inplace", AGENTVFS_FC_POOL="0")
    with _env(**env2):
        a, fc_calls = _mk_adapter(root / "inplace")
        a.sandbox.mkdir(parents=True, exist_ok=True)
        (a.sandbox / "guest.log").write_text(
            "RBDRAIN_SYNCED seq=5 ops=0 stop_ms=1 sync_ms=2\n")
        a.ckpt_root["c1"] = "/root-1"
        a.ckpt_seq = {"c1": 4}
        fd = os.open(root / "fifo", os.O_RDWR | os.O_CREAT)
        a.fifo_fd = fd
        a.api = mock.Mock(return_value=json.dumps({
            "head": "/root-1", "delta": {"ops": [], "open_rewound": []}}))
        m = a.at_verb("rollback", {"label": "c1", "seq": 5,
                                   "resume_step": 6})
        assert m["inplace"] is True and m["status"] == "ok"
        events = _read_jsonl(root / "inplace" / "cell"
                             / "phase0-events.jsonl")
        _assert_event_shape(events, phase="rollback", labels={"c1"})
        names = [e["event"] for e in events]
        assert names == [
            "rollback_start", "drain_wait_start", "drain_wait_end",
            "inplace_rollback_api_start", "inplace_rollback_api_end",
            "go_write_start", "go_write_end", "rollback_end",
        ], names
        assert events[0]["mode"] == "inplace_fs"
        assert events[0]["labels"]["rollback_mode"] == "inplace_fs"
        assert events[0]["drained"] is True
        assert events[-1]["inplace"] is True
        assert events[-1]["latency_us"] == m["latency_us"]
        os.close(fd)


def test_phase0_fork_events(tmp):
    root = Path(tmp)
    env = dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1",
               AGENTVFS_FC_POOL="0")
    with _env(**env):
        a, fc_calls = _mk_adapter(root)
        a.fixture = root / "fixture"
        a.sandbox = root / "sandbox"
        a.sandbox.mkdir(parents=True)
        a.act = a.sandbox
        a.ckpt_snap["c1"] = root / "snap-c1.vmstate"
        a.ckpt_manifest["c1"] = "b" * 64
        a.ckpt_seq = {"c1": 2}
        a.last_ckpt = "c1"
        a._mem_depth_promote = mock.Mock(return_value=1)
        a._start_serve_family = mock.Mock(return_value=_FakeProc())
        a._start_nydusd = mock.Mock(return_value=_FakeProc())

        def fake_start_fc(dir, glog_path=None):
            gp = Path(glog_path or (Path(dir) / "guest.log"))
            gp.parent.mkdir(parents=True, exist_ok=True)
            gp.write_text("ASRUN_DONE\n")
            fd = os.open(os.devnull, os.O_WRONLY)
            return _FakeProc(), fd

        a._start_fc = fake_start_fc
        with mock.patch.object(
                adapters_fc.subprocess, "run",
                return_value=subprocess.CompletedProcess([], 0, "", "")):
            m = a.at_verb("fork", {"label": "f1", "n": 1, "pc": 10,
                                   "seq": 3})
        assert m["status"] == "ok"
        assert m["children"][0]["done"] is True
        events = _read_jsonl(root / "cell" / "phase0-events.jsonl")
        _assert_event_shape(events, phase="fork", labels={"f1"})
        names = [e["event"] for e in events]
        assert names[0] == "fork_start" and names[-1] == "fork_end"
        for stage in ("setup", "family_serve", "spawn_join", "go",
                      "children_wait", "family_serve_wait"):
            assert f"{stage}_start" in names, (stage, names)
            assert f"{stage}_end" in names, (stage, names)
        assert "child_spawn_start" in names and "child_spawn_end" in names
        assert "child_load_start" in names and "child_load_end" in names
        assert "child_done" in names
        main_events = {
            "fork_start", "setup_start", "setup_end",
            "family_serve_start", "family_serve_end",
            "spawn_join_start", "spawn_join_end", "go_start", "go_end",
            "children_wait_start", "children_wait_end",
            "family_serve_wait_start", "family_serve_wait_end",
            "fork_end"}
        main_order = [n for n in names if n in main_events]
        assert main_order == [
            "fork_start", "setup_start", "setup_end",
            "family_serve_start", "family_serve_end",
            "spawn_join_start", "spawn_join_end", "go_start", "go_end",
            "children_wait_start", "children_wait_end",
            "family_serve_wait_start", "family_serve_wait_end",
            "fork_end"], main_order
        start = events[0]
        assert start["mode"] == "uffd_family_serve"
        assert start["family_serve"] is True
        assert start["labels"]["restore_mode"] == "uffd"
        assert events[-1]["status"] == "ok"
        assert events[-1]["latency_us"] == m["latency_us"]
        child_ev = [e for e in events if e["event"] == "child_done"][0]
        assert child_ev["idx"] == 1 and child_ev["done"] is True
        assert child_ev["done_us"] == m["children"][0]["done_us"]


def test_phase0_watch_events_and_queue(tmp):
    import harness

    class _WatchAdapter:
        def __init__(self):
            self.calls = []
            self._phase0_queue_depth = 1

        def verb_events(self, stop):
            yield {"seq": 1, "verb": "checkpoint", "label": "c1"}
            self._phase0_queue_depth = 0
            yield {"seq": 2, "verb": "rollback", "label": "r1"}

        def at_verb(self, verb, req):
            self.calls.append(("at", verb))
            return {"verb": verb, "latency_us": 5, "status": "ok",
                    "store_bytes_delta": 0, "rss_bytes_delta": 0}

        def respond(self, req, ok, extra=None):
            self.calls.append(("respond", req["seq"], ok))

        def post_verb(self, req, m):
            self.calls.append(("post", req["seq"]))

    for mode, expect_events in (("off", False), ("on", True)):
        root = Path(tmp) / mode
        run_dir = root / "cell"
        (run_dir / "run").mkdir(parents=True)
        env = dict(_BASE_ENV)
        if mode == "on":
            env["AGENTVFS_PHASE0_METRICS"] = "1"
        with _env(**env):
            adapter = _WatchAdapter()
            metrics = []
            stop = threading.Event()
            harness.watch_verbs(adapter, run_dir, metrics, stop)
        assert len(metrics) == 2
        assert [c[0] for c in adapter.calls] == [
            "at", "respond", "post", "at", "respond", "post"]
        p = run_dir / "phase0-watch.jsonl"
        if not expect_events:
            assert not p.exists()
            continue
        lines = [json.loads(ln) for ln in p.read_text().splitlines() if ln]
        _assert_event_shape(lines, phase="watch")
        assert len(lines) == 16, len(lines)
        for i, (label, seq, verb) in enumerate((
                ("c1", 1, "checkpoint"), ("r1", 2, "rollback"))):
            chunk = lines[i * 8:(i + 1) * 8]
            assert [e["event"] for e in chunk] == [
                "event_yield", "handler_start", "handler_end",
                "respond_start", "respond_end", "post_verb_start",
                "post_verb_end", "next_loop"], [e["event"] for e in chunk]
            assert all(e["label"] == label and e["seq"] == seq
                       and e["verb"] == verb for e in chunk)
            assert chunk[0]["channel"] == "adapter"
            assert chunk[0]["queue_depth"] == 1 - i
            assert chunk[-1]["queue_depth"] == 1 - i
            assert isinstance(chunk[1]["dispatch_us"], int)
            assert isinstance(chunk[2]["duration_us"], int)
            assert isinstance(chunk[4]["duration_us"], int)
            assert isinstance(chunk[6]["duration_us"], int)
            assert chunk[5]["hook"] is True and chunk[6]["hook"] is True
            assert chunk[2]["ok"] is True and chunk[2]["status"] == "ok"
            if i == 0:
                assert chunk[0]["wait_us"] is None
            else:
                assert isinstance(chunk[0]["wait_us"], int)
            assert isinstance(chunk[-1]["loop_us"], int)
            assert chunk[-1]["loop_us"] >= chunk[-1]["body_us"] >= 0
            assert isinstance(chunk[-1]["sleep_us"], int)

    run2 = Path(tmp) / "fileq" / "cell"
    (run2 / "run").mkdir(parents=True)
    for i in (1, 2):
        (run2 / "run" / f"atverb-{i}.json").write_text("{}")

    class _NoVerbAdapter:
        pass

    assert harness._watch_queue_depth(_NoVerbAdapter(), run2, False) == 2

    with _env(**dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1")):
        a, _ = _mk_adapter(Path(tmp) / "serial")
        a.sandbox.mkdir(parents=True, exist_ok=True)
        (a.sandbox / "guest.log").write_text(
            'ATVERB 1 checkpoint {"label": "c1"}\n'
            'ATVERB 2 rollback {"label": "r1"}\n')
        stop = threading.Event()
        gen = a.verb_events(stop)
        r1 = next(gen)
        assert r1["seq"] == 1 and r1["verb"] == "checkpoint"
        assert a._phase0_queue_depth == 1
        r2 = next(gen)
        assert r2["seq"] == 2 and r2["verb"] == "rollback"
        assert a._phase0_queue_depth == 0
        gen.close()
        stop.set()


def test_phase0_stderr_saving(tmp):
    root = Path(tmp)

    class _P:
        pid = 1

        def poll(self):
            return None

    with _env(**_BASE_ENV):
        a, _ = _mk_adapter(root / "off")
        a.fixture = root / "fixture"
        calls = []

        def fake_popen(argv, **kw):
            calls.append(kw)
            d = Path(argv[argv.index("--sock") + 1]).parent
            (d / "vhost.sock").touch()
            (d / "api.sock").touch()
            return _P()

        d_off = root / "off" / "ny"
        d_off.mkdir(parents=True)
        with mock.patch.object(adapters_fc.subprocess, "Popen",
                               side_effect=fake_popen):
            a._start_nydusd(d_off)
        assert calls[-1]["stderr"] == subprocess.DEVNULL
        assert not (d_off / "nydusd.stderr.log").exists()

    with _env(**dict(_BASE_ENV, AGENTVFS_PHASE0_METRICS="1")):
        a2, _ = _mk_adapter(root / "on")
        a2.fixture = root / "fixture"
        calls = []

        def fake_popen2(argv, **kw):
            calls.append(kw)
            d = Path(argv[argv.index("--sock") + 1]).parent
            (d / "vhost.sock").touch()
            (d / "api.sock").touch()
            return _P()

        d_on = root / "on" / "ny"
        d_on.mkdir(parents=True)
        with mock.patch.object(adapters_fc.subprocess, "Popen",
                               side_effect=fake_popen2):
            a2._start_nydusd(d_on)
        assert calls[-1]["stderr"] != subprocess.DEVNULL
        assert calls[-1]["stderr"].closed is True
        assert (d_on / "nydusd.stderr.log").exists()
        cp = subprocess.CompletedProcess(
            ["memsnap"], 0, json.dumps({"version": 4, "depth": 1}),
            "memstore open: 3 ms (base 1 entries, delta 0 entries)\n")
        with mock.patch.object(adapters_fc.subprocess, "run",
                               return_value=cp):
            info = a2._manifest_head_info("f" * 64)
        assert info["depth"] == 1
        a2._phase0_flush()
        mh = (root / "on" / "cell" / "run"
              / f"manifest-head-{'f' * 12}.stderr.log")
        assert "memstore open: 3 ms" in mh.read_text()
        sb = root / "on" / "sandbox"
        sb.mkdir()
        (sb / "nydusd.stderr.log").write_text("main-open\n")
        (sb / "pool-1").mkdir()
        (sb / "pool-1" / "nydusd.stderr.log").write_text("pool-open\n")
        a2.sandbox = sb
        a2._phase0_archive_nydusd_stderr()
        run_dir = root / "on" / "cell" / "run"
        assert (run_dir / "nydusd.stderr.log").read_text() == "main-open\n"
        assert (run_dir / "nydusd-pool-1.stderr.log").read_text() == "pool-open\n"

        class _DeferProc:
            returncode = 0

            def __init__(self):
                self.stdin = io.StringIO()
                self.stdout = io.StringIO("landed " + "c" * 64 + "\n")
                self.stderr = io.StringIO("memstore open: 9 ms\n")

            def wait(self, timeout=None):
                return 0

            def kill(self):
                pass

        proc = _DeferProc()
        a2.pending_mem_land = ("c2", "c" * 64, proc, 1, None)
        out = a2._land_pending_mem()
        assert out["mem_watermark"] == "landed"
        a2._phase0_flush()
        assert "memstore open: 9 ms" in (
            run_dir / "split-c2.stderr.log").read_text()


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
