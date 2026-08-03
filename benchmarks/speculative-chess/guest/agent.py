#!/usr/bin/env python3
"""speculative-chess in-guest agent (AgentVFS Phase 10, step 2).

Runs INSIDE the Firecracker microVM and serves the benchmark's game engine to
the host orchestrator over a virtio-vsock control channel, so no guest
networking is needed (FC exposes one vsock device per VM via
``PUT /vsock {guest_cid, uds_path}``; the host reaches this agent through the
per-VM ``uds_path`` with the ``CONNECT <port>\\n`` handshake — see
``thirdparty/firecracker/docs/vsock.md``).

Wire protocol (both directions, one message per frame)::

    +-------------------------+--------------------------+
    | uint32 LE payload bytes | UTF-8 JSON payload       |
    +-------------------------+--------------------------+

Requests are ``{"op": <name>, ...}``; responses are ``{"ok": true, ...}`` or
``{"ok": false, "error": <msg>, "error_type": <exception class>}``. One
request/response pair at a time per connection; the server accepts one
connection at a time (the orchestrator drives each VM single-threaded).

Ops:
  - ``ping``            -> liveness + config/engine/cache telemetry
  - ``choose_move{}``   -> the deterministic ACTOR: the deep-search move for
                           the current position, cache-wrapped, plus a
                           "ponder" — the deep search of the position after
                           the chosen move, also cache-wrapped. The ponder
                           entry is what a forked child reuses on a
                           speculative hit (mirrors engine pondering:
                           searching the expected reply on the opponent's
                           time). Does NOT advance the game.
  - ``apply_move{move}``-> authoritatively apply a UCI move to the game
  - ``reply_for{move}`` -> SPECULATIVE: compute the opponent reply to ``move``
                           without advancing the game (mirrors the host
                           benchmark's PreparedResponse flow)
  - ``extract_result{}``-> the committed game state (GameState.to_dict shape)
  - ``flush{}``         -> fsync + guest-wide sync of the persisted work
                           files (the quiesce boundary the orchestrator
                           calls before pausing the VM for a snapshot)
  - ``read_file{path}`` -> base64 bytes of a file under SPECCHESS_WORK_DIR
  - ``write_file{path, data_b64}``
                        -> atomically write bytes under SPECCHESS_WORK_DIR
                           (the M3 file-apply channel: the orchestrator
                           copies the winner child's fs delta into the
                           parent's live tree through these ops — nydusd
                           serves exactly one fs frontend per daemon, so
                           the guest's own virtio-fs mount IS the apply
                           frontend; see src/vmfork/fc_backend.py)
  - ``delete_file{path}``
                        -> unlink a file under SPECCHESS_WORK_DIR (the
                           prepared-response consume step mirrors the host
                           runner's unlink-after-apply)
  - ``shutdown{}``      -> reply ok, then exit (the guest init reboots)

Fork semantics (why this agent exists): Firecracker snapshots reset the vsock
device — established connections are dropped, but LISTEN sockets in the guest
remain active and accept new connections after resume
(``thirdparty/firecracker/docs/snapshotting/snapshot-support.md``). So this
agent simply keeps listening; the orchestrator reconnects to each forked
child. The accept loop additionally recreates the listener on an
``OSError`` as defense-in-depth.

The Phase-10 value knob: :class:`SearchCache` is an in-memory position/search
cache whose entries carry a configurable artificial build cost
(``SPECCHESS_CACHE_COST`` seconds, default 0) paid on every cache MISS. A
forked child microVM inherits the warm cache for free (memory COW); a
subprocess candidate starts empty and repays the cost per entry. That
difference is the only mechanism by which VM fork beats process spawn for
this workload, so every ``reply_for`` response reports
``cache_hit``/``build_s``/``latency_s`` for the gate to isolate it.

Configuration (environment):
  - ``SPECCHESS_TRANSPORT``: ``vsock`` (default, in-guest) or ``tcp``
    (loopback, for host-side tests of this exact code path)
  - ``SPECCHESS_PORT``: listen port, default 5000
  - ``SPECCHESS_BIND_HOST``: TCP bind address, default 127.0.0.1
  - ``SPECCHESS_CACHE_COST``: artificial cache-build seconds, default 0
  - ``SPECCHESS_ENGINE``: ``auto`` (default), ``chess``, or ``stub``
  - ``SPECCHESS_WORK_DIR``: directory on the virtio-fs mount where the
    app-contract files (``game.json``, ``prepared_response.json``) are
    persisted; unset means memory-only (host TCP tests). The guest init
    sets it only after the virtio-fs mount succeeds, so a set value
    always names the store-backed tree — never an initramfs lookalike.

STDLIB-ONLY: this file must run on a bare python3 inside the guest rootfs
with no pip packages. The real game logic is imported from the benchmark's
bundled ``src/`` tree (which needs python-chess); when the bundle does not
ship it, a clearly-marked deterministic stub engine is used instead.
"""

