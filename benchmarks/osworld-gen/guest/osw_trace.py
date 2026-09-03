#!/usr/bin/env python3
"""osw_trace: in-guest FS/exec tracer for OSWorld trajectory generation.

Stdlib-only (python3, no pip). Must run as root inside the OSWorld guest.

Captures into /var/log/oswtrace/:
  - file reads    fanotify FAN_ACCESS (actual read() calls), aggregated
  - file modifies fanotify FAN_MODIFY, aggregated (feeds stats)
  - file writes   fanotify FAN_CLOSE_WRITE -> shadow snapshot of the content
  - execs         auditd execve rules when auditctl exists, plus a bash
                  PROMPT_COMMAND hook (installed by install.sh) covering
                  interactive shells, which is where OSWorld agents type
                  most of their shell commands

Events append to /var/log/oswtrace/events.jsonl, one JSON object per line:
  {"ts": float, "kind": "read",  "pid": int, "comm": str, "path": str, "count": int}
  {"ts": float, "kind": "modify","pid": int, "comm": str, "path": str, "count": int}
  {"ts": float, "kind": "write", "pid": int, "comm": str, "path": str,
   "size": int, "sha256": str, "shadow": "<pathkey>/<seq>"}   # shadow optional
  {"ts": float, "kind": "exec",  "pid": int, "comm": str, "argv": [...]}       # auditd
  {"ts": float, "kind": "exec",  "pid": int, "comm": "bash",
   "command_b64": str, "cwd_b64": str}                                          # bash hook
  {"ts": float, "kind": "mark",  "label": str}                                  # phase marks

Shadow store: /var/log/oswtrace/shadow/<pathkey>/<seq> holds the raw bytes of
version <seq> of the file whose path hashes to <pathkey>. The host converter
turns consecutive versions into write/edit steps.

Usage:
  osw_trace.py run [--include PATH]... [--exclude PATH]...
                   [--shadow-max-bytes N] [--flush-interval S]
  osw_trace.py mark LABEL
  osw_trace.py status
"""
import ctypes
import ctypes.util
import hashlib
import json
import os
import select
import shutil
import signal
import stat
import struct
import subprocess
import sys
import threading
import time

TRACE_DIR = os.environ.get("OSW_TRACE_DIR", "/var/log/oswtrace")
EVENTS = os.path.join(TRACE_DIR, "events.jsonl")
SHADOW = os.path.join(TRACE_DIR, "shadow")
ENV_FILE = "/etc/osw-trace.env"

# fanotify constants (linux/fanotify.h)
FAN_ACCESS = 0x00000001
FAN_MODIFY = 0x00000002
FAN_CLOSE_WRITE = 0x00000008
FAN_ONDIR = 0x40000000
FAN_MARK_ADD = 0x00000001
FAN_MARK_MOUNT = 0x00000010
FAN_MARK_IGNORE = 0x00000200
FAN_MARK_IGNORED_MASK = 0x00000020
FAN_CLOEXEC = 0x00000008
AT_FDCWD = -100
O_RDONLY = 0
O_LARGEFILE = 0o100000
O_CLOEXEC = 0o2000000

META = struct.Struct("=IBBHQii")  # fanotify_event_metadata
EVENT_MASK = FAN_ACCESS | FAN_MODIFY | FAN_CLOSE_WRITE

DEFAULT_INCLUDE = ["/home/user", "/root"]
DEFAULT_EXCLUDE = [
    "/home/user/.cache",
    "/home/user/.config/google-chrome",
    "/home/user/.config/chromium",
    "/home/user/.mozilla",
    "/home/user/.local/share/Trash",
    "/var/log/oswtrace",
]
DEFAULT_SHADOW_MAX = 16 * 1024 * 1024
DEFAULT_SHADOW_BUDGET = 2 * 1024 * 1024 * 1024  # total shadow bytes
# subtree ignores: no events at all for these (kernel-side)
KERNEL_IGNORE = ["/proc", "/sys", "/dev", "/run", "/var/log/oswtrace"]

AUDIT_KEY = "osw_exec"

_running = True
_lock = threading.Lock()
_agg = {}  # (kind, pid, comm, path) -> [count, first_ts]
_path_seq = {}  # path -> last shadow seq
_shadow_bytes = 0  # total bytes in the shadow store
_pressure = 0  # consecutive full-buffer reads; drop read events when high


