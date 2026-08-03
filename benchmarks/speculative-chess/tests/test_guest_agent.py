"""Protocol tests for guest/agent.py running on the host over the TCP shim.

The agent is launched as a subprocess (the same file that runs in-guest)
with ``SPECCHESS_TRANSPORT=tcp`` so the full wire protocol — framing,
dispatch, engine adapters, and the cache-cost knob — is exercised without
booting a VM. The client side is the production ``VsockClient`` over its
TCP transport.
"""

import os
import socket
import struct
import subprocess
import sys
import time
import json
from dataclasses import dataclass
from pathlib import Path

import chess
import pytest

from src.game import GameState
from src.vmfork.vsock_client import (AgentError, VsockClient, decode_message,
                                     encode_message)

_HERE = Path(__file__).resolve().parent           # benchmarks/speculative-chess/tests
_PROJECT = _HERE.parent                            # benchmarks/speculative-chess
AGENT = _PROJECT / "guest" / "agent.py"


@dataclass
class AgentHandle:
    proc: subprocess.Popen
    port: int
    log_path: Path
    client: VsockClient
    stream: object


def _free_port() -> int:
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


@pytest.fixture
def start_agent(tmp_path):
    """Factory: launch one agent subprocess per call; all reaped on teardown."""
    handles: list[AgentHandle] = []

    def start(env_extra: dict | None = None) -> AgentHandle:
        port = _free_port()
        env = os.environ.copy()
        env.update({"SPECCHESS_TRANSPORT": "tcp", "SPECCHESS_PORT": str(port)})
        env.update(env_extra or {})
        log_path = tmp_path / f"agent-{port}.log"
        stream = log_path.open("wb")
        proc = subprocess.Popen([sys.executable, str(AGENT)],
                                cwd=_PROJECT, env=env, stderr=stream)
        client = VsockClient.over_tcp("127.0.0.1", port, timeout_s=10)
        deadline = time.monotonic() + 10
        while True:
            try:
                client.connect()
                break
            except Exception:
                if proc.poll() is not None:
                    stream.close()
                    pytest.fail(f"agent exited rc={proc.returncode}:\n"
                                + log_path.read_text(errors="replace")[-4096:])
                if time.monotonic() > deadline:
                    stream.close()
                    proc.kill()
                    pytest.fail("agent never started listening:\n"
                                + log_path.read_text(errors="replace")[-4096:])
                time.sleep(0.05)
        handle = AgentHandle(proc=proc, port=port, log_path=log_path,
                             client=client, stream=stream)
        handles.append(handle)
        return handle

    yield start
    for handle in handles:
        if handle.proc.poll() is None:
            handle.proc.terminate()
            try:
                handle.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                handle.proc.kill()
        handle.client.close()
        handle.stream.close()


# --- op round-trips ---------------------------------------------------------------


def test_ping_reports_engine_and_cache(start_agent):
    agent = start_agent()
    response = agent.client.ping()
    assert response["pong"] is True
    assert response["engine"] == "chess"  # real adapter, not the stub
    assert response["cache"] == {"entries": 0, "cost_s": 0.0}


def test_apply_move_and_extract_result_roundtrip(start_agent):
    agent = start_agent()
    applied = agent.client.apply_move("e2e4")
    assert applied["ply"] == 1
    assert chess.Board(applied["fen"])  # well-formed FEN

    # The runner flow: speculate the reply to a predicted move, then on a hit
    # commit the predicted move and consume the staged prepared reply.
    reply = agent.client.reply_for("e7e5")
    agent.client.apply_move("e7e5")
    agent.client.apply_move(reply["prepared_move"])

    extracted = agent.client.extract_result()
    # The extracted state must pass the benchmark's own authoritative
    # validation (replay + metadata cross-check), mirroring the lossless
    # postcondition the phase-10 gate keeps.
    state = GameState.from_dict(extracted["game"])
    assert state.ply == 3
    assert state.moves == ("e2e4", "e7e5", reply["prepared_move"])
    assert extracted["cache"]["entries"] == 1


def test_reply_for_is_speculative_and_legal(start_agent):
    agent = start_agent()
    reply = agent.client.reply_for("e2e4")
    assert reply["predicted_move"] == "e2e4"
    # PreparedResponse-shaped fields, mirroring src/candidate_worker.py.
    board = chess.Board(reply["position_fen"])
    assert reply["prepared_move"] in (m.uci() for m in board.legal_moves)
    # Speculative: the authoritative game did not advance.
    extracted = agent.client.extract_result()
    assert GameState.from_dict(extracted["game"]).ply == 0


def test_reply_for_deterministic(start_agent):
    agent = start_agent()
    first = agent.client.reply_for("e2e4")
    second = agent.client.reply_for("d2d4")
    third = agent.client.reply_for("e2e4")
    assert first["prepared_move"] == third["prepared_move"]


