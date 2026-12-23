#!/usr/bin/env python3
"""Real Firecracker + vendored nydusd COW/virtio-fs feasibility driver."""

import argparse
import array
import ctypes
import errno
import fcntl
import http.client
import json
import os
import pathlib
import select
import shutil
import signal
import socket
import struct
import subprocess
import threading
import time

CMD_REMAP = 2
CMD_WAKE = 3
EVT_MAPPED = 0x83
PAGE = 4096
ADAPTIVE_WINDOW = 65536
MEM_MIB = 512
MEM_BYTES = MEM_MIB * 1024 * 1024


def log(message):
    print(f"[cow-virtiofs {time.strftime('%H:%M:%S')}] {message}", flush=True)


class UnixHttp(http.client.HTTPConnection):
    def __init__(self, sock_path):
        super().__init__("localhost")
        self.sock_path = sock_path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(30)
        self.sock.connect(str(self.sock_path))


def fc_api(sock_path, method, path, body=None, connection=None):
    conn = connection or UnixHttp(sock_path)
    payload = None if body is None else json.dumps(body)
    headers = {"Content-Type": "application/json"} if payload else {}
    conn.request(method, path, payload, headers)
    response = conn.getresponse()
    text = response.read().decode(errors="replace")
    if connection is None:
        conn.close()
    return response.status, text


def fc_must(sock_path, method, path, body=None, connection=None):
    status, text = fc_api(sock_path, method, path, body, connection)
    if status // 100 != 2:
        raise RuntimeError(f"FC {method} {path}: HTTP {status}: {text}")


def wait_grep(path, needle, timeout=60):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if path.exists() and needle in path.read_text(errors="replace"):
            return
        time.sleep(0.05)
    raise TimeoutError(f"{needle} not found in {path}")