from __future__ import annotations

import abc
import base64
import hashlib
import json
import logging
import os
import socket
import struct
import sys
import tempfile
import time
from pathlib import Path

# Keep these framing constants in sync with src/vmfork/vsock_client.py (the
# host side of the same wire protocol). Duplicated deliberately: this agent
# must stay a single stdlib-only file with no repo import context.
MAX_MESSAGE_BYTES = 16 * 1024 * 1024
DEFAULT_PORT = 5000

VMADDR_CID_ANY = getattr(socket, "VMADDR_CID_ANY", 0xFFFFFFFF)

log = logging.getLogger("specchess-agent")


# --- framing -----------------------------------------------------------------


class ProtocolError(RuntimeError):
    """Framing failure: bad length prefix, truncated frame, or non-JSON."""


def encode_message(payload: dict) -> bytes:
    body = json.dumps(payload).encode("utf-8")
    return struct.pack("<I", len(body)) + body


def recv_exactly(conn: socket.socket, n: int) -> bytes:
    """Read exactly ``n`` bytes; b"" on clean EOF before the first byte."""
    chunks: list[bytes] = []
    remaining = n
    while remaining > 0:
        chunk = conn.recv(remaining)
        if not chunk:
            if not chunks:
                return b""  # clean EOF at a frame boundary
            raise ProtocolError(
                f"truncated frame: wanted {n} bytes, got {n - remaining}")
        chunks.append(chunk)
        remaining -= len(chunk)
    return b"".join(chunks)


def decode_message(conn: socket.socket) -> dict | None:
    """Read one length-prefixed JSON message; None on clean EOF."""
    header = recv_exactly(conn, 4)
    if not header:
        return None
    (length,) = struct.unpack("<I", header)
    if length > MAX_MESSAGE_BYTES:
        raise ProtocolError(
            f"message length {length} exceeds cap {MAX_MESSAGE_BYTES}")
    body = recv_exactly(conn, length)
    try:
        payload = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ProtocolError(f"invalid JSON message: {exc}") from exc
    if not isinstance(payload, dict):
        raise ProtocolError("message is not a JSON object")
    return payload


# --- the value knob: in-memory position/search cache --------------------------


class SearchCache:
    """In-memory position -> search-result cache; the Phase-10 value knob.

    Entries are keyed by position FEN and cost ``build_cost_s`` seconds to
    BUILD (an artificial stand-in for real search effort). A forked child
    microVM inherits every entry via memory COW; a fresh subprocess starts
    with an empty dict and repays the build cost on each miss.

    Behavioral twin of ``src.det_engine.SearchCache`` (kept inline so this
    file stays self-contained when the bundle lacks the engine imports);
    the host-side tests pin both copies' get_or_build semantics.
    """

    def __init__(self, build_cost_s: float):
        self.build_cost_s = build_cost_s
        self._entries: dict[str, str] = {}

    def __len__(self) -> int:
        return len(self._entries)

    def stats(self) -> dict:
        return {"entries": len(self._entries), "cost_s": self.build_cost_s}

    def get_or_build(self, key: str, builder) -> tuple[str, bool, float]:
        """Return (value, cache_hit, build_s); pay the build cost on a miss."""
        if key in self._entries:
            return self._entries[key], True, 0.0
        started = time.monotonic()
        if self.build_cost_s > 0:
            time.sleep(self.build_cost_s)
        value = builder()
        build_s = time.monotonic() - started
        self._entries[key] = value
        return value, False, build_s


# --- engine adapters ----------------------------------------------------------


class EngineStateError(ValueError):
    """In-guest state failure, surfaced to the host as error_type=StateError."""