def test_choose_move_matches_host_engine_and_ponders(start_agent):
    """The guest's choose_move IS the host DetActor: deep search of the
    current position through the cache, then a ponder of the reply position.
    Values must equal src.det_engine's (the cross-mode trajectory oracle);
    only the cache discipline differs from reply_for."""
    from src.det_engine import fen_after, search_reply

    agent = start_agent()
    client = agent.client
    first = client.choose_move()
    start_fen = GameState.initial().fen
    assert first["position_fen"] == start_fen
    assert first["move"] == search_reply(start_fen)
    assert first["cache_hit"] is False
    assert first["ponder_move"] == search_reply(fen_after(start_fen,
                                                        first["move"]))
    assert first["ponder_cache_hit"] is False
    assert client.ping()["cache"]["entries"] == 2
    # Speculative: the game did not advance.
    assert GameState.from_dict(client.extract_result()["game"]).ply == 0

    # Second choose at the same position: search hits (its own entry), the
    # ponder was already built too.
    second = client.choose_move()
    assert second["move"] == first["move"]
    assert second["cache_hit"] is True and second["ponder_cache_hit"] is True
    assert client.ping()["cache"]["entries"] == 2

    # After committing the chosen move, the next choose's search is the
    # ponder's entry: a hit (the ponder-did-its-job invariant the forked
    # children rely on).
    client.apply_move(first["move"])
    third = client.choose_move()
    assert third["cache_hit"] is True
    assert third["move"] == first["ponder_move"]


def test_choose_move_stub_engine(start_agent):
    agent = start_agent({"SPECCHESS_ENGINE": "stub"})
    chosen = agent.client.choose_move()
    # Stub-shaped fabricated moves; the op works without the real engine.
    assert len(chosen["move"]) in (4, 5) and chosen["move"].isalnum()
    assert chosen["cache_hit"] is False
    assert agent.client.ping()["cache"]["entries"] == 2  # search + ponder


def test_delete_file_round_trip(start_agent, tmp_path):
    work = tmp_path / "work"
    agent = start_agent({"SPECCHESS_WORK_DIR": str(work)})
    client = agent.client
    payload = b'{"schema":1}\n'
    client.write_file("prepared_response.json", payload)
    assert client.delete_file("prepared_response.json")["deleted"] is True
    assert not (work / "prepared_response.json").exists()
    # Idempotent: a missing file reports False, never an error.
    assert client.delete_file("prepared_response.json")["deleted"] is False
    with pytest.raises(AgentError):
        client.read_file("prepared_response.json")
    # Path safety matches the other fs ops.
    with pytest.raises(AgentError):
        client.delete_file("../escape")


def test_illegal_move_is_an_agent_error(start_agent):
    agent = start_agent()
    with pytest.raises(AgentError) as excinfo:
        agent.client.reply_for("e9e5")
    assert excinfo.value.error_type == "StateError"


def test_unknown_op_is_an_agent_error(start_agent):
    agent = start_agent()
    with pytest.raises(AgentError) as excinfo:
        agent.client.request("defenestrate")
    assert excinfo.value.error_type == "UnknownOp"


def test_shutdown_exits_the_agent(start_agent):
    agent = start_agent()
    response = agent.client.shutdown()
    assert response["bye"] is True
    assert agent.proc.wait(timeout=5) == 0


def test_stub_engine_when_forced(start_agent):
    agent = start_agent({"SPECCHESS_ENGINE": "stub"})
    assert agent.client.ping()["engine"] == "stub"
    reply = agent.client.reply_for("e2e4")
    assert reply["cache_hit"] is False
    extracted = agent.client.extract_result()
    assert extracted["game"]["initial_fen"] == "stub-start"


# --- framing edge cases ------------------------------------------------------------


def test_split_frame_delivery(start_agent):
    """A frame delivered header-first, body in two pieces, must parse."""
    agent = start_agent()
    agent.client.close()  # the agent serves one connection at a time
    raw = socket.create_connection(("127.0.0.1", agent.port), timeout=5)
    try:
        frame = encode_message({"op": "ping"})
        raw.sendall(frame[:4])                      # length prefix
        time.sleep(0.05)
        raw.sendall(frame[4:10])                    # body, first piece
        time.sleep(0.05)
        raw.sendall(frame[10:])                     # body, rest
        response = decode_message(raw)
        assert response["ok"] is True and response["pong"] is True
    finally:
        raw.close()


def test_two_messages_in_one_buffer(start_agent):
    """Two pipelined frames in a single send must yield two ordered replies."""
    agent = start_agent()
    agent.client.close()  # the agent serves one connection at a time
    raw = socket.create_connection(("127.0.0.1", agent.port), timeout=5)
    try:
        raw.sendall(encode_message({"op": "ping"})
                    + encode_message({"op": "apply_move", "move": "e2e4"}))
        first = decode_message(raw)
        second = decode_message(raw)
        assert first["pong"] is True
        assert second["ok"] is True and second["ply"] == 1
    finally:
        raw.close()