def log(msg):
    print(f"[osw_trace {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def now():
    return time.time()


def append_event(ev):
    line = json.dumps(ev, ensure_ascii=False)
    with _lock:
        with open(EVENTS, "a") as f:
            f.write(line + "\n")


def flush_agg():
    with _lock:
        if not _agg:
            return
        items = list(_agg.items())
        _agg.clear()
        with open(EVENTS, "a") as f:
            for (kind, pid, comm, path), (count, first_ts) in items:
                f.write(json.dumps({
                    "ts": first_ts, "kind": kind, "pid": pid, "comm": comm,
                    "path": path, "count": count,
                }, ensure_ascii=False) + "\n")


def aggregate(kind, pid, comm, path):
    with _lock:
        key = (kind, pid, comm, path)
        if key in _agg:
            _agg[key][0] += 1
        else:
            _agg[key] = [1, now()]


def excluded(path, excludes):
    for p in excludes:
        if path == p or path.startswith(p.rstrip("/") + "/"):
            return True
    return False


def shadow_write(fd, pid, comm, path, shadow_max, shadow_budget):
    """Snapshot the just-closed file's content from the event fd."""
    global _shadow_bytes
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            return
        size = st.st_size
        ev = {"ts": now(), "kind": "write", "pid": pid, "comm": comm,
              "path": path, "size": size}
        if size <= shadow_max and _shadow_bytes + size <= shadow_budget:
            key = hashlib.sha1(path.encode()).hexdigest()[:16]
            seq = _path_seq.get(path, 0) + 1
            _path_seq[path] = seq
            d = os.path.join(SHADOW, key)
            os.makedirs(d, exist_ok=True)
            dst = os.path.join(d, str(seq))
            h = hashlib.sha256()
            os.lseek(fd, 0, os.SEEK_SET)
            with open(dst, "wb") as out:
                remaining = size
                while remaining > 0:
                    chunk = os.read(fd, min(1 << 20, remaining))
                    if not chunk:
                        break
                    remaining -= len(chunk)
                    h.update(chunk)
                    out.write(chunk)
            _shadow_bytes += size
            ev["shadow"] = f"{key}/{seq}"
            ev["sha256"] = h.hexdigest()
        append_event(ev)
    except OSError:
        return


def read_comm(pid):
    try:
        with open(f"/proc/{pid}/comm") as f:
            return f.read().strip()
    except OSError:
        return "?"


def fanotify_loop(includes, excludes, shadow_max, flush_interval, record_reads=True,
                  shadow_budget=DEFAULT_SHADOW_BUDGET):
    global _pressure
    libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
    fa_fd = libc.fanotify_init(FAN_CLOEXEC, O_RDONLY | O_LARGEFILE | O_CLOEXEC)
    if fa_fd < 0:
        err = ctypes.get_errno()
        raise SystemExit(f"fanotify_init failed: errno {err} "
                         f"(need root / CONFIG_FANOTIFY)")
    flags = FAN_MARK_ADD | FAN_MARK_MOUNT
    if libc.fanotify_mark(fa_fd, flags, EVENT_MASK, AT_FDCWD, b"/") != 0:
        err = ctypes.get_errno()
        raise SystemExit(f"fanotify_mark / failed: errno {err}")
    for path in KERNEL_IGNORE:
        if os.path.isdir(path):
            libc.fanotify_mark(fa_fd, FAN_MARK_ADD | FAN_MARK_IGNORED_MASK,
                               EVENT_MASK, AT_FDCWD, path.encode())
    log(f"fanotify watching / (include={includes})")
    buf = 65536
    last_flush = now()
    while _running:
        r, _, _ = select.select([fa_fd], [], [], flush_interval)
        if r:
            try:
                data = os.read(fa_fd, buf)
            except OSError:
                data = b""
            # pressure guard: a repeatedly full buffer means events are
            # arriving faster than we can process (package installs); shed
            # read events and keep only write shadowing until it quiets
            if len(data) >= buf:
                _pressure += 1
            elif len(data) < buf // 2:
                _pressure = 0
            shed_reads = _pressure >= 3
            off = 0
            while off + META.size <= len(data):
                event_len, _vers, _res, _mlen, mask, fd, pid = META.unpack_from(data, off)
                if event_len < META.size:
                    break
                if fd >= 0:
                    try:
                        path = os.readlink(f"/proc/self/fd/{fd}")
                    except OSError:
                        path = ""
                    if path and not (mask & FAN_ONDIR):
                        if mask & FAN_CLOSE_WRITE:
                            if not excluded(path, excludes) and any(
                                    path == inc or path.startswith(inc.rstrip("/") + "/")
                                    for inc in includes):
                                shadow_write(fd, pid, read_comm(pid), path,
                                             shadow_max, shadow_budget)
                        elif mask & (FAN_ACCESS | FAN_MODIFY):
                            if not excluded(path, excludes):
                                if mask & FAN_ACCESS:
                                    if record_reads and not shed_reads:
                                        aggregate("read", pid, read_comm(pid), path)
                                else:
                                    aggregate("modify", pid, read_comm(pid), path)
                    os.close(fd)
                off += event_len
        if now() - last_flush >= flush_interval:
            flush_agg()
            last_flush = now()
    flush_agg()
    os.close(fa_fd)


# ---- exec capture via auditd ----

def audit_available():
    return shutil.which("auditctl") is not None and os.path.exists("/var/log/audit")


def audit_add_rules():
    for arch in ("b64", "b32"):
        subprocess.run(["auditctl", "-a", "always,exit", "-F", f"arch={arch}",
                        "-S", "execve", "-S", "execveat", "-k", AUDIT_KEY],
                       check=False, capture_output=True)


def audit_del_rules():
    for arch in ("b64", "b32"):
        subprocess.run(["auditctl", "-d", "always,exit", "-F", f"arch={arch}",
                        "-S", "execve", "-S", "execveat", "-k", AUDIT_KEY],
                       check=False, capture_output=True)


def _audit_decode(tok):
    if tok.startswith('"'):
        return tok.strip('"')
    try:
        return bytes.fromhex(tok).decode("utf-8", "replace")
    except ValueError:
        return tok


def audit_parser_loop():
    """Tail /var/log/audit/audit.log, join SYSCALL+EXECVE by serial, emit exec."""
    path = "/var/log/audit/audit.log"
    while _running and not os.path.exists(path):
        time.sleep(1)
    try:
        f = open(path, "r")
    except OSError:
        return
    f.seek(0, os.SEEK_END)
    pending = {}  # serial -> {"pid":..,"comm":..,"exe":..,"ts":..}
    while _running:
        line = f.readline()
        if not line:
            time.sleep(0.2)
            continue
        if "msg=audit(" not in line:
            continue
        try:
            serial = line.split(":", 1)[1].split(")", 1)[0]
            ts = float(line.split("msg=audit(", 1)[1].split(":", 1)[0])
        except (IndexError, ValueError):
            continue
        if line.startswith("type=SYSCALL") and f'key="{AUDIT_KEY}"' in line:
            rec = {"ts": ts}
            for tok in line.split():
                if tok.startswith("pid="):
                    rec["pid"] = int(tok[4:])
                elif tok.startswith("comm="):
                    rec["comm"] = _audit_decode(tok[5:])
                elif tok.startswith("exe="):
                    rec["exe"] = _audit_decode(tok[4:])
            pending[serial] = rec
        elif line.startswith("type=EXECVE") and serial in pending:
            argv = {}
            for tok in line.split():
                if tok.startswith("a") and "=" in tok:
                    k, _, v = tok.partition("=")
                    if k[1:].isdigit():
                        argv[int(k[1:])] = _audit_decode(v)
            rec = pending.pop(serial)
            rec.update({"kind": "exec", "source": "audit",
                        "argv": [argv[i] for i in sorted(argv)]})
            append_event(rec)
        if len(pending) > 10000:
            pending.clear()


def cmd_run(argv):
    includes = list(DEFAULT_INCLUDE)
    excludes = list(DEFAULT_EXCLUDE)
    shadow_max = DEFAULT_SHADOW_MAX
    shadow_budget = DEFAULT_SHADOW_BUDGET
    flush_interval = 1.0
    record_reads = True
    i = 0
    while i < len(argv):
        if argv[i] == "--include":
            includes.append(argv[i + 1]); i += 2
        elif argv[i] == "--exclude":
            excludes.append(argv[i + 1]); i += 2
        elif argv[i] == "--shadow-max-bytes":
            shadow_max = int(argv[i + 1]); i += 2
        elif argv[i] == "--shadow-budget-bytes":
            shadow_budget = int(argv[i + 1]); i += 2
        elif argv[i] == "--flush-interval":
            flush_interval = float(argv[i + 1]); i += 2
        elif argv[i] == "--no-reads":
            record_reads = False; i += 1
        else:
            raise SystemExit(f"unknown arg: {argv[i]}")
    os.makedirs(SHADOW, exist_ok=True)
    # keep the events file appendable by the desktop user (bash hook, mark)
    try:
        open(EVENTS, "a").close()
        os.chmod(EVENTS, 0o666)
        os.chmod(TRACE_DIR, 0o777)
        os.chmod(SHADOW, 0o777)
    except OSError:
        pass
    try:
        with open("/run/osw-trace.pid", "w") as f:
            f.write(str(os.getpid()))
    except OSError:
        pass

    def stop(_sig, _frm):
        global _running
        _running = False
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)

    use_audit = audit_available()
    if use_audit:
        audit_add_rules()
        t = threading.Thread(target=audit_parser_loop, daemon=True)
        t.start()
        log("exec capture: auditd")
    else:
        log("exec capture: bash hook only (no auditd)")
    try:
        fanotify_loop(includes, excludes, shadow_max, flush_interval,
                      record_reads, shadow_budget)
    finally:
        if use_audit:
            audit_del_rules()


def cmd_mark(label):
    os.makedirs(TRACE_DIR, exist_ok=True)
    append_event({"ts": now(), "kind": "mark", "label": label})


def cmd_status():
    n = 0
    if os.path.exists(EVENTS):
        with open(EVENTS) as f:
            n = sum(1 for _ in f)
    print(json.dumps({"events": n, "trace_dir": TRACE_DIR,
                      "running": os.path.exists("/run/osw-trace.pid")}))


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        return 2
    cmd = sys.argv[1]
    if cmd == "run":
        cmd_run(sys.argv[2:])
    elif cmd == "mark":
        cmd_mark(sys.argv[2] if len(sys.argv) > 2 else "mark")
    elif cmd == "status":
        cmd_status()
    else:
        print(__doc__)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
