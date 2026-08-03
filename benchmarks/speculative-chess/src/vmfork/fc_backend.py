"""Firecracker fork composition layer for speculative-chess (Phase 10, step 3).

:class:`FCForkBackend` composes the landed gate-9c/9d/9e machinery into the
fork primitive the benchmark consumes (spec design item 1: a thin
composition layer over the memsnap CLI + the Firecracker API socket,
single host, local lazy restore — the 9d path, not 9e cross-host fetch):

- ``start_parent()`` — fresh pack store + vendored nydusd (``virtiofs``
  frontend on a vhost-user sock) + Firecracker (kernel+initrd from the
  phase-10 fixture, ``PUT /fs/agentvfs`` virtio-fs device, ``PUT /vsock``),
  booted until the guest agent answers a vsock ping.
- ``snapshot()`` — quiesce (agent ``flush`` over vsock, then the client is
  closed) → ``PATCH /vm Paused`` → ``PUT /snapshot/create`` Full →
  ``memsnap split --firecracker`` → ``PATCH /vm Resumed`` + reconnect.
  The fs half checkpoints itself: the daemon's vhost-user
  SET_DEVICE_STATE_FD save does flush_all_dirty + commit
  (service/src/fs_service.rs agentvfs_device_state_save), so the
  snapshot's device-state blob names the boundary root R0 that forked
  children install through the matching load.
- ``fork(child_ids)`` — per child: ``memsnap serve --firecracker`` on the
  parent store + a layered child nydusd (``parent_store`` =
  parent store, ``AGENTVFS_MEMSERVE_SOCK`` = the serve's backend sock —
  without it gate 9d's D4 showed total fs-device death on restore) + a
  fresh Firecracker (own api/vsock uds paths) + ``PUT /snapshot/load``
  (Uffd mem backend, ``vsock_override`` with the child's own uds_path),
  waited to vsock-responsive. Returns :class:`ChildHandle` objects.
- ``discard(child)`` — kill the child's FC + nydusd + serve (SIGTERM,
  bounded wait, SIGKILL), remove its store/cache/instance dirs (the
  loser-cleanup shape).
- ``stop_all()`` — discard every child, then stop the parent (its nydusd
  gets SIGTERM so the shutdown checkpoint lands) — leak-free; the gate
  asserts :meth:`stray_processes` is empty afterwards.

M3 merge channel (the 2026-08-02 spike's verdict: no cross-store merge
verb exists, layering is exactly one level, quiesce before any ref move).
The preferred shape — VM0's daemon serving BOTH the vhost-user sock (for
Firecracker) and a host-side FUSE mount (for orchestrator file ops) — is
NOT supported by nydusd, evidence:

- ``nydusd virtiofs --sock X --mountpoint Y`` → clap: "unexpected argument
  '--mountpoint'"; ``nydusd fuse --mountpoint Y --sock X`` → "unexpected
  argument '--sock'". One daemon = exactly one fs frontend:
  ``prepare_commandline_options`` sets ``args_conflicts_with_subcommands``
  and main dispatches exactly one of fuse/virtiofs
  (src/vendor/nydus/nydusd/src/main.rs:296,1009-1046); the ``singleton``
  multi-service mode has its FUSE support commented out as a TODO
  (main.rs:204-214).
- The HTTP API's Mount route attaches a *backend* at a virtual mountpoint
  inside the existing frontend (api_server_glue.rs do_mount →
  FsBackendMountCmd), not a second frontend.
- Two daemons over one store would violate the pack store's single-writer
  rule (the spike's M2 needed every daemon down).

So the file-apply goes through the guest's own virtio-fs frontend, driven
over vsock (``read_file``/``write_file`` on guest/agent.py): pull the
winner child's contract files from the winner, write them into the
parent's live mount, then ``POST /api/v2/agentvfs/checkpoint`` on the
parent's apisock → new head R1. Semantically the spike's M3 (diff-driven
cp into the live parent tree + checkpoint) with the guest as the apply
frontend instead of a host FUSE mount.

Stdlib-only (mirroring vsock_client.py's constraint): the Firecracker and
nydusd control planes are plain HTTP/1.1 over AF_UNIX sockets.
"""