class Engine(abc.ABC):
    """Game-logic adapter behind the wire ops.

    ``fen_after`` validates a move against the current state and returns the
    resulting position WITHOUT committing it (the speculative half of
    ``reply_for``); ``apply_move`` commits; ``search_reply`` computes the
    opponent reply for a position (expensive — always wrapped by the
    :class:`SearchCache`); ``extract_result`` exports the committed state.
    """

    name = "abstract"

    @abc.abstractmethod
    def fen_after(self, move: str) -> str: ...

    @abc.abstractmethod
    def apply_move(self, move: str) -> dict: ...

    @abc.abstractmethod
    def search_reply(self, position_fen: str) -> str: ...

    @abc.abstractmethod
    def extract_result(self) -> dict: ...


class ChessEngine(Engine):
    """Real adapter over the benchmark's bundled ``src.game`` (python-chess).

    The reply "search" is deterministic and SHARED with the host benchmark:
    :func:`src.det_engine.search_reply` (SHA-256 scored legal moves, argmax).
    That keeps the skeleton reproducible while the cache-cost knob stands in
    for real search effort, and the host-side deterministic modes provably
    play the same moves as this guest (the gate's cross-mode trajectory
    oracle). A later step can swap in an LLM-backed search without touching
    the wire protocol.
    """

    name = "chess"

    def __init__(self):
        from src.game import GameState  # bundled benchmark module

        self._game = GameState  # keep the class for extract/replay shape
        self._state = GameState.initial()

    def fen_after(self, move: str) -> str:
        return self._state.apply(move).fen  # StateError on illegal move

    def apply_move(self, move: str) -> dict:
        self._state = self._state.apply(move)
        return {"fen": self._state.fen, "ply": self._state.ply,
                "result": self._state.result}

    def search_reply(self, position_fen: str) -> str:
        from src.det_engine import search_reply as det_search_reply

        return det_search_reply(position_fen)

    def extract_result(self) -> dict:
        return self._state.to_dict()


class StubEngine(Engine):
    """DETERMINISTIC STUB — no real chess rules.

    Used only when the bundle does not ship ``src.game``/python-chess (or
    ``SPECCHESS_ENGINE=stub`` forces it). Positions and replies are fabricated
    from SHA-256 digests so the full wire protocol stays exercisable; every
    response carries ``engine: "stub"`` telemetry via ``ping`` so a stub run
    can never be mistaken for a real one.
    """

    name = "stub"

    _START = "stub-start"

    def __init__(self):
        self._moves: list[str] = []

    def _fen(self, moves: list[str]) -> str:
        digest = hashlib.sha256("/".join(moves).encode("utf-8")).hexdigest()
        return f"stub/ply-{len(moves)}/{digest[:16]}"

    def _check_shape(self, move: str) -> None:
        if not (isinstance(move, str) and 4 <= len(move) <= 5
                and move.isalnum() and move.islower()):
            raise EngineStateError(f"stub: malformed move {move!r}")

    def fen_after(self, move: str) -> str:
        self._check_shape(move)
        return self._fen([*self._moves, move])

    def apply_move(self, move: str) -> dict:
        self._check_shape(move)
        self._moves.append(move)
        return {"fen": self._fen(self._moves), "ply": len(self._moves),
                "result": "*"}

    def search_reply(self, position_fen: str) -> str:
        digest = hashlib.sha256(("reply:" + position_fen).encode()).digest()
        files, ranks = "abcdefgh", "12345678"
        return (files[digest[0] % 8] + ranks[digest[1] % 8]
                + files[digest[2] % 8] + ranks[digest[3] % 8])

    def extract_result(self) -> dict:
        return {"schema": 1, "initial_fen": self._START,
                "fen": self._fen(self._moves), "moves": list(self._moves),
                "ply": len(self._moves), "result": "*"}


def load_engine(kind: str) -> Engine:
    """Select the engine: real chess adapter when the bundle ships it, else
    the stub (never silently — always logged, always named in ping)."""
    if kind not in ("auto", "chess", "stub"):
        raise ValueError(f"unknown SPECCHESS_ENGINE: {kind!r}")
    if kind == "stub":
        log.warning("engine forced to STUB (SPECCHESS_ENGINE=stub)")
        return StubEngine()
    # The bundle layout mirrors the repo: <root>/guest/agent.py plus
    # <root>/src/game.py — add the bundle root so `src` and `chess` import.
    bundle_root = Path(__file__).resolve().parent.parent
    if str(bundle_root) not in sys.path:
        sys.path.insert(0, str(bundle_root))
    try:
        engine = ChessEngine()
    except ImportError as exc:
        if kind == "chess":
            raise
        log.warning("real engine unavailable (%s); falling back to STUB engine",
                    exc)
        return StubEngine()
    return engine


