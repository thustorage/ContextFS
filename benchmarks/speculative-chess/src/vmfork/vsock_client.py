"""Host-side client for the speculative-chess guest agent (Phase 10).

Speaks the same wire protocol as ``guest/agent.py`` (keep the framing
constants in sync): each message, in both directions, is a 4-byte
little-endian length prefix followed by that many bytes of UTF-8 JSON.
Requests are ``{"op": <name>, ...}``; responses are ``{"ok": true, ...}`` or
``{"ok": false, "error": ..., "error_type": ...}`` (surfaced here as
:class:`AgentError`). One request/response pair at a time per connection;
the guest serves one connection at a time.

Transports:

- :class:`FirecrackerVsockTransport` — production. Connects to the VM's
  vsock ``uds_path`` (AF_UNIX) and performs the Firecracker text handshake
  ``CONNECT <port>\\n`` followed by an ``OK <port>\\n`` acknowledgement
  (``thirdparty/firecracker/docs/vsock.md``, "Host-Initiated Connections").
  The guest CID is implicit in the per-VM ``uds_path``, so the handshake
  carries only the port. On failure (no guest listener) Firecracker simply
  closes the connection, which surfaces as :class:`TransportError`.
- :class:`TcpTransport` — loopback TCP, for tests of the full protocol
  against ``guest/agent.py`` running on the host (no VM needed).

Forked children: Firecracker resets the vsock device on snapshot load, so a
connection open at snapshot time is dead in the child — open a fresh
:class:`VsockClient` per child after restore (the guest's listen socket
survives the reset and accepts new connections). Each child's snapshot
restore needs its own ``uds_path`` (the ``vsock_override`` restore
parameter), hence per-child transports.

Stdlib-only, mirroring the guest agent's constraint.
"""

from __future__ import annotations

import base64
import json
import socket
import struct
from pathlib import Path

# Keep in sync with guest/agent.py.
MAX_MESSAGE_BYTES = 16 * 1024 * 1024
DEFAULT_PORT = 5000


class ProtocolError(RuntimeError):
    """Framing failure: bad length prefix, truncated frame, or non-JSON."""


class TransportError(RuntimeError):
    """Connection or Firecracker vsock handshake failure."""


class AgentError(RuntimeError):
    """The guest agent answered ``{"ok": false, ...}``."""

    def __init__(self, message: str, *, error_type: str = "",
                 response: dict | None = None):
        super().__init__(message)
        self.error_type = error_type
        self.response = response or {}


# --- framing -----------------------------------------------------------------


def encode_message(payload: dict) -> bytes:
    body = json.dumps(payload).encode("utf-8")
    return struct.pack("<I", len(body)) + body


def recv_exactly(sock: socket.socket, n: int) -> bytes:
    """Read exactly ``n`` bytes; raise ProtocolError on EOF mid-frame."""
    chunks: list[bytes] = []
    remaining = n
    while remaining > 0:
        chunk = sock.recv(remaining)
        if not chunk:
            raise ProtocolError(
                f"EOF mid-frame: wanted {n} bytes, got {n - remaining}")
        chunks.append(chunk)
        remaining -= len(chunk)
    return b"".join(chunks)


def decode_message(sock: socket.socket) -> dict:
    """Read one length-prefixed JSON message from ``sock``."""
    (length,) = struct.unpack("<I", recv_exactly(sock, 4))
    if length > MAX_MESSAGE_BYTES:
        raise ProtocolError(
            f"message length {length} exceeds cap {MAX_MESSAGE_BYTES}")
    body = recv_exactly(sock, length)
    try:
        payload = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ProtocolError(f"invalid JSON message: {exc}") from exc
    if not isinstance(payload, dict):
        raise ProtocolError("message is not a JSON object")
    return payload


# --- transports -----------------------------------------------------------------


class TcpTransport:
    """Loopback TCP stand-in for the vsock channel (tests only)."""

    def __init__(self, host: str = "127.0.0.1", port: int = DEFAULT_PORT):
        self.host = host
        self.port = port

    def connect(self) -> socket.socket:
        return socket.create_connection((self.host, self.port))