from __future__ import annotations

import http.client
import json
import os
import shutil
import socket
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path

from src.vmfork.vsock_client import (AgentError, TransportError, VsockClient,
                                     DEFAULT_PORT)

FC_SNAPSHOT_TYPE_FULL = "Full"
_MEM_BACKEND_UFFD = "Uffd"


class BackendError(RuntimeError):
    """Composition-layer failure: daemon/VMM/API/CLI misbehavior."""


# --- HTTP/1.1 over AF_UNIX -------------------------------------------------------


class _UnixHTTPConnection(http.client.HTTPConnection):
    """http.client shim: HTTP/1.1 over an AF_UNIX socket (FC + nydusd APIs)."""

    def __init__(self, sock_path: Path, timeout: float = 60.0):
        super().__init__("localhost", timeout=timeout)
        self._sock_path = str(sock_path)

    def connect(self) -> None:
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self._sock_path)


def http_call(sock_path: Path, method: str, path: str, body: str | None = None,
              timeout: float = 60.0) -> tuple[int, str]:
    """One request; returns (status, body). Never raises on HTTP errors."""
    conn = _UnixHTTPConnection(sock_path, timeout=timeout)
    try:
        headers = {"Content-Type": "application/json"} if body is not None else {}
        conn.request(method, path, body=body, headers=headers)
        response = conn.getresponse()
        data = response.read()
        return response.status, data.decode("utf-8", "replace")
    except OSError as exc:
        raise BackendError(f"{method} {path} on {sock_path}: {exc}") from exc
    finally:
        conn.close()


def http_must(sock_path: Path, method: str, path: str,
              body: str | None = None, timeout: float = 60.0) -> str:
    """http_call + raise BackendError on non-2xx (the gates' fc_must)."""
    status, text = http_call(sock_path, method, path, body, timeout=timeout)
    if not 200 <= status < 300:
        raise BackendError(
            f"{method} {path} on {sock_path} -> HTTP {status}: {text}")
    return text


# --- handles ----------------------------------------------------------------------


@dataclass
class SnapshotInfo:
    """The parent boundary a fork restores from (Full snapshot + CAS image)."""

    vmstate_path: Path
    mem_path: Path
    manifest: str          # memsnap split output: the memory CAS image hash
    fs_root: str           # R0: the fs boundary root the device-state save committed


@dataclass
class ChildHandle:
    """One forked child microVM and the processes that keep it alive."""

    child_id: str
    fc: subprocess.Popen
    nydusd: subprocess.Popen
    serve: subprocess.Popen
    client: VsockClient
    inst_dir: Path
    store_dir: Path
    cache_dir: Path
    api_sock: Path
    vsock_uds: Path
    load_http: int
    fork_ms: float         # FC process start -> guest agent answers ping


# --- the backend --------------------------------------------------------------------