# --- guest-fs persistence: the M3 app contract ---------------------------------


def _canonical_json(payload: dict) -> bytes:
    """Single-line sort-keys JSON + trailing newline — byte-compatible with
    the host benchmark's ``GameState.save``/``PreparedResponse.save``, so a
    file rewritten on either side byte-matches for identical content."""
    return (json.dumps(payload, sort_keys=True) + "\n").encode("utf-8")


class WorkFiles:
    """Persists the app-contract files into the guest fs and backs the
    orchestrator's M3 file-apply ops.

    The contract mirrors the host benchmark's candidate worker
    (``src/candidate_worker.py``): ``game.json`` holds the committed
    GameState.to_dict, ``prepared_response.json`` the staged
    PreparedResponse for the most recent ``reply_for``. Both live under
    SPECCHESS_WORK_DIR on the virtio-fs mount whose nydusd store is the
    merge target, so a fork child's file-level delta vs its parent is
    exactly these files — that delta is what M3 applies. ``notes/keep.txt``
    is a fixed sentinel the speculative flow never touches (the merge
    proof's "other files untouched" oracle). Writes are atomic (tmp file +
    fsync + replace), matching ``GameState.save``; a stopped-at-the-wrong
    -moment VM never leaves a torn contract file.
    """

    MAX_FILE_BYTES = 4 * 1024 * 1024

    def __init__(self, work_dir: str):
        self.root = Path(work_dir)
        self.root.mkdir(parents=True, exist_ok=True)
        (self.root / "notes").mkdir(exist_ok=True)
        sentinel = self.root / "notes" / "keep.txt"
        if not sentinel.exists():
            self._write_atomic(
                sentinel,
                b"sentinel: main-line file the child never touches\n")

    # --- contract files --------------------------------------------------------

    def write_game(self, state: dict) -> None:
        self._write_atomic(self.root / "game.json", _canonical_json(state))

    def write_prepared(self, move: str, reply: str, position_fen: str) -> None:
        payload = {"schema": 1, "predicted_move": move,
                   "prepared_move": reply, "position_fen": position_fen}
        self._write_atomic(self.root / "prepared_response.json",
                           _canonical_json(payload))

    # --- wire ops (read_file / write_file / flush) -------------------------------

    def read_file(self, rel: str) -> bytes:
        path = self._resolve(rel)
        try:
            data = path.read_bytes()
        except FileNotFoundError:
            raise EngineStateError(f"no such work file: {rel!r}") from None
        if len(data) > self.MAX_FILE_BYTES:
            raise EngineStateError(f"work file too large: {rel!r}")
        return data

    def write_file(self, rel: str, data: bytes) -> int:
        if len(data) > self.MAX_FILE_BYTES:
            raise EngineStateError(f"write too large for {rel!r}")
        self._write_atomic(self._resolve(rel), data)
        return len(data)

    def delete_file(self, rel: str) -> bool:
        """Unlink a work file; False when it did not exist (idempotent)."""
        try:
            (self._resolve(rel)).unlink()
            return True
        except FileNotFoundError:
            return False

    def flush(self) -> None:
        """Force every persisted write to the daemon (the snapshot quiesce
        boundary: after this returns, the store's working tree holds the
        contract files and the device-state save can commit them).

        Contract-file writes already fsync per file; this adds a dir-fsync
        (the rename entries) plus the guest-wide ``sync`` the FC gates use
        before their snapshot boundaries."""
        fd = os.open(self.root, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)
        os.sync()

    # --- internals ---------------------------------------------------------------

    def _resolve(self, rel: str) -> Path:
        path = Path(rel)
        if path.is_absolute() or ".." in path.parts or not rel:
            raise EngineStateError(f"unsafe work-file path: {rel!r}")
        return self.root / path

    @staticmethod
    def _write_atomic(path: Path, data: bytes) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        fd, tmp = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp",
                                   dir=path.parent)
        try:
            with os.fdopen(fd, "wb") as stream:
                stream.write(data)
                stream.flush()
                os.fsync(stream.fileno())
            os.replace(tmp, path)
        finally:
            try:
                os.unlink(tmp)
            except FileNotFoundError:
                pass


# --- op dispatch ---------------------------------------------------------------


def op_ping(engine: Engine, cache: SearchCache) -> dict:
    return {"pong": True, "engine": engine.name, "pid": os.getpid(),
            "cache": cache.stats()}


