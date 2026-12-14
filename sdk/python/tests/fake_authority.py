"""A scripted fake authority: the wire double for SDK unit tests.

Binds a real Unix socket in a temp directory and serves the authority's
one-line-JSON protocol, with optional keepalive connections. Records every
raw request line so tests can assert the exact wire shape. Handlers are plain
functions of the parsed request returning a full envelope dict.
"""

import json
import os
import socket
import threading


class FakeAuthority:
    """Scripted line-JSON authority on a temporary Unix socket."""

    def __init__(self, directory: str, name: str = "fake.sock", keepalive: bool = True) -> None:
        self.socket_path = os.path.join(directory, name)
        self.keepalive = keepalive
        self.connections = 0
        self.handlers = {}
        self.raw_replies = {}
        self.default_result = {"pong": True, "service": "fake-authority"}
        self.raw_lines = []
        self.requests = []
        self._lock = threading.Lock()
        self._listener = None
        self._thread = None
        self._stop = threading.Event()

    # -- scripting -------------------------------------------------------

    def result_for(self, op, result):
        self.handlers[op] = lambda request: {"ok": True, "result": result}

    def error_for(self, op, kind, message):
        self.handlers[op] = lambda request: {
            "ok": False,
            "error": {"kind": kind, "message": message},
        }

    def handler_for(self, op, fn):
        self.handlers[op] = lambda request: {"ok": True, "result": fn(request)}

    def raw_reply_for(self, op, raw_bytes):
        self.raw_replies[op] = raw_bytes

    # -- lifecycle -------------------------------------------------------

    def __enter__(self):
        self.start()
        return self

    def __exit__(self, exc_type, exc, tb):
        self.stop()

    def start(self):
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        listener.bind(self.socket_path)
        listener.listen(16)
        listener.settimeout(0.05)
        self._listener = listener
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def stop(self):
        self._stop.set()
        if self._listener is not None:
            self._listener.close()
        if self._thread is not None:
            self._thread.join(timeout=5)
        try:
            os.unlink(self.socket_path)
        except OSError:
            pass

    # -- serving ---------------------------------------------------------

    def _serve(self):
        while not self._stop.is_set():
            try:
                connection, _ = self._listener.accept()
                self.connections += 1
            except socket.timeout:
                continue
            except OSError:
                break
            threading.Thread(
                target=self._handle, args=(connection,), daemon=True
            ).start()

    def _handle(self, connection):
        try:
            connection.settimeout(30)
            buffer = b""
            while True:
                while b"\n" not in buffer:
                    chunk = connection.recv(4096)
                    if not chunk:
                        return
                    buffer += chunk
                line, _, buffer = buffer.partition(b"\n")
                with self._lock:
                    self.raw_lines.append(line.decode("utf-8"))
                request = json.loads(line)
                with self._lock:
                    self.requests.append(request)
                reply = self._reply(request)
                if request.get("op") in self.raw_replies:
                    payload = self.raw_replies[request["op"]]
                else:
                    payload = json.dumps(reply).encode("utf-8") + b"\n"
                connection.sendall(payload)
                if not self.keepalive or not request.get("keepalive"):
                    return
        except Exception:
            # A fake-handler crash or a malformed line just closes the
            # connection, like the real authority's read-failure path.
            pass
        finally:
            try:
                connection.close()
            except OSError:
                pass

    def _reply(self, request):
        handler = self.handlers.get(request.get("op"))
        if handler is None:
            return {"ok": True, "result": self.default_result}
        try:
            return handler(request)
        except Exception as error:
            return {
                "ok": False,
                "error": {"kind": "io", "message": f"fake handler failed: {error}"},
            }
