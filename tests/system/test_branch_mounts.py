"""Native multi-volume test. Pass the directory containing agentvfs and agentvfs-ctl."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import uuid

windows = os.name == "nt"
build = Path(sys.argv[1]).resolve()
daemon = build / ("agentvfs.exe" if windows else "agentvfs")
ctl = build / ("agentvfs-ctl.exe" if windows else "agentvfs-ctl")


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def control(*args, fail=False):
    result = subprocess.run([ctl, "--sock", endpoint, *args], capture_output=True,
                            text=True, timeout=30)
    check((result.returncode == 1 if fail else result.returncode == 0),
          (args, result.returncode, result.stdout, result.stderr))
    return result.stdout


@contextmanager
def mounted():
    args = [daemon, "--source", src, "--mountpoint", main,
            "--branch-mount", f"alice={alice}", "--branch-mount", f"bob={bob}",
            "--pipe" if windows else "--sock", endpoint]
    p = subprocess.Popen(args, creationflags=subprocess.CREATE_NEW_PROCESS_GROUP if windows else 0)
    try:
        for _ in range(300):
            check(p.poll() is None, "daemon stopped during startup")
            if all((path / "hello.txt").is_file() for path in volumes):
                break
            time.sleep(.1)
        else:
            raise RuntimeError("mount timeout")
        yield
    finally:
        if p.poll() is None:
            try:
                p.send_signal(signal.CTRL_BREAK_EVENT if windows else signal.SIGTERM)
                p.wait(timeout=15)
            except (OSError, subprocess.TimeoutExpired):
                p.kill()
                p.wait()
                raise
        check(p.returncode == 0, ("daemon exit", p.returncode))


def write_branch(path, payload):
    for i in range(12):
        (path / "hello.txt").write_bytes(payload)
        (path / f"item{i}").write_bytes(b"identical shared object")
    check((path / "hello.txt").read_bytes() == payload, "wrong branch contents")


with tempfile.TemporaryDirectory(prefix="avfs-", dir=None if windows else "/tmp") as work:
    root = Path(work).resolve()
    src = root / "src"
    src.mkdir()
    (src / "hello.txt").write_bytes(b"original contents")
    (src / "delete.txt").write_bytes(b"remove me")
    endpoint = (r"\\.\pipe\avfs-" + uuid.uuid4().hex if windows else str(root / "ctl"))
    volumes = main, alice, bob = [root / x for x in ("main", "agent a", "agent b")]
    if not windows:
        for volume in volumes:
            volume.mkdir()
    with mounted():
        with ThreadPoolExecutor(2) as pool:
            tasks = [pool.submit(write_branch, alice, b"A"), pool.submit(write_branch, bob, b"B")]
            for task in tasks:
                task.result()
        check((main / "hello.txt").read_bytes() == b"original contents", "main changed")
        check(not (main / "item0").exists(), "leaked new file")
        control("branch", "delete", "alice", fail=True)
        control("checkpoint", "saved", "--branch", "alice")
        control("checkpoint", "saved", "--branch", "bob")
        (alice / "hello.txt").write_bytes(b"discard")
        control("rollback", "saved", "--branch", "alice")
        restored = (alice / "hello.txt").read_bytes()
        if restored != b"A":
            print("After rollback:", repr(restored), "export preview:",
                  control("export", "--branch", "alice", "--dry-run"), flush=True)
            raise AssertionError("rollback failed")
        check((bob / "hello.txt").read_bytes() == b"B", "rollback leaked")
        (alice / "delete.txt").unlink()
        (alice / "item0").rename(alice / "renamed")
        (src / "local.txt").write_bytes(b"keep")
        preview = json.loads(control("export", "--branch", "alice", "--dry-run"))
        check(preview["changed_paths"] == 14, preview)
        check((src / "hello.txt").read_bytes() == b"original contents", "dry-run wrote files")
        control("export", "--branch", "alice")
        check((src / "hello.txt").read_bytes() == b"A", "export failed")
        check((src / "local.txt").read_bytes() == b"keep", "unrelated source edit lost")
        check((src / "renamed").is_file() and not (src / "delete.txt").exists(), "rename/delete")
        check((bob / "delete.txt").is_file(), "delete leaked")
        control("export", "--branch", "bob", fail=True)
        check((src / "hello.txt").read_bytes() == b"A", "conflict overwritten")
    with mounted():
        check((alice / "hello.txt").read_bytes() == b"A", "alice restart")
        check((bob / "hello.txt").read_bytes() == b"B", "bob restart")
        check(not (alice / "delete.txt").exists(), "deleted file resurrected")
        (alice / "hello.txt").write_bytes(b"next")
        control("export", "--branch", "alice")
        check((src / "hello.txt").read_bytes() == b"next", "incremental export")
print("PASS independent branch volumes")