def test_oversized_length_prefix_does_not_crash_agent(start_agent):
    agent = start_agent()
    agent.client.close()  # the agent serves one connection at a time
    raw = socket.create_connection(("127.0.0.1", agent.port), timeout=5)
    raw.sendall(struct.pack("<I", 64 * 1024 * 1024))  # garbage length
    raw.sendall(b"x" * 64)
    raw.close()
    # The agent survives a mangled connection and still serves the next one.
    with VsockClient.over_tcp("127.0.0.1", agent.port, timeout_s=5) as client:
        assert client.ping()["pong"] is True


# --- the value knob: cache-hit vs cache-miss cost -----------------------------------

CACHE_COST = "0.25"


def test_cache_miss_pays_build_cost_hit_does_not(start_agent):
    agent = start_agent({"SPECCHESS_CACHE_COST": CACHE_COST})
    client = agent.client

    miss = client.reply_for("e2e4")
    assert miss["cache_hit"] is False
    assert miss["build_s"] >= 0.2
    assert miss["latency_s"] >= 0.2

    hit = client.reply_for("e2e4")
    assert hit["cache_hit"] is True
    assert hit["build_s"] == 0.0
    assert hit["latency_s"] < 0.15

    # A different position is a fresh miss.
    miss2 = client.reply_for("d2d4")
    assert miss2["cache_hit"] is False
    assert client.ping()["cache"]["entries"] == 2


def test_fresh_agent_process_repays_the_cost(start_agent):
    """The subprocess-rebuild half of the knob: a NEW agent process starts
    with an empty cache and pays the build cost again — what a cgroup
    candidate experiences, in contrast to a forked child inheriting the
    parent's warm cache via memory COW."""
    first = start_agent({"SPECCHESS_CACHE_COST": CACHE_COST})
    assert first.client.reply_for("e2e4")["cache_hit"] is False

    second = start_agent({"SPECCHESS_CACHE_COST": CACHE_COST})
    repaid = second.client.reply_for("e2e4")
    assert repaid["cache_hit"] is False
    assert repaid["build_s"] >= 0.2


# --- guest-fs persistence (SPECCHESS_WORK_DIR): the M3 app contract -------------


def test_work_files_track_the_game_and_match_host_byte_format(start_agent,
                                                              tmp_path):
    """apply_move/reply_for persist game.json + prepared_response.json,
    byte-identical to the host benchmark's GameState/PreparedResponse
    saves — the files whose child-vs-parent delta M3 applies."""
    work = tmp_path / "work"
    agent = start_agent({"SPECCHESS_WORK_DIR": str(work)})
    client = agent.client

    # Startup: sentinel + the initial committed state.
    assert (work / "notes" / "keep.txt").read_text() == \
        "sentinel: main-line file the child never touches\n"
    assert GameState.load(work / "game.json").ply == 0

    client.apply_move("e2e4")
    state = GameState.load(work / "game.json")
    assert state.moves == ("e2e4",)
    # Byte parity with the host contract (GameState.save format).
    expected = tmp_path / "expected.json"
    GameState.initial().apply("e2e4").save(expected)
    assert (work / "game.json").read_bytes() == expected.read_bytes()

    reply = client.reply_for("e7e5")
    assert json.loads((work / "prepared_response.json").read_text()) == {
        "schema": 1, "predicted_move": "e7e5",
        "prepared_move": reply["prepared_move"],
        "position_fen": reply["position_fen"]}


def test_fs_ops_round_trip_and_flush(start_agent, tmp_path):
    """read_file/write_file/flush: the orchestrator's M3 apply channel."""
    work = tmp_path / "work"
    agent = start_agent({"SPECCHESS_WORK_DIR": str(work)})
    client = agent.client

    payload = b'{"schema":1,"predicted_move":"g1f3"}\n'
    written = client.write_file("prepared_response.json", payload)
    assert written["written"] == len(payload)
    assert (work / "prepared_response.json").read_bytes() == payload
    assert client.read_file("prepared_response.json") == payload
    assert client.read_file("notes/keep.txt").startswith(b"sentinel:")
    assert client.flush()["flushed"] is True

    # write_file is atomic (tmp + replace): no leftover staging files.
    assert [p.name for p in work.iterdir() if p.name.startswith(".")] == []


def test_fs_ops_reject_unsafe_paths_and_missing_files(start_agent, tmp_path):
    agent = start_agent({"SPECCHESS_WORK_DIR": str(tmp_path / "work")})
    client = agent.client
    for bad in ("../escape", "/etc/passwd", "notes/../../escape"):
        with pytest.raises(AgentError):
            client.read_file(bad)
        with pytest.raises(AgentError):
            client.write_file(bad, b"x")
    with pytest.raises(AgentError) as excinfo:
        client.read_file("missing.json")
    assert excinfo.value.error_type == "StateError"


def test_fs_ops_unavailable_without_work_dir(start_agent):
    """Memory-only agents (no SPECCHESS_WORK_DIR) reject fs ops loudly."""
    agent = start_agent()
    with pytest.raises(AgentError) as excinfo:
        agent.client.read_file("game.json")
    assert excinfo.value.error_type == "StateError"