def op_choose_move(engine: Engine, cache: SearchCache) -> dict:
    """The deterministic actor turn: deep-search the current position, then
    ponder the reply position — both through the cache.

    The ponder is the fork-inheritance mechanism: the entry for the position
    after the chosen move rides the snapshot into every forked child, so on a
    speculative hit the child's ``reply_for`` for that same move is a cache
    hit (build_s == 0) instead of a repaid build. Nothing is persisted here —
    the game advances only via ``apply_move``.
    """
    started = time.monotonic()
    position_fen = engine.extract_result()["fen"]
    move, cache_hit, build_s = cache.get_or_build(
        position_fen, lambda: engine.search_reply(position_fen))
    ponder_fen = engine.fen_after(move)
    ponder, ponder_hit, ponder_build_s = cache.get_or_build(
        ponder_fen, lambda: engine.search_reply(ponder_fen))
    return {"move": move, "position_fen": position_fen,
            "cache_hit": cache_hit, "build_s": build_s,
            "ponder_move": ponder, "ponder_fen": ponder_fen,
            "ponder_cache_hit": ponder_hit, "ponder_build_s": ponder_build_s,
            "latency_s": time.monotonic() - started}


def op_apply_move(engine: Engine, _cache: SearchCache,
                  work: WorkFiles | None, move: str) -> dict:
    result = engine.apply_move(move)
    if work is not None:
        work.write_game(engine.extract_result())
    return result


def op_reply_for(engine: Engine, cache: SearchCache,
                 work: WorkFiles | None, move: str) -> dict:
    started = time.monotonic()
    position_fen = engine.fen_after(move)  # validates; does not commit
    reply, cache_hit, build_s = cache.get_or_build(
        position_fen, lambda: engine.search_reply(position_fen))
    if work is not None:
        work.write_prepared(move, reply, position_fen)
    return {"predicted_move": move, "prepared_move": reply,
            "position_fen": position_fen, "cache_hit": cache_hit,
            "build_s": build_s, "latency_s": time.monotonic() - started}


def op_extract_result(engine: Engine, cache: SearchCache) -> dict:
    return {"game": engine.extract_result(), "cache": cache.stats()}


def _require_work(work: WorkFiles | None) -> WorkFiles:
    if work is None:
        raise EngineStateError(
            "no SPECCHESS_WORK_DIR configured: fs ops unavailable")
    return work


def dispatch(engine: Engine, cache: SearchCache, work: WorkFiles | None,
             request: dict) -> tuple[dict, bool]:
    """Map one request to (response, shutdown_requested)."""
    op = request.get("op")
    try:
        if op == "ping":
            return op_ping(engine, cache), False
        if op == "choose_move":
            return op_choose_move(engine, cache), False
        if op == "apply_move":
            return op_apply_move(engine, cache, work,
                                 str(request["move"])), False
        if op == "reply_for":
            return op_reply_for(engine, cache, work,
                                str(request["move"])), False
        if op == "extract_result":
            return op_extract_result(engine, cache), False
        if op == "flush":
            _require_work(work).flush()
            return {"flushed": True}, False
        if op == "read_file":
            data = _require_work(work).read_file(str(request["path"]))
            return {"path": str(request["path"]),
                    "data_b64": base64.b64encode(data).decode("ascii"),
                    "size": len(data)}, False
        if op == "write_file":
            written = _require_work(work).write_file(
                str(request["path"]),
                base64.b64decode(str(request["data_b64"])))
            return {"path": str(request["path"]), "written": written}, False
        if op == "delete_file":
            deleted = _require_work(work).delete_file(str(request["path"]))
            return {"path": str(request["path"]), "deleted": deleted}, False
        if op == "shutdown":
            return {"bye": True}, True
        return {"ok": False, "error": f"unknown op: {op!r}",
                "error_type": "UnknownOp"}, False
    except EngineStateError as exc:
        return {"ok": False, "error": str(exc), "error_type": "StateError"}, False
    except KeyError as exc:
        return {"ok": False, "error": f"missing field: {exc}",
                "error_type": "BadRequest"}, False
    except Exception as exc:  # real engine's StateError and friends
        return {"ok": False, "error": str(exc),
                "error_type": type(exc).__name__}, False


# --- server --------------------------------------------------------------------


