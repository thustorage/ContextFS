"""Unit tests for src.vmfork.vsock_client: framing and transports.

The Firecracker transport is exercised against a fake host-side Unix socket
that mimics the VMM's half of the vsock handshake (``CONNECT <port>\\n`` ->
``OK <port>\\n``, thirdparty/firecracker/docs/vsock.md), so no VM is needed.
The full protocol round-trip against the real guest agent lives in
test_guest_agent.py.
"""

import socket
import struct
import threading

import pytest

from src.vmfork.vsock_client import (AgentError, FirecrackerVsockTransport,
                                     MAX_MESSAGE_BYTES, ProtocolError,
                                     TransportError, VsockClient,
                                     decode_message, encode_message,
                                     recv_exactly)


# --- framing --------------------------------------------------------------------


def test_encode_decode_roundtrip():
    left, right = socket.socketpair()
    try:
        payload = {"op": "reply_for", "move": "e2e4", "nested": {"n": 42}}
        left.sendall(encode_message(payload))
        assert decode_message(right) == payload
    finally:
        left.close()
        right.close()


def test_recv_exactly_eof_mid_frame():
    left, right = socket.socketpair()
    try:
        left.sendall(b"ab")
        left.close()
        with pytest.raises(ProtocolError, match="EOF mid-frame"):
            recv_exactly(right, 8)
    finally:
        right.close()


def test_decode_message_rejects_oversized_length():
    left, right = socket.socketpair()
    try:
        left.sendall(struct.pack("<I", MAX_MESSAGE_BYTES + 1))
        with pytest.raises(ProtocolError, match="exceeds cap"):
            decode_message(right)
    finally:
        left.close()
        right.close()


def test_decode_message_rejects_non_object_json():
    left, right = socket.socketpair()
    try:
        body = b"[1, 2, 3]"
        left.sendall(struct.pack("<I", len(body)) + body)
        with pytest.raises(ProtocolError, match="not a JSON object"):
            decode_message(right)
    finally:
        left.close()
        right.close()


# --- fake Firecracker vsock endpoint ---------------------------------------------


class FakeFirecracker:
    """The VMM's host-side half of a vsock device: an AF_UNIX listener that
    expects the ``CONNECT <port>\\n`` handshake and then speaks framed JSON.

    ``saw_connect`` records the exact handshake line for assertion. The
    canned responder answers ``ping`` and ``shutdown``; anything else gets an
    ``{"ok": false}`` reply so AgentError propagation is testable too.
    """

    def __init__(self, uds_path, *, ack=b"OK 1073741824\n", reject=False):
        self.uds_path = str(uds_path)
        self.ack = ack
        self.reject = reject  # mimic FC closing the connection (no listener)
        self.saw_connect: bytes | None = None
        self._listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._listener.bind(self.uds_path)
        self._listener.listen(1)
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def _read_line(self, conn) -> bytes:
        buf = bytearray()
        while not buf.endswith(b"\n"):
            chunk = conn.recv(1)
            if not chunk:
                raise TransportError("client closed during handshake")
            buf += chunk
        return bytes(buf)

    def _serve(self):
        with self._listener:
            conn, _ = self._listener.accept()
            with conn:
                self.saw_connect = self._read_line(conn)
                if self.reject:
                    return  # FC closes the connection: no guest listener
                conn.sendall(self.ack)
                while True:
                    try:
                        request = decode_message(conn)
                    except ProtocolError:
                        return
                    op = request.get("op")
                    if op == "ping":
                        response = {"ok": True, "pong": True, "engine": "fake"}
                    elif op == "shutdown":
                        response = {"ok": True, "bye": True}
                    else:
                        response = {"ok": False, "error": f"fake: bad op {op}",
                                    "error_type": "UnknownOp"}
                    conn.sendall(encode_message(response))
                    if op == "shutdown":
                        return

    def wait_done(self, timeout=5):
        self._thread.join(timeout)


def test_firecracker_transport_handshake_and_ping(tmp_path):
    server = FakeFirecracker(tmp_path / "v.sock")
    with VsockClient.over_firecracker(tmp_path / "v.sock", port=5000) as client:
        response = client.ping()
    assert response["pong"] is True
    assert response["engine"] == "fake"
    # The handshake carries ONLY the port: the guest CID is implicit in the
    # per-VM uds_path (thirdparty/firecracker/docs/vsock.md).
    assert server.saw_connect == b"CONNECT 5000\n"


def test_firecracker_transport_agent_error(tmp_path):
    FakeFirecracker(tmp_path / "v.sock")
    with VsockClient.over_firecracker(tmp_path / "v.sock") as client:
        with pytest.raises(AgentError) as excinfo:
            client.apply_move("e2e4")
    assert excinfo.value.error_type == "UnknownOp"


def test_firecracker_transport_rejected_handshake(tmp_path):
    """Firecracker closes the connection when no guest listens on the port;
    the client must surface that as a TransportError, not hang."""
    FakeFirecracker(tmp_path / "v.sock", reject=True)
    with pytest.raises(TransportError, match="handshake"):
        VsockClient.over_firecracker(tmp_path / "v.sock").connect()


def test_client_requires_connect_before_request(tmp_path):
    client = VsockClient.over_tcp(port=1)
    with pytest.raises(TransportError, match="before connect"):
        client.ping()