class FirecrackerVsockTransport:
    """Firecracker host-initiated vsock: AF_UNIX + ``CONNECT <port>\\n``.

    ``uds_path`` is the per-VM socket named in ``PUT /vsock`` (or the
    ``vsock_override`` path of a restored child); ``port`` is the guest
    AF_VSOCK port the agent listens on (default 5000).
    """

    def __init__(self, uds_path: str | Path, port: int = DEFAULT_PORT):
        self.uds_path = str(uds_path)
        self.port = port

    def connect(self) -> socket.socket:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.connect(self.uds_path)
            sock.sendall(f"CONNECT {self.port}\n".encode("utf-8"))
            ack = self._read_line(sock)
        except OSError as exc:
            sock.close()
            raise TransportError(
                f"vsock connect to {self.uds_path} port {self.port} failed: "
                f"{exc}") from exc
        if ack is None:
            sock.close()
            raise TransportError(
                f"vsock handshake failed: {self.uds_path} closed the "
                f"connection (is the guest agent listening on port "
                f"{self.port}?)")
        if not ack.startswith(b"OK "):
            sock.close()
            raise TransportError(
                f"vsock handshake rejected by {self.uds_path}: {ack!r}")
        return sock

    @staticmethod
    def _read_line(sock: socket.socket, cap: int = 64) -> bytes | None:
        """Read one handshake line (``OK <port>\\n``); None on EOF."""
        buf = bytearray()
        while len(buf) < cap:
            chunk = sock.recv(1)
            if not chunk:
                return bytes(buf) if buf else None
            if chunk == b"\n":
                return bytes(buf)
            buf += chunk
        raise TransportError(
            f"vsock handshake line exceeds {cap} bytes: {bytes(buf)!r}")


# --- client ---------------------------------------------------------------------


class VsockClient:
    """Request/response client for the guest agent over one connection."""

    def __init__(self, transport, timeout_s: float | None = None):
        self.transport = transport
        self.timeout_s = timeout_s
        self._sock: socket.socket | None = None

    @classmethod
    def over_tcp(cls, host: str = "127.0.0.1", port: int = DEFAULT_PORT,
                 timeout_s: float | None = None) -> "VsockClient":
        return cls(TcpTransport(host, port), timeout_s=timeout_s)

    @classmethod
    def over_firecracker(cls, uds_path: str | Path, port: int = DEFAULT_PORT,
                         timeout_s: float | None = None) -> "VsockClient":
        return cls(FirecrackerVsockTransport(uds_path, port),
                   timeout_s=timeout_s)

    # --- lifecycle -------------------------------------------------------------

    def connect(self) -> "VsockClient":
        if self._sock is not None:
            raise TransportError("client already connected")
        try:
            self._sock = self.transport.connect()
            if self.timeout_s is not None:
                self._sock.settimeout(self.timeout_s)
        except OSError as exc:
            raise TransportError(f"connect failed: {exc}") from exc
        return self

    def close(self) -> None:
        if self._sock is not None:
            try:
                self._sock.close()
            finally:
                self._sock = None

    def __enter__(self) -> "VsockClient":
        return self.connect()

    def __exit__(self, *_exc) -> None:
        self.close()

    # --- protocol ----------------------------------------------------------------

    def request(self, op: str, **fields) -> dict:
        """Send one request and return the ok-response payload.

        Raises :class:`AgentError` on an ``{"ok": false}`` reply and
        :class:`TransportError` on socket-level failure.
        """
        if self._sock is None:
            raise TransportError("request before connect()")
        try:
            self._sock.sendall(encode_message({"op": op, **fields}))
            response = decode_message(self._sock)
        except OSError as exc:
            raise TransportError(f"request {op!r} failed: {exc}") from exc
        if not response.get("ok"):
            raise AgentError(
                str(response.get("error", "unknown agent error")),
                error_type=str(response.get("error_type", "")),
                response=response)
        return response

    # --- ops ---------------------------------------------------------------------

    def ping(self) -> dict:
        return self.request("ping")

    def choose_move(self) -> dict:
        """The deterministic actor turn (deep search + ponder; see agent)."""
        return self.request("choose_move")

    def apply_move(self, move: str) -> dict:
        return self.request("apply_move", move=move)

    def reply_for(self, move: str) -> dict:
        return self.request("reply_for", move=move)

    def extract_result(self) -> dict:
        return self.request("extract_result")

    def flush(self) -> dict:
        return self.request("flush")

    def read_file(self, path: str) -> bytes:
        """Read a file under the guest's SPECCHESS_WORK_DIR (raw bytes)."""
        response = self.request("read_file", path=path)
        return base64.b64decode(response["data_b64"])

    def write_file(self, path: str, data: bytes) -> dict:
        """Atomically write bytes under the guest's SPECCHESS_WORK_DIR.

        This is the M3 file-apply channel: the orchestrator copies the
        winner child's fs delta into the parent's live tree through the
        parent guest's own virtio-fs mount (nydusd serves exactly one fs
        frontend per daemon — see fc_backend.py's module docstring)."""
        return self.request("write_file", path=path,
                            data_b64=base64.b64encode(data).decode("ascii"))

    def delete_file(self, path: str) -> dict:
        """Unlink a file under the guest's SPECCHESS_WORK_DIR (idempotent).

        The prepared-response consume step mirrors the host runner's
        unlink-after-apply (``consume_prepared`` in src/runner_spec.py)."""
        return self.request("delete_file", path=path)

    def shutdown(self) -> dict:
        return self.request("shutdown")