def make_listener(transport: str, port: int, bind_host: str) -> socket.socket:
    if transport == "vsock":
        listener = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
        listener.bind((VMADDR_CID_ANY, port))
    elif transport == "tcp":
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind((bind_host, port))
    else:
        raise ValueError(f"unknown SPECCHESS_TRANSPORT: {transport!r}")
    listener.listen(1)
    return listener


def handle_connection(conn: socket.socket, engine: Engine,
                      cache: SearchCache, work: WorkFiles | None) -> bool:
    """Serve one connection until EOF or shutdown; True means shut down.

    A mangled frame or a reset connection drops THIS connection only — the
    agent keeps listening for the next one (the orchestrator reconnects)."""
    while True:
        try:
            request = decode_message(conn)
            if request is None:
                return False  # clean EOF at a frame boundary
            log.info("request", extra={"op": request.get("op")})
            response, shutdown = dispatch(engine, cache, work, request)
            response.setdefault("ok", "error" not in response)
            conn.sendall(encode_message(response))
        except ProtocolError as exc:
            log.warning("dropping connection: %s", exc)
            return False
        except (ConnectionError, OSError) as exc:
            log.info("connection lost: %s", exc)
            return False
        if shutdown:
            return True


def serve(engine: Engine, cache: SearchCache, work: WorkFiles | None,
          transport: str, port: int, bind_host: str) -> None:
    while True:
        listener = make_listener(transport, port, bind_host)
        log.info("listening", extra={"transport": transport, "port": port,
                                     "bind_host": bind_host})
        try:
            while True:
                try:
                    conn, _addr = listener.accept()
                except OSError as exc:
                    # Post-restore the vsock device is reset; listen sockets
                    # are documented to survive, but if accept fails anyway,
                    # rebuild the listener instead of dying.
                    log.warning("accept failed (%s); recreating listener", exc)
                    break
                try:
                    if handle_connection(conn, engine, cache, work):
                        log.info("shutdown requested; exiting")
                        return
                finally:
                    conn.close()
        finally:
            listener.close()


# --- entrypoint -----------------------------------------------------------------


class _JsonFormatter(logging.Formatter):
    """One JSON object per line on stderr (structured guest-side logging)."""

    _RESERVED = frozenset(
        logging.LogRecord("", 0, "", 0, "", (), None).__dict__)

    def format(self, record: logging.LogRecord) -> str:
        event = {"ts": round(record.created, 6), "level": record.levelname,
                 "logger": record.name, "msg": record.getMessage()}
        for key, value in record.__dict__.items():
            if key not in self._RESERVED:
                event[key] = value
        return json.dumps(event, default=str)


def _configure_logging() -> None:
    handler = logging.StreamHandler(sys.stderr)
    handler.setFormatter(_JsonFormatter())
    log.addHandler(handler)
    log.setLevel(logging.INFO)
    log.propagate = False


def _env_float(name: str, default: float) -> float:
    try:
        return float(os.environ.get(name, default))
    except ValueError:
        raise SystemExit(f"{name} must be a number, got "
                         f"{os.environ[name]!r}")


def _env_int(name: str, default: int) -> int:
    try:
        return int(os.environ.get(name, default))
    except ValueError:
        raise SystemExit(f"{name} must be an integer, got "
                         f"{os.environ[name]!r}")


def main() -> int:
    _configure_logging()
    transport = os.environ.get("SPECCHESS_TRANSPORT", "vsock")
    port = _env_int("SPECCHESS_PORT", DEFAULT_PORT)
    bind_host = os.environ.get("SPECCHESS_BIND_HOST", "127.0.0.1")
    cache_cost = _env_float("SPECCHESS_CACHE_COST", 0.0)
    engine_kind = os.environ.get("SPECCHESS_ENGINE", "auto")
    work_dir = os.environ.get("SPECCHESS_WORK_DIR", "")

    engine = load_engine(engine_kind)
    cache = SearchCache(cache_cost)
    work: WorkFiles | None = None
    if work_dir:
        # Startup failure here (mount missing, unwritable) is fatal and loud:
        # better a dead agent than a silently memory-only one the merge
        # proof would misread. A forked child lands here via memory restore,
        # not main(), so these files are only created on a fresh boot.
        work = WorkFiles(work_dir)
        if not (work.root / "game.json").exists():
            work.write_game(engine.extract_result())
    log.info("agent starting",
             extra={"engine": engine.name, "transport": transport,
                    "port": port, "cache_cost_s": cache_cost,
                    "work_dir": work_dir or None})
    try:
        serve(engine, cache, work, transport, port, bind_host)
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