class FCForkBackend:
    """Owns one parent microVM plus its forked children; see module docstring."""

    def __init__(self, work_dir: str | Path, *, repo_root: str | Path,
                 p0: str | Path = "/tmp/p0", p10: str | Path = "/tmp/p10",
                 guest_cid: int = 3, mem_mib: int = 512, vcpu_count: int = 1,
                 agent_port: int = DEFAULT_PORT,
                 boot_timeout_s: float = 180.0,
                 restore_timeout_s: float = 90.0,
                 echo=print):
        self.work_dir = Path(work_dir)
        self.repo_root = Path(repo_root)
        self.p0 = Path(p0)
        self.p10 = Path(p10)
        self.guest_cid = guest_cid
        self.mem_mib = mem_mib
        self.vcpu_count = vcpu_count
        self.agent_port = agent_port
        self.boot_timeout_s = boot_timeout_s
        self.restore_timeout_s = restore_timeout_s
        self.echo = echo

        self.nydusd_bin = self.repo_root / "target/debug/nydusd"
        self.memsnap_bin = self.repo_root / "target/debug/memsnap"
        self.store_dump_bin = self.repo_root / "target/debug/store_dump"
        self.firecracker_bin = (self.repo_root
                                / "thirdparty/firecracker/build/cargo_target"
                                / "debug/firecracker")

        self.timings: dict[str, float] = {}
        self.children: dict[str, ChildHandle] = {}
        self._parent_fc: subprocess.Popen | None = None
        self._parent_nydusd: subprocess.Popen | None = None
        self._client: VsockClient | None = None
        self._snapshot: SnapshotInfo | None = None
        self._parent_inst = self.work_dir / "inst" / "parent"
        self.parent_store = self.work_dir / "store-parent"
        self._parent_api_sock = self.work_dir / "api-parent.sock"

    # --- small helpers -------------------------------------------------------------

    def _log(self, msg: str) -> None:
        self.echo(f"[fc_backend] {msg}")

    def _spawn(self, argv: list[str], *, stdout, stderr, cwd: Path | None = None,
               env_extra: dict | None = None) -> subprocess.Popen:
        env = dict(os.environ)
        env.update(env_extra or {})
        kwargs: dict = {"stdin": subprocess.DEVNULL, "env": env}
        if cwd is not None:
            kwargs["cwd"] = str(cwd)
        # The child holds its own dup of the log fds; ours can close at once.
        with open(stdout, "ab") as out_fh, open(stderr, "ab") as err_fh:
            proc = subprocess.Popen(argv, stdout=out_fh, stderr=err_fh, **kwargs)
        return proc

    def _wait_sockets(self, proc: subprocess.Popen, paths: list[Path],
                      what: str, log_hint: Path) -> None:
        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            if all(p.exists() for p in paths):
                return
            if proc.poll() is not None:
                raise BackendError(
                    f"{what} exited rc={proc.returncode} before creating "
                    f"{paths}; see {log_hint}")
            time.sleep(0.05)
        raise BackendError(f"{what} never created {paths}; see {log_hint}")

    @staticmethod
    def _reap(proc: subprocess.Popen | None, term_wait_s: float = 3.0) -> None:
        """SIGTERM, bounded wait, SIGKILL (the gates' kill_pid idiom)."""
        if proc is None or proc.poll() is not None:
            return
        proc.terminate()
        try:
            proc.wait(timeout=term_wait_s)
            return
        except subprocess.TimeoutExpired:
            pass
        proc.kill()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            raise BackendError(f"pid {proc.pid} survived SIGKILL")

    def _run(self, argv: list[str]) -> str:
        result = subprocess.run(argv, capture_output=True, text=True)
        if result.returncode != 0:
            raise BackendError(
                f"{argv[0]} failed rc={result.returncode}: "
                f"{result.stdout.strip()} {result.stderr.strip()}")
        return result.stdout.strip()

    def _write_cfg(self, dest: Path, store: Path, cache: Path,
                   parent_store: Path | None = None) -> None:
        """AgentVfs nydusd config (the gates' write_cfg shape)."""
        cfg = {
            "version": 2,
            "backend": {"type": "localfs",
                        "localfs": {"dir": str(self.p0 / "blobs")}},
            "cache": {"type": "blobcache", "compressed": False,
                      "validate": False,
                      "filecache": {"work_dir": str(cache)}},
            "rafs": {"mode": "direct", "validate": False,
                     "enable_xattr": True},
            "agentvfs": {"store": str(store), "branch": "main",
                         "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0},
        }
        if parent_store is not None:
            cfg["agentvfs"]["parent_store"] = str(parent_store)
        dest.write_text(json.dumps(cfg, indent=2) + "\n")

    # --- daemon / VMM starters (mirroring the gates' start_nydusd/start_fc/start_serve)

    def _start_nydusd(self, cfg: Path, vhost_sock: Path, api_sock: Path,
                      log: Path, err: Path,
                      memserve_sock: Path | None = None) -> subprocess.Popen:
        vhost_sock.unlink(missing_ok=True)
        api_sock.unlink(missing_ok=True)
        argv = [str(self.nydusd_bin), "virtiofs", "--sock", str(vhost_sock),
                "--rlimit-nofile", "0", "--apisock", str(api_sock),
                "--log-file", str(log), "--config", str(cfg),
                "--bootstrap", str(self.p0 / "boot.rafs")]
        env_extra = ({"AGENTVFS_MEMSERVE_SOCK": str(memserve_sock)}
                     if memserve_sock else None)
        proc = self._spawn(argv, stdout=os.devnull, stderr=err,
                           env_extra=env_extra)
        self._wait_sockets(proc, [vhost_sock, api_sock], "nydusd", err)
        return proc

    def _start_fc(self, api_sock: Path, guest_log: Path, fc_log: Path,
                  cwd: Path) -> subprocess.Popen:
        api_sock.unlink(missing_ok=True)
        proc = self._spawn([str(self.firecracker_bin), "--api-sock",
                            str(api_sock), "--id", f"p10-{os.getpid()}"],
                           stdout=guest_log, stderr=fc_log, cwd=cwd)
        self._wait_sockets(proc, [api_sock], "firecracker", fc_log)
        return proc

    def _start_serve(self, manifest: str, store: Path, sock: Path,
                     backend_sock: Path, log: Path) -> subprocess.Popen:
        sock.unlink(missing_ok=True)
        backend_sock.unlink(missing_ok=True)
        proc = self._spawn([str(self.memsnap_bin), "serve", "--firecracker",
                            "--manifest", manifest, "--store", str(store),
                            "--sock", str(sock),
                            "--backend-sock", str(backend_sock)],
                           stdout=log, stderr=log)
        self._wait_sockets(proc, [sock, backend_sock], "memsnap serve", log)
        return proc

    # --- environment / fixtures -------------------------------------------------------

    def _preflight(self) -> None:
        for binary in (self.nydusd_bin, self.memsnap_bin,
                       self.store_dump_bin, self.firecracker_bin):
            if not os.access(binary, os.X_OK):
                raise BackendError(f"missing executable {binary}")
        for fixture in (self.p0 / "boot.rafs", self.p10 / "vmlinuz",
                        self.p10 / "initramfs-specchess.cpio.gz",
                        self.p10 / "boot-source.json"):
            if not fixture.exists():
                raise BackendError(
                    f"missing fixture {fixture} (build it: "
                    f"benchmarks/speculative-chess/guest/build-rootfs.sh)")
        if not os.listdir(self.p0 / "blobs"):
            raise BackendError(f"{self.p0}/blobs is empty")
        for dev, hint in (("/dev/kvm", "is KVM available to this user?"),
                          ("/dev/userfaultfd",
                           "run: sudo chmod 0666 /dev/userfaultfd")):
            if not (os.access(dev, os.R_OK) and os.access(dev, os.W_OK)):
                raise BackendError(f"{dev} not accessible; {hint}")

    # --- parent ------------------------------------------------------------------------

    def start_parent(self) -> None:
        """Fresh parent: store + nydusd + FC, booted to agent-responsive."""
        self._preflight()
        started = time.monotonic()
        inst = self._parent_inst
        inst.mkdir(parents=True, exist_ok=True)
        cfg = self.work_dir / "nydusd-parent.json"
        self._write_cfg(cfg, self.parent_store,
                        self.work_dir / "cache-parent")
        self._parent_nydusd = self._start_nydusd(
            cfg, inst / "vhost.sock", self._parent_api_sock,
            self.work_dir / "nydusd-parent.log",
            self.work_dir / "nydusd-parent.err")
        api_sock = inst / "fc-api.sock"
        self._parent_fc = self._start_fc(
            api_sock, self.work_dir / "guest-parent.log",
            self.work_dir / "fc-parent.log", cwd=inst)
        http_must(api_sock, "PUT", "/machine-config",
                  json.dumps({"vcpu_count": self.vcpu_count,
                              "mem_size_mib": self.mem_mib}))
        http_must(api_sock, "PUT", "/boot-source",
                  (self.p10 / "boot-source.json").read_text())
        # RELATIVE socket name, resolved by the VMM against its own cwd —
        # gate 9c's fork mechanism. The snapshot records this name verbatim
        # (fs persist.rs: socket_path) and every restored child resolves it
        # against ITS OWN cwd (its nydusd's fresh vhost.sock). An absolute
        # parent path fails the restore with ENOENT: the rust-vmm vhost
        # Listener unlinks the socket file when it is dropped after the
        # parent's frontend connects (vhost-0.17 connection.rs: Drop for
        # Listener), so the recorded absolute path is long gone by the time
        # a child restores.
        http_must(api_sock, "PUT", "/fs/agentvfs",
                  json.dumps({"fs_id": "agentvfs",
                              "socket": "vhost.sock",
                              "tag": "agentvfs"}))
        http_must(api_sock, "PUT", "/vsock",
                  json.dumps({"guest_cid": self.guest_cid,
                              "uds_path": str(inst / "vsock.sock")}))
        boot_t0 = time.monotonic()
        http_must(api_sock, "PUT", "/actions",
                  json.dumps({"action_type": "InstanceStart"}))
        self._client = self.wait_agent(inst / "vsock.sock",
                                       self.boot_timeout_s,
                                       proc=self._parent_fc)
        self.timings["parent_boot_ms"] = _ms(boot_t0)
        self.timings["parent_setup_ms"] = _ms(started)
        self._log(f"parent up: boot-to-ping "
                  f"{self.timings['parent_boot_ms']:.0f} ms")

    def wait_agent(self, uds_path: Path, timeout_s: float,
                   proc: subprocess.Popen | None = None) -> VsockClient:
        """Reconnect until the guest agent answers ping (post-boot/restore).

        ``proc`` is the owning Firecracker: if it exits (guest panic/reboot,
        restore failure) fail fast with its rc instead of timing out."""
        deadline = time.monotonic() + timeout_s
        last_exc: Exception | None = None
        while time.monotonic() < deadline:
            try:
                client = VsockClient.over_firecracker(
                    uds_path, self.agent_port, timeout_s=5.0)
                client.connect()
                client.ping()
                return client
            except (TransportError, AgentError, OSError) as exc:
                last_exc = exc
                try:
                    client.close()  # type: ignore[possibly-undefined]
                except Exception:
                    pass
            if proc is not None and proc.poll() is not None:
                raise BackendError(
                    f"firecracker exited rc={proc.returncode} while waiting "
                    f"for the agent on {uds_path}")
            time.sleep(0.1)
        raise BackendError(
            f"guest agent never answered on {uds_path} within "
            f"{timeout_s:.0f}s: {last_exc}")

    @property
    def client(self) -> VsockClient:
        """The connected parent-agent client (reconnected by snapshot())."""
        if self._client is None:
            raise BackendError("parent agent client is not connected")
        return self._client

    # --- snapshot ------------------------------------------------------------------------

    def snapshot(self) -> SnapshotInfo:
        """Quiesce → pause → Full snapshot → split → resume; returns the
        boundary every fork restores from. The parent keeps running."""
        if self._parent_fc is None:
            raise BackendError("start_parent() first")
        api_sock = self._parent_inst / "fc-api.sock"
        vmstate = self.work_dir / "snap.vmstate"
        mem = self.work_dir / "snap.mem"

        # Quiesce at the app level, then close BEFORE pausing: the guest
        # serves one connection at a time, so a dead post-restore connection
        # would starve the reconnect (and children inherit the listener).
        t0 = time.monotonic()
        self.client.flush()
        self.client.close()
        self._client = None
        self.timings["quiesce_ms"] = _ms(t0)

        t0 = time.monotonic()
        http_must(api_sock, "PATCH", "/vm", '{"state": "Paused"}')
        self.timings["pause_ms"] = _ms(t0)

        vmstate.unlink(missing_ok=True)
        mem.unlink(missing_ok=True)
        t0 = time.monotonic()
        http_must(api_sock, "PUT", "/snapshot/create", json.dumps({
            "snapshot_path": str(vmstate), "mem_file_path": str(mem),
            "snapshot_type": FC_SNAPSHOT_TYPE_FULL}))
        self.timings["snapshot_ms"] = _ms(t0)
        if not (vmstate.stat().st_size > 0 and mem.stat().st_size > 0):
            raise BackendError("snapshot files missing or empty")

        # The device-state save committed the fs boundary: R0 is now the
        # store's head. Split the raw mem file into the store's memory CAS
        # while the guest is paused and the store provably quiescent.
        fs_root = self.store_root(self.parent_store)
        t0 = time.monotonic()
        manifest = self._run([str(self.memsnap_bin), "split", "--firecracker",
                              "--mem-file", str(mem), "--vmstate", str(vmstate),
                              "--store", str(self.parent_store),
                              "--fs-root", fs_root])
        self.timings["split_ms"] = _ms(t0)

        t0 = time.monotonic()
        http_must(api_sock, "PATCH", "/vm", '{"state": "Resumed"}')
        self.timings["resume_ms"] = _ms(t0)

        t0 = time.monotonic()
        self._client = self.wait_agent(self._parent_inst / "vsock.sock",
                                       self.restore_timeout_s,
                                       proc=self._parent_fc)
        self.timings["parent_verify_ms"] = _ms(t0)

        self._snapshot = SnapshotInfo(vmstate_path=vmstate, mem_path=mem,
                                      manifest=manifest, fs_root=fs_root)
        self._log(f"snapshot: pause {self.timings['pause_ms']:.0f} ms, "
                  f"create {self.timings['snapshot_ms']:.0f} ms, "
                  f"split {self.timings['split_ms']:.0f} ms, "
                  f"resume+verify {self.timings['resume_ms'] + self.timings['parent_verify_ms']:.0f} ms; "
                  f"R0 {fs_root[:12]}…")
        return self._snapshot

    # --- fork -----------------------------------------------------------------------------

    def fork(self, child_ids: list[str]) -> list[ChildHandle]:
        """Fork N children off the snapshot boundary; wait vsock-responsive."""
        snap = self._snapshot
        if snap is None:
            raise BackendError("snapshot() before fork()")
        handles: list[ChildHandle] = []
        for child_id in child_ids:
            inst = self.work_dir / "inst" / child_id
            inst.mkdir(parents=True, exist_ok=True)
            store = self.work_dir / f"store-{child_id}"
            cache = self.work_dir / f"cache-{child_id}"
            daemons_t0 = time.monotonic()
            serve = self._start_serve(
                snap.manifest, self.parent_store, inst / "serve.sock",
                inst / "serve-backend.sock",
                self.work_dir / f"serve-{child_id}.log")
            cfg = self.work_dir / f"nydusd-{child_id}.json"
            self._write_cfg(cfg, store, cache, parent_store=self.parent_store)
            api_sock = self.work_dir / f"api-{child_id}.sock"
            nydusd = self._start_nydusd(
                cfg, inst / "vhost.sock", api_sock,
                self.work_dir / f"nydusd-{child_id}.log",
                self.work_dir / f"nydusd-{child_id}.err",
                memserve_sock=inst / "serve-backend.sock")
            self.timings[f"daemons_{child_id}_ms"] = _ms(daemons_t0)

            fork_t0 = time.monotonic()
            fc = self._start_fc(inst / "fc-api.sock",
                                self.work_dir / f"guest-{child_id}.log",
                                self.work_dir / f"fc-{child_id}.log", cwd=inst)
            status, text = http_call(inst / "fc-api.sock", "PUT",
                                     "/snapshot/load", json.dumps({
                "snapshot_path": str(snap.vmstate_path),
                "mem_backend": {"backend_path": str(inst / "serve.sock"),
                                "backend_type": _MEM_BACKEND_UFFD},
                "resume_vm": True,
                "vsock_override": {"uds_path": str(inst / "vsock.sock")}}))
            if not 200 <= status < 300:
                raise BackendError(
                    f"snapshot/load for {child_id} -> HTTP {status}: {text} "
                    f"(logs: {self.work_dir}/fc-{child_id}.log, "
                    f"serve-{child_id}.log, nydusd-{child_id}.log)")
            client = self.wait_agent(inst / "vsock.sock",
                                     self.restore_timeout_s, proc=fc)
            fork_ms = _ms(fork_t0)
            self.timings[f"fork_{child_id}_ms"] = fork_ms
            handle = ChildHandle(
                child_id=child_id, fc=fc, nydusd=nydusd, serve=serve,
                client=client, inst_dir=inst, store_dir=store,
                cache_dir=cache, api_sock=api_sock,
                vsock_uds=inst / "vsock.sock", load_http=status,
                fork_ms=fork_ms)
            handles.append(handle)
            self.children[child_id] = handle
            self._log(f"fork {child_id}: daemons "
                      f"{self.timings[f'daemons_{child_id}_ms']:.0f} ms, "
                      f"FC-start->ping {fork_ms:.0f} ms (load HTTP {status})")
        return handles

    # --- merge support (M3) -----------------------------------------------------------------

    def store_root(self, store: Path) -> str:
        """branch=main's root hash per store_dump (offline store read)."""
        out = self._run([str(self.store_dump_bin), str(store), "--list"])
        first = out.splitlines()[0] if out else ""
        prefix = "branch=main root="
        if not first.startswith(prefix):
            raise BackendError(f"no fs root in {store}: {first!r}")
        return first[len(prefix):].strip()

    def parent_head(self) -> str | None:
        """The running parent daemon's head ref (apisock status)."""
        status, text = http_call(self._parent_api_sock, "GET",
                                 "/api/v2/agentvfs/status")
        if status != 200:
            raise BackendError(f"parent status -> HTTP {status}: {text}")
        return json.loads(text).get("head")

    def parent_checkpoint(self) -> str:
        """Commit the parent's working tree → new head root (the M3 ref move).

        Call only after the applied writes are flushed through the guest
        (the spike's caveat: staged writes not yet committed are discarded
        by ref moves; the guest's write_file fsyncs per file, and callers
        issue flush() first)."""
        status, text = http_call(self._parent_api_sock, "POST",
                                 "/api/v2/agentvfs/checkpoint")
        if status != 200:
            raise BackendError(f"parent checkpoint -> HTTP {status}: {text}")
        return json.loads(text)["root"]

    # --- teardown -----------------------------------------------------------------------------

    def discard(self, handle: ChildHandle) -> None:
        """Loser cleanup: kill FC + nydusd + serve, drop the child's dirs."""
        handle.client.close()
        self._reap(handle.fc)
        self._reap(handle.nydusd)
        self._reap(handle.serve)
        for path in (handle.store_dir, handle.cache_dir, handle.inst_dir):
            shutil.rmtree(path, ignore_errors=True)
        handle.api_sock.unlink(missing_ok=True)
        self.children.pop(handle.child_id, None)
        self._log(f"discard {handle.child_id}: processes reaped, "
                  f"store removed")

    def stop_all(self) -> None:
        """Discard every child, then stop the parent (clean nydusd exit)."""
        for handle in list(self.children.values()):
            self.discard(handle)
        if self._client is not None:
            self._client.close()
            self._client = None
        self._reap(self._parent_fc)
        self._parent_fc = None
        # SIGTERM lets the vendored nydusd land its shutdown checkpoint; its
        # bounded teardown force-exits within 2s even with no frontend.
        self._reap(self._parent_nydusd, term_wait_s=8.0)
        self._parent_nydusd = None
        self._log("stop_all: parent stopped")

    def stray_processes(self) -> list[str]:
        """Live firecracker/nydusd/memsnap processes carrying this work dir —
        the gate's leak oracle; must be empty after stop_all()."""
        strays: list[str] = []
        needle = str(self.work_dir).encode()
        for entry in Path("/proc").iterdir():
            if not entry.name.isdigit():
                continue
            try:
                raw = (entry / "cmdline").read_bytes()
            except OSError:
                continue
            parts = [p for p in raw.split(b"\0") if p]
            if not parts:
                continue
            base = parts[0].decode(errors="replace").rsplit("/", 1)[-1]
            if base not in ("firecracker", "nydusd", "memsnap"):
                continue
            if needle in raw:
                cmd = " ".join(p.decode(errors="replace") for p in parts)
                strays.append(f"pid={entry.name} {cmd}")
        return strays


def _ms(since: float) -> float:
    return (time.monotonic() - since) * 1000.0