def wait_path(path, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if path.exists():
            return
        time.sleep(0.05)
    raise TimeoutError(f"path not ready: {path}")


def guest_value(guest, key):
    prefix = f"{key}="
    for line in guest.splitlines():
        if line.startswith(prefix):
            return line[len(prefix):].strip()
    raise RuntimeError(f"missing guest value {key}")


def write_cfg(path, store, cache, blobs, parent=None):
    agentvfs = {
        "store": str(store),
        "branch": "main",
        "entry_timeout_secs": 1.0,
        "attr_timeout_secs": 1.0,
    }
    if parent is not None:
        agentvfs["parent_store"] = str(parent)
    document = {
        "version": 2,
        "backend": {"type": "localfs", "localfs": {"dir": str(blobs)}},
        "cache": {
            "type": "blobcache",
            "compressed": False,
            "validate": False,
            "filecache": {"work_dir": str(cache)},
        },
        "rafs": {"mode": "direct", "validate": False, "enable_xattr": True},
        "agentvfs": agentvfs,
    }
    path.write_text(json.dumps(document))


def start_process(argv, env, cwd, stdout_path, stderr_path, stdin=None):
    stdout = stdout_path.open("wb")
    stderr = stderr_path.open("wb")
    return subprocess.Popen(
        argv,
        cwd=cwd,
        env=env,
        stdin=stdin if stdin is not None else subprocess.DEVNULL,
        stdout=stdout,
        stderr=stderr,
        close_fds=True,
    )


def start_nydusd(args, cfg, bootstrap, vhost, api, log_path, err_path, extra_env=None):
    env = os.environ.copy()
    if extra_env:
        env.update(extra_env)
    return start_process(
        [
            args.nydusd,
            "virtiofs",
            "--sock",
            str(vhost),
            "--rlimit-nofile",
            "0",
            "--apisock",
            str(api),
            "--log-file",
            str(log_path),
            "--config",
            str(cfg),
            "--bootstrap",
            str(bootstrap),
        ],
        env,
        api.parent,
        log_path,
        err_path,
    )


def start_fc(args, api, guest_log, fc_log, fifo, extra_env=None):
    env = os.environ.copy()
    if extra_env:
        env.update(extra_env)
    if fifo.exists():
        fifo.unlink()
    os.mkfifo(fifo)
    fd = os.open(fifo, os.O_RDWR)
    process = start_process(
        [
            args.firecracker,
            "--level",
            "Debug",
            "--log-path",
            str(fc_log),
            "--api-sock",
            str(api),
            "--id",
            f"cow-{os.getpid()}",
        ],
        env,
        api.parent,
        guest_log,
        fc_log.with_name("fc-agent.log"),
        stdin=fd,
    )
    return process, fd


def stop_process(process):
    if process is not None and process.poll() is None:
        process.kill()
    if process is not None:
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            pass


def recv_handshake(listener):
    conn, _ = listener.accept()
    data, ancillary, _, _ = conn.recvmsg(65536, socket.CMSG_SPACE(array.array("i").itemsize))
    fds = []
    for level, kind, payload in ancillary:
        if level == socket.SOL_SOCKET and kind == socket.SCM_RIGHTS:
            fds.extend(array.array("i", payload))
    if len(fds) != 1:
        raise RuntimeError("COW handshake did not carry one UFFD")
    mappings = json.loads(data.decode())
    return conn, mappings, fds[0]


def recv_message(conn):
    data = b""
    while len(data) < 17:
        chunk = conn.recv(17 - len(data))
        if not chunk:
            raise EOFError("short COW control message")
        data += chunk
    kind, a, b = struct.unpack("<BQQ", data)
    return kind, a, b


def send_message(conn, kind, offset, length, upper_fd=None):
    message = struct.pack("<BQQ", kind, offset, length)
    ancillary = []
    if upper_fd is not None:
        ancillary.append(
            (
                socket.SOL_SOCKET,
                socket.SCM_RIGHTS,
                array.array("i", [upper_fd]).tobytes(),
            )
        )
    conn.sendmsg([message], ancillary)


def maps_count(pid):
    try:
        return sum(1 for _ in pathlib.Path(f"/proc/{pid}/maps").open())
    except (FileNotFoundError, ProcessLookupError):
        return 0


def file_rss_pss(pid, needle):
    selected = False
    rss = pss = 0
    try:
        smaps = pathlib.Path(f"/proc/{pid}/smaps").open()
    except (FileNotFoundError, ProcessLookupError):
        return {"rss_kib": 0, "pss_kib": 0}
    with smaps:
        for line in smaps:
            if line and line[0] in "0123456789abcdefABCDEF" and "-" in line:
                selected = needle in line
            elif selected and line.startswith("Rss:"):
                rss += int(line.split()[1])
            elif selected and line.startswith("Pss:"):
                pss += int(line.split()[1])
    return {"rss_kib": rss, "pss_kib": pss}


def total_pss(pid):
    try:
        with pathlib.Path(f"/proc/{pid}/smaps_rollup").open() as rollup:
            for line in rollup:
                if line.startswith("Pss:"):
                    return int(line.split()[1])
    except (FileNotFoundError, ProcessLookupError):
        return 0
    return 0


class CowChild:
    def __init__(self, args, label, mode, vmstate, mem_file, parent_store, go_event):
        self.args = args
        self.label = label
        self.mode = mode
        self.vmstate = vmstate
        self.mem_file = mem_file
        self.backend_path = self.mem_file.name
        self.parent_store = parent_store
        self.go_event = go_event
        self.root = args.out / label
        self.root.mkdir(parents=True, exist_ok=True)
        self.api = self.root / "fc.sock"
        self.fence_conn = UnixHttp(self.api)
        self.guest_log = self.root / "guest.log"
        self.front_listener = None
        self.backend_listener = None
        self.front = self.backend = None
        self.front_uffd = self.backend_uffd = None
        self.front_map = self.backend_map = None
        self.upper = None
        self.upper_path = f"cow-upper-{label}"
        self.copied = {}
        self.fc = self.nydusd = None
        self.fifo = None
        self.loaded = threading.Event()
        self.done = threading.Event()
        self.error = None
        self.copy_ups = 0
        self.copy_up_pages = 0
        self.upper_pages = 0
        self.adaptive_promotions = 0
        self.adaptive_4k_copy_ups = 0
        self.adaptive_64k_copy_ups = 0
        self.chunk_fault_pages = {}
        self.startup_copy_ups = 0
        self.duplicate_faults = 0
        self.copy_up_us = []
        self.fence_count = 0
        self.fence_max_blocked_vcpus = 0
        self.fence_fc_fault_count = 0
        self.fence_backend_fault_count = 0
        self.fence_pause_us = []
        self.fence_resume_us = []
        self.fence_copy_ups = []
        self.fence_batch_us = []
        self._finished = False
        self.vm_resumed = False
        self.restore_us = None
        self.post_restore_read_us = None
        self.agent_ready_us = None
        self.early_read_faults = 0
        self.early_write_faults = 0
        self.run_started_ns = None

    def setup(self):
        self.store = self.root / "store"
        if self.store.exists():
            shutil.rmtree(self.store)
        self.cfg = self.root / "nydusd.json"
        write_cfg(self.cfg, self.store, self.root / "cache", self.args.blobs, self.parent_store)
        if self.mode == "cow":
            self.upper = os.memfd_create(self.upper_path)
            os.ftruncate(self.upper, MEM_BYTES)
            self.front_listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self.backend_listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            for listener, path in [
                (self.front_listener, self.root / "cow-fc.sock"),
                (self.backend_listener, self.root / "cow-backend.sock"),
            ]:
                if path.exists():
                    path.unlink()
                listener.bind(str(path))
                listener.listen(1)
                listener.settimeout(30)
            self.nydusd = start_nydusd(
                self.args,
                self.cfg,
                self.args.bootstrap,
                self.root / "vhost.sock",
                self.root / "nydusd-api.sock",
                self.root / "nydusd.log",
                self.root / "nydusd.err",
                {"AGENTVFS_COW_BACKEND_SOCK": str(self.root / "cow-backend.sock")},
            )
            self.fc, self.fifo = start_fc(
                self.args,
                self.api,
                self.guest_log,
                self.root / "fc.log",
                self.root / "fifo",
                {
                    "AGENTVFS_COW_AGENT_SOCK": str(self.root / "cow-fc.sock"),
                    "AGENTVFS_COW_FC_API_SOCK": str(self.api),
                    "RUST_BACKTRACE": "1",
                },
            )
        else:
            self.nydusd = start_nydusd(
                self.args,
                self.cfg,
                self.args.bootstrap,
                self.root / "vhost.sock",
                self.root / "nydusd-api.sock",
                self.root / "nydusd.log",
                self.root / "nydusd.err",
            )
            self.fc, self.fifo = start_fc(
                self.args, self.api, self.guest_log, self.root / "fc.log", self.root / "fifo"
            )
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if self.api.exists() and (self.root / "vhost.sock").exists() and (self.root / "nydusd-api.sock").exists():
                break
            if self.fc.poll() is not None:
                raise RuntimeError(f"{self.label} FC exited before load: {self.fc.returncode}")
            time.sleep(0.05)
        else:
            raise TimeoutError(f"{self.label} FC API not ready")

    def load(self):
        backend_type = "Cow" if self.mode == "cow" else "File"
        fc_must(
            self.api,
            "PUT",
            "/snapshot/load",
            {
                "snapshot_path": str(self.vmstate),
                "mem_backend": {"backend_path": self.backend_path, "backend_type": backend_type},
                "resume_vm": self.mode != "cow",
                "track_dirty_pages": True,
            },
        )

    def accept_agents(self):
        self.front, self.front_map, self.front_uffd = recv_handshake(self.front_listener)
        os.set_blocking(self.front_uffd, False)
        self.backend_listener.settimeout(0.1)
        deadline = time.monotonic() + 30
        while self.backend_uffd is None and time.monotonic() < deadline:
            readable, _, _ = select.select([self.front_uffd, self.backend_listener], [], [], 0.1)
            for ready in readable:
                if ready == self.backend_listener:
                    self.backend, self.backend_map, self.backend_uffd = recv_handshake(self.backend_listener)
                    os.set_blocking(self.backend_uffd, False)
                    break
                message = os.read(self.front_uffd, 32)
                if len(message) != 32 or message[0] != 0x12:
                    raise RuntimeError("invalid early FC UFFD event")
                address = struct.unpack("Q", message[16:24])[0]
                flags = struct.unpack("Q", message[8:16])[0]
                log(f"{self.label}: early FC fault flags={flags:#x}")
                if flags & 1 == 0:
                    self.early_read_faults += 1
                    self.resolve_read_fault("fc", address)
                else:
                    self.early_write_faults += 1
                    mapping = self.front_map[0]
                    offset = address - mapping["base_host_virt_addr"] + mapping["offset"]
                    offset -= offset % PAGE
                    self.publish_copy_up(offset, include_backend=False)
        if self.backend_uffd is None:
            raise TimeoutError("backend agent did not register")
        log(f"{self.label}: backend agent registered; replaying {len(self.copied)} upper granules")
        for offset, length in sorted(self.copied.items()):
            send_message(self.backend, CMD_REMAP, offset, length, self.upper)
            kind, mapped, mapped_length = recv_message(self.backend)
            if kind != EVT_MAPPED or mapped != offset or mapped_length != length:
                raise RuntimeError("invalid backend catch-up MAPPED response")
            send_message(self.backend, CMD_WAKE, offset, length)
        self.startup_copy_ups = self.copy_ups
        self.agent_ready_us = (time.monotonic_ns() - self.run_started_ns) // 1000
        for listener in (self.front_listener, self.backend_listener):
            listener.close()

    def pause_for_copy_up(self, blocked_vcpus):
        if not self.vm_resumed:
            return False
        started = time.monotonic_ns()
        fc_must(
            self.api,
            "PATCH",
            "/vm",
            {"state": "CowPause", "blocked_vcpus": blocked_vcpus},
            connection=self.fence_conn,
        )
        self.fence_pause_us.append((time.monotonic_ns() - started) // 1000)
        self.fence_count += 1
        self.fence_max_blocked_vcpus = max(self.fence_max_blocked_vcpus, blocked_vcpus)
        self.fence_fc_fault_count += blocked_vcpus
        return True

    def resume_after_copy_up(self):
        started = time.monotonic_ns()
        fc_must(self.api, "PATCH", "/vm", {"state": "CowResume"}, connection=self.fence_conn)
        self.fence_resume_us.append((time.monotonic_ns() - started) // 1000)

    def publish_copy_up(self, offset, include_backend=True):
        started = time.monotonic_ns()
        fault_page = offset - offset % PAGE
        for old_offset, old_length in self.copied.items():
            if old_offset <= fault_page < old_offset + old_length:
                self.duplicate_faults += 1
                return False
        if self.args.granule == "adaptive":
            chunk_offset = fault_page - fault_page % ADAPTIVE_WINDOW
            chunk_pages = self.chunk_fault_pages.setdefault(chunk_offset, set())
            chunk_pages.add(fault_page)
            if len(chunk_pages) == 1:
                offset, length = fault_page, PAGE
                self.adaptive_4k_copy_ups += 1
            else:
                offset = chunk_offset
                length = min(ADAPTIVE_WINDOW, MEM_BYTES - offset)
                self.adaptive_64k_copy_ups += 1
        else:
            offset = fault_page - fault_page % self.args.granule
            length = min(self.args.granule, MEM_BYTES - offset)
        overlaps = [
            (old_offset, old_length)
            for old_offset, old_length in self.copied.items()
            if old_offset < offset + length and offset < old_offset + old_length
        ]
        data = bytearray(os.pread(self.mem_file.fileno(), length, offset))
        if len(data) != length:
            raise RuntimeError("short lower read")
        for old_offset, old_length in overlaps:
            old_data = os.pread(self.upper, old_length, old_offset)
            if len(old_data) != old_length:
                raise RuntimeError("short upper merge read")
            relative = old_offset - offset
            data[relative:relative + old_length] = old_data
        if os.pwrite(self.upper, data, offset) != length:
            raise RuntimeError("short upper write")
        for old_offset, _ in overlaps:
            del self.copied[old_offset]
        self.copied[offset] = length
        self.copy_ups += 1
        self.copy_up_pages += length // PAGE
        self.upper_pages += length // PAGE - sum(old_length // PAGE for _, old_length in overlaps)
        if overlaps:
            self.adaptive_promotions += 1
            if self.adaptive_promotions == 1 or self.adaptive_promotions % 16 == 0:
                log(f"{self.label}: adaptive promotion {self.adaptive_promotions} at {offset:#x}")
        if self.copy_ups == 1 or self.copy_ups % 16 == 0:
            log(f"{self.label}: copy-up {self.copy_ups} at {offset:#x} len={length:#x}")
        connections = (self.front, self.backend) if include_backend else (self.front,)
        for conn in connections:
            send_message(conn, CMD_REMAP, offset, length, self.upper)
            kind, mapped, mapped_length = recv_message(conn)
            if kind != EVT_MAPPED or mapped != offset or mapped_length != length:
                raise RuntimeError("invalid MAPPED response")
        for conn in connections:
            send_message(conn, CMD_WAKE, offset, length)
        log(f"{self.label}: published offset={offset:#x} len={length:#x} include_backend={include_backend}")
        self.copy_up_us.append((time.monotonic_ns() - started) // 1000)
        return True

    def copy_up_batch(self, faults):
        started = time.monotonic_ns()
        if self.args.granule == "adaptive":
            for role, address, _ in faults:
                mapping = self.front_map[0] if role == "fc" else self.backend_map[0]
                offset = address - mapping["base_host_virt_addr"] + mapping["offset"]
                fault_page = offset - offset % PAGE
                chunk_offset = fault_page - fault_page % ADAPTIVE_WINDOW
                self.chunk_fault_pages.setdefault(chunk_offset, set()).add(fault_page)
        blocked_vcpus = min(self.args.vcpus, sum(role == "fc" for role, _, _ in faults))
        self.fence_backend_fault_count += sum(role == "backend" for role, _, _ in faults)
        before = self.copy_ups
        fenced = self.pause_for_copy_up(blocked_vcpus)
        try:
            for role, address, _ in faults:
                mapping = self.front_map[0] if role == "fc" else self.backend_map[0]
                offset = address - mapping["base_host_virt_addr"] + mapping["offset"]
                self.publish_copy_up(offset)
        finally:
            if fenced:
                self.resume_after_copy_up()
        self.fence_copy_ups.append(self.copy_ups - before)
        self.fence_batch_us.append((time.monotonic_ns() - started) // 1000)

    def drain_write_faults(self, initial):
        faults = [initial]
        for fd, role in ((self.front_uffd, "fc"), (self.backend_uffd, "backend")):
            while True:
                try:
                    message = os.read(fd, 32)
                except BlockingIOError:
                    break
                if len(message) != 32 or message[0] != 0x12:
                    raise RuntimeError("invalid UFFD event while batching")
                address = struct.unpack("Q", message[16:24])[0]
                flags = struct.unpack("Q", message[8:16])[0]
                if flags & 1:
                    mapping = self.front_map[0] if role == "fc" else self.backend_map[0]
                    offset = address - mapping["base_host_virt_addr"] + mapping["offset"]
                    offset -= offset % PAGE
                    log(f"{self.label}: batched {role} fault offset={offset:#x} flags={flags:#x}")
                    faults.append((role, address, flags))
                else:
                    self.resolve_read_fault(role, address)
        return faults

    def resolve_read_fault(self, role, address):
        uffd = self.front_uffd if role == "fc" else self.backend_uffd
        mapping = self.front_map[0] if role == "fc" else self.backend_map[0]
        offset = address - mapping["base_host_virt_addr"] + mapping["offset"]
        offset -= offset % PAGE
        data = os.pread(self.mem_file.fileno(), PAGE, offset)
        source = bytearray(data)
        source_address = ctypes.addressof((ctypes.c_char * PAGE).from_buffer(source))
        request = bytearray(struct.pack("QQQQq", address, source_address, PAGE, 2, 0))
        try:
            fcntl.ioctl(uffd, 0xC028_AA03, request, True)
        except OSError as error:
            if error.errno != errno.EEXIST:
                raise
            fcntl.ioctl(uffd, 0x8010_AA02, struct.pack("QQ", address, PAGE))

    def handle_fault(self, role, address, flags):
        mapping = self.front_map[0] if role == "fc" else self.backend_map[0]
        offset = address - mapping["base_host_virt_addr"] + mapping["offset"]
        offset -= offset % PAGE
        log(f"{self.label}: {role} fault offset={offset:#x} flags={flags:#x}")
        if flags & 1 == 0:
            self.resolve_read_fault(role, address)
            return
        self.copy_up_batch(self.drain_write_faults((role, address, flags)))

    def run(self):
        run_started = self.run_started_ns = time.monotonic_ns()
        try:
            self.setup()
            load_thread = threading.Thread(target=self.load)
            load_thread.start()
            if self.mode == "cow":
                self.accept_agents()
            load_thread.join()
            if self.mode == "cow":
                fc_must(self.api, "PATCH", "/vm", {"state": "Resumed"})
                self.vm_resumed = True
            self.restore_us = (time.monotonic_ns() - run_started) // 1000
            self.loaded.set()
            sent_go = False
            deadline = time.monotonic() + 300
            while not self.done.is_set() and time.monotonic() < deadline:
                if self.fc.poll() is not None:
                    raise RuntimeError(f"{self.label} FC exited with {self.fc.returncode}")
                if self.nydusd.poll() is not None:
                    raise RuntimeError(f"{self.label} nydusd exited with {self.nydusd.returncode}")
                if self.go_event.is_set() and not sent_go:
                    os.write(self.fifo, f"{self.label}\n".encode())
                    sent_go = True
                if self.mode == "cow":
                    readable, _, _ = select.select(
                        [self.front_uffd, self.backend_uffd], [], [], 0.05
                    )
                    for fd in readable:
                        try:
                            message = os.read(fd, 32)
                        except BlockingIOError:
                            continue
                        if len(message) != 32 or message[0] != 0x12:
                            raise RuntimeError("invalid UFFD event")
                        address = struct.unpack("Q", message[16:24])[0]
                        flags = struct.unpack("Q", message[8:16])[0]
                        role = "fc" if fd == self.front_uffd else "backend"
                        self.handle_fault(role, address, flags)
                else:
                    time.sleep(0.05)
                if self.guest_log.exists():
                    guest_text = self.guest_log.read_text(errors="replace")
                    if self.post_restore_read_us is None and "POSTRESTORE_READ" in guest_text:
                        self.post_restore_read_us = (time.monotonic_ns() - run_started) // 1000
                    if f"COW_DONE_{self.label}" in guest_text:
                        self.done.set()
            if not self.done.is_set():
                raise TimeoutError(f"{self.label} did not complete")
        except BaseException as error:
            self.error = error
            self.loaded.set()
            self.done.set()

    def metrics(self):
        result = {
            "fc": {},
            "nydusd": {},
            "copy_ups": self.copy_ups,
            "copy_up_pages": self.copy_up_pages,
            "upper_pages": self.upper_pages,
            "fence_count": self.fence_count,
            "restore_us": self.restore_us,
            "post_restore_read_us": self.post_restore_read_us,
            "agent_ready_us": self.agent_ready_us,
            "early_read_faults": self.early_read_faults,
            "early_write_faults": self.early_write_faults,
        }
        for role, process in [("fc", self.fc), ("nydusd", self.nydusd)]:
            pid = process.pid
            if self.mode == "cow":
                lower = file_rss_pss(pid, "cow-lower")
                upper = file_rss_pss(pid, self.upper_path)
            else:
                lower = file_rss_pss(pid, "guest_mem")
                upper = {"rss_kib": 0, "pss_kib": 0}
            result[role] = {
                "lower_pss_kib": lower["pss_kib"],
                "upper_pss_kib": upper["pss_kib"],
                "total_pss_kib": total_pss(pid),
                "maps": maps_count(pid),
            }
        return result

    def finish(self):
        if self._finished:
            return
        self._finished = True
        if self.fifo is not None:
            try:
                os.write(self.fifo, b"HOLD\n")
            except OSError:
                pass
        stop_process(self.fc)
        stop_process(self.nydusd)
        self.fence_conn.close()
        self.done.set()
        if self.fifo is not None:
            os.close(self.fifo)
        for fd in (self.front_uffd, self.backend_uffd, self.upper):
            if fd is not None:
                os.close(fd)
        for conn in (self.front, self.backend):
            if conn is not None:
                conn.close()


def pack_initramfs(args, label):
    source = args.fixture / "irfs"
    target = args.out / f"irfs-{label}"
    if target.exists():
        shutil.rmtree(target)
    shutil.copytree(source, target)
    (target / "etc").mkdir(exist_ok=True)
    (target / "etc" / "child_tag").write_text(label)
    if args.kernel_module and args.kernel_module.exists():
        module = target / "lib" / "modules" / "virtiofs.ko"
        subprocess.run(
            ["zstd", "-d", "-f", str(args.kernel_module), "-o", str(module)],
            check=True,
        )
        subprocess.run(
            ["sed", "-i", "s/7.0.0-44-generic/7.0.0-28-generic/g", str(module)],
            check=True,
        )
    init = r'''#!/bin/busybox sh
/bin/busybox --install -s /bin
set -x
mkdir -p /proc /sys /dev
mount -t proc none /proc
mount -t sysfs none /sys
mount -t devtmpfs none /dev
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo MOUNT_FAILED; reboot -f; exec /bin/sh; }
tag=$(cat /etc/child_tag)
if [ "$tag" = "PARENT" ]; then
  echo "PRESNAP_PAYLOAD_v1" > /mnt/vfs/presnap_marker
  sync
fi
mkdir -p /mnt/ram
mount -t tmpfs none /mnt/ram
cat /mnt/vfs/usr/lib/x86_64-linux-gnu/libcrypto.so.3 /mnt/vfs/usr/bin/bash > /mnt/ram/pattern
cp /mnt/ram/pattern /mnt/ram/pattern_peer
cp /mnt/ram/pattern /mnt/ram/expected_private
dd if=/dev/zero of=/mnt/ram/expected_private bs=4096 count=64 conv=notrunc
sync
echo "VCPU_COUNT=$(nproc)"
echo "RAM_PATTERN_SHA=$(sha256sum /mnt/ram/pattern | cut -d' ' -f1)"
echo "RAM_PEER_PATTERN_SHA=$(sha256sum /mnt/ram/pattern_peer | cut -d' ' -f1)"
echo "EXPECTED_PRIVATE_SHA=$(sha256sum /mnt/ram/expected_private | cut -d' ' -f1)"
echo "READY_FOR_SNAPSHOT"
echo "GO" > /dev/ttyS0
read -t 120 tag < /dev/ttyS0
if [ "$tag" = "PARENT" ]; then
  reboot -f
fi
echo "POSTRESTORE_READ content=$(cat /mnt/vfs/presnap_marker)"
echo "VCPU_COUNT=$(nproc)"
echo "RAM_PATTERN_SHA=$(sha256sum /mnt/ram/pattern | cut -d' ' -f1)"
echo "RAM_PEER_PATTERN_SHA=$(sha256sum /mnt/ram/pattern_peer | cut -d' ' -f1)"
echo "POSTSNAP_${tag}" > /mnt/vfs/postsnap_marker
sync
if [ "$tag" = "A" ]; then
  taskset -c 0 dd if=/dev/zero of=/mnt/ram/pattern bs=4096 count=64 conv=notrunc &
  writer0=$!
  taskset -c 1 dd if=/dev/zero of=/mnt/ram/pattern_peer bs=4096 count=64 conv=notrunc &
  writer1=$!
  wait "$writer0" && echo "VCPU_WRITER_0_DONE"
  wait "$writer1" && echo "VCPU_WRITER_1_DONE"
  echo "RAM_AFTER_PRIVATE_SHA=$(sha256sum /mnt/ram/pattern | cut -d' ' -f1)"
  echo "RAM_AFTER_PRIVATE_PEER_SHA=$(sha256sum /mnt/ram/pattern_peer | cut -d' ' -f1)"
fi
echo "POSTSNAP_MARKER=$(cat /mnt/vfs/postsnap_marker)"
echo "COW_DONE_${tag}"
read -t 120 HOLD < /dev/ttyS0
reboot -f
exec /bin/sh
'''
    (target / "init").write_text(init)
    (target / "init").chmod(0o755)
    archive = args.out / f"initramfs-{label}.cpio.gz"
    subprocess.run(
        f"cd {target} && find . | cpio -o -H newc --quiet | gzip > {archive}",
        shell=True,
        check=True,
    )
    return archive


def create_snapshot(args):
    initramfs = pack_initramfs(args, "PARENT")
    root = args.out / "parent"
    root.mkdir(exist_ok=True)
    store = root / "store"
    if store.exists():
        shutil.rmtree(store)
    cfg = root / "nydusd.json"
    write_cfg(cfg, store, root / "cache", args.blobs)
    nydusd = start_nydusd(
        args, cfg, args.bootstrap, root / "vhost.sock", root / "nydusd-api.sock",
        root / "nydusd.log", root / "nydusd.err"
    )
    fc = fifo = None
    try:
        fc, fifo = start_fc(args, root / "fc.sock", root / "guest.log", root / "fc.log", root / "fifo")
        wait_path(root / "fc.sock")
        fc_must(root / "fc.sock", "PUT", "/machine-config", {"vcpu_count": args.vcpus, "mem_size_mib": MEM_MIB})
        fc_must(
            root / "fc.sock",
            "PUT",
            "/boot-source",
            {
                "kernel_image_path": str(args.kernel),
                "initrd_path": str(initramfs),
                "boot_args": "console=ttyS0 reboot=k panic=1 pci=off virtio_mmio.device=4K@0x100000000:5",
            },
        )
        wait_path(root / "vhost.sock")
        fc_must(
            root / "fc.sock",
            "PUT",
            "/fs/agentvfs",
            {"fs_id": "agentvfs", "socket": "vhost.sock", "tag": "agentvfs"},
        )
        fc_must(root / "fc.sock", "PUT", "/actions", {"action_type": "InstanceStart"})
        wait_grep(root / "guest.log", "READY_FOR_SNAPSHOT", 120)
        fc_must(root / "fc.sock", "PATCH", "/vm", {"state": "Paused"})
        fc_must(
            root / "fc.sock",
            "PUT",
            "/snapshot/create",
            {
                "snapshot_path": str(args.out / "snap.vmstate"),
                "mem_file_path": str(args.out / "snap.mem"),
                "snapshot_type": "Full",
            },
        )
        if (args.out / "snap.mem").stat().st_size != MEM_BYTES:
            raise RuntimeError("snapshot memory size mismatch")
        return store
    finally:
        stop_process(fc)
        stop_process(nydusd)
        if fifo is not None:
            os.close(fifo)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=pathlib.Path, required=True)
    parser.add_argument("--fixture", type=pathlib.Path, default=pathlib.Path("/mnt/disk/agentstate/fc-fixture"))
    parser.add_argument("--firecracker", type=pathlib.Path, required=True)
    parser.add_argument("--nydusd", type=pathlib.Path, required=True)
    parser.add_argument("--kernel", type=pathlib.Path)
    parser.add_argument("--bootstrap", type=pathlib.Path)
    parser.add_argument("--kernel-module", type=pathlib.Path)
    parser.add_argument("--vcpus", type=int, choices=[2, 4], default=2)
    parser.add_argument("--granule", choices=["4096", "65536", "2097152", "adaptive"], default="adaptive")
    args = parser.parse_args()
    if args.granule != "adaptive":
        args.granule = int(args.granule)
    args.out.mkdir(parents=True, exist_ok=True)
    args.kernel = args.kernel or args.fixture / "vmlinuz"
    args.bootstrap = args.bootstrap or args.fixture / "p162__mem" / "boot.rafs"
    args.blobs = args.fixture / "p162__mem" / "blobs"
    log(f"creating parent snapshot in {args.out}")
    parent_store = create_snapshot(args)
    go_event = threading.Event()
    lower_fd = os.memfd_create("cow-lower")
    os.ftruncate(lower_fd, MEM_BYTES)
    with (args.out / "snap.mem").open("rb") as source, os.fdopen(lower_fd, "wb", closefd=False) as destination:
        shutil.copyfileobj(source, destination)
    lower_path = f"/proc/{os.getpid()}/fd/{lower_fd}"
    children = [
        CowChild(args, "A", "cow", args.out / "snap.vmstate", os.fdopen(lower_fd, "rb", closefd=False), parent_store, go_event),
        CowChild(args, "B", "cow", args.out / "snap.vmstate", os.fdopen(lower_fd, "rb", closefd=False), parent_store, go_event),
        CowChild(args, "control-A", "file", args.out / "snap.vmstate", (args.out / "snap.mem").open("rb"), parent_store, go_event),
        CowChild(args, "control-B", "file", args.out / "snap.vmstate", (args.out / "snap.mem").open("rb"), parent_store, go_event),
    ]
    for child in children:
        if child.mode == "cow":
            child.backend_path = lower_path
        if child.mode == "file":
            child.mem_file = child.root / "private.mem"
            shutil.copyfile(args.out / "snap.mem", child.mem_file)
            child.mem_file = child.mem_file.open("rb+")
    threads = [threading.Thread(target=child.run) for child in children]
    for thread in threads:
        thread.start()
    try:
        for child in children:
            child.loaded.wait(90)
        for child in children:
            if child.error:
                raise child.error
        clean = {child.label: child.metrics() for child in children}
        log("all four children restored; releasing guest workloads")
        go_event.set()
        for child in children:
            child.done.wait(300)
            if child.error:
                raise child.error
            if not child.done.is_set():
                raise TimeoutError(f"{child.label} did not complete within 300 seconds")
        dirty = {child.label: child.metrics() for child in children}
        for child in children:
            if child.error:
                raise child.error
    finally:
        for child in children:
            child.finish()
        for thread in threads:
            thread.join()

    cow_labels = ["A", "B"]
    control_labels = ["control-A", "control-B"]
    clean_shared = sum(clean[label][role]["lower_pss_kib"] for label in cow_labels for role in ("fc", "nydusd"))
    dirty_shared = sum(dirty[label][role][kind] for label in cow_labels for role in ("fc", "nydusd") for kind in ("lower_pss_kib", "upper_pss_kib"))
    independent = sum(dirty[label][role]["lower_pss_kib"] for label in control_labels for role in ("fc", "nydusd"))
    assert dirty_shared <= clean_shared + independent, (clean_shared, dirty_shared, independent)
    assert children[0].copy_up_pages >= 128, children[0].copy_up_pages
    assert children[0].fence_count > 0
    assert sum(children[0].fence_copy_ups) == children[0].copy_ups - children[0].startup_copy_ups
    assert len(children[0].fence_copy_ups) == children[0].fence_count
    assert len(children[0].fence_pause_us) == children[0].fence_count
    assert len(children[0].fence_resume_us) == children[0].fence_count
    result = {
        "schema": 2,
        "result": "pass",
        "vcpus": args.vcpus,
        "granule": args.granule,
        "granule_bytes": args.granule if args.granule != "adaptive" else None,
        "adaptive_window_bytes": ADAPTIVE_WINDOW if args.granule == "adaptive" else None,
        "clean": clean,
        "dirty": dirty,
        "children": {},
        "aggregate": {
            "clean_shared_pss_kib": clean_shared,
            "dirty_shared_pss_kib": dirty_shared,
            "independent_control_pss_kib": independent,
        },
    }
    parent_guest = (args.out / "parent" / "guest.log").read_text(errors="replace")
    parent_hash = guest_value(parent_guest, "RAM_PATTERN_SHA")
    parent_peer_hash = guest_value(parent_guest, "RAM_PEER_PATTERN_SHA")
    expected_private_hash = guest_value(parent_guest, "EXPECTED_PRIVATE_SHA")
    for child in children:
        guest = child.guest_log.read_text(errors="replace")
        assert "POSTRESTORE_READ content=PRESNAP_PAYLOAD_v1" in guest, child.label
        assert f"POSTSNAP_MARKER=POSTSNAP_{child.label}" in guest, child.label
        assert f"COW_DONE_{child.label}" in guest, child.label
        pack = (child.store / "data.pack").read_bytes()
        assert f"POSTSNAP_{child.label}".encode() in pack, child.label
        assert f"VCPU_COUNT={args.vcpus}" in guest, child.label
        restored_hash = guest_value(guest, "RAM_PATTERN_SHA")
        restored_peer_hash = guest_value(guest, "RAM_PEER_PATTERN_SHA")
        assert restored_hash == parent_hash, child.label
        assert restored_peer_hash == parent_peer_hash, child.label
        if child.label == "A":
            after_hash = guest_value(guest, "RAM_AFTER_PRIVATE_SHA")
            after_peer_hash = guest_value(guest, "RAM_AFTER_PRIVATE_PEER_SHA")
            assert after_hash == expected_private_hash, child.label
            assert after_peer_hash == expected_private_hash, child.label
            assert "VCPU_WRITER_0_DONE" in guest and "VCPU_WRITER_1_DONE" in guest
            assert b"POSTSNAP_B" not in pack
        if child.label == "B":
            assert b"POSTSNAP_A" not in pack
        fc_log = guest + (child.root / "fc.log").read_text(errors="replace")
        fc_pause_requests = fc_log.count('\\"state\\": \\"CowPause\\"')
        fc_resume_requests = fc_log.count('\\"state\\": \\"CowResume\\"')
        if child.mode == "cow":
            assert fc_pause_requests == child.fence_count, (child.label, fc_pause_requests, child.fence_count)
            assert fc_resume_requests == child.fence_count
        result["children"][child.label] = {
            "copy_ups": child.copy_ups,
            "copy_up_pages": child.copy_up_pages,
            "upper_pages": child.upper_pages,
            "adaptive_promotions": child.adaptive_promotions,
            "adaptive_4k_copy_ups": child.adaptive_4k_copy_ups,
            "adaptive_64k_copy_ups": child.adaptive_64k_copy_ups,
            "adaptive_hot_chunks": sum(len(pages) > 1 for pages in child.chunk_fault_pages.values()),
            "startup_copy_ups": child.startup_copy_ups,
            "duplicate_faults": child.duplicate_faults,
            "copy_up_us": child.copy_up_us,
            "fence_count": child.fence_count,
            "fence_max_blocked_vcpus": child.fence_max_blocked_vcpus,
            "fence_fc_fault_count": child.fence_fc_fault_count,
            "fence_backend_fault_count": child.fence_backend_fault_count,
            "fence_vcpu_count": args.vcpus if child.mode == "cow" else 0,
            "fence_pause_us": child.fence_pause_us,
            "fence_resume_us": child.fence_resume_us,
            "fence_copy_ups": child.fence_copy_ups,
            "fence_batch_us": child.fence_batch_us,
            "fc_pause_requests": fc_pause_requests,
            "fc_resume_requests": fc_resume_requests,
            "multi_vcpu_writes_completed": child.label == "A",
            "virtiofs_read": True,
            "virtiofs_private_write": True,
            "ram_hash_preserved": restored_hash == parent_hash,
            "peer_ram_hash_preserved": restored_peer_hash == parent_peer_hash,
            "private_ram_written": child.label == "A" and after_hash != parent_hash,
            "private_peer_ram_written": child.label == "A" and after_peer_hash != parent_peer_hash,
            "private_ram_expected": child.label == "A" and after_hash == expected_private_hash,
            "private_peer_ram_expected": child.label == "A" and after_peer_hash == expected_private_hash,
        }
    (args.out / "result.json").write_text(json.dumps(result, indent=2) + "\n")
    log(f"PASS: {args.out / 'result.json'}")


if __name__ == "__main__":
    main()
