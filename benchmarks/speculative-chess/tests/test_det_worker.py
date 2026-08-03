"""Offline tests for the deterministic candidate worker CLI (src/det_worker).

Mirrors test_candidate_worker.py's contract: exactly one CandidateResult JSON
line on stdout, the predicted state + prepared response persisted on the
(root) branch, illegal predictions rejected fail-closed. No daemon, cgroup,
or model involved -- the worker is a plain subprocess with a cold cache.
"""

import json
from pathlib import Path

import pytest

from src.candidate_worker import CandidateResult, PreparedResponse
from src.det_engine import search_reply
from src.det_worker import main
from src.game import GameState


def _seed(root: Path) -> GameState:
    root.mkdir(parents=True, exist_ok=True)
    state = GameState.initial()
    state.save(root / "game.json")
    return state


def test_worker_emits_one_valid_result_line(tmp_path, capsys):
    _seed(tmp_path)
    rc = main(["--root", str(tmp_path), "--predicted-move", "e2e4",
               "--cache-cost-s", "0"])
    assert rc == 0
    records = [ln for ln in capsys.readouterr().out.splitlines() if ln.strip()]
    assert len(records) == 1
    result = CandidateResult(**json.loads(records[0]))
    assert result.predicted_move == "e2e4"

    expected_state = GameState.initial().apply("e2e4")
    assert result.position_fen == expected_state.fen
    # The reply is the deterministic deep search of the predicted position --
    # the same value the guest agent and the vmfork children compute.
    assert result.prepared_move == search_reply(expected_state.fen)

    # The contract files landed on the (root) tree, host byte format.
    assert GameState.load(tmp_path / "game.json") == expected_state
    prepared = PreparedResponse.load(tmp_path / "prepared_response.json")
    prepared.validate_against(expected_state)


def test_worker_rejects_illegal_prediction(tmp_path, capsys):
    _seed(tmp_path)
    rc = main(["--root", str(tmp_path), "--predicted-move", "e9e5",
               "--cache-cost-s", "0"])
    assert rc == 3
    # Nothing was written: game.json is still the initial state and no
    # prepared response was staged.
    assert GameState.load(tmp_path / "game.json") == GameState.initial()
    assert not (tmp_path / "prepared_response.json").exists()


def test_worker_cache_cost_is_paid_cold(tmp_path, capsys):
    _seed(tmp_path)
    rc = main(["--root", str(tmp_path), "--predicted-move", "d2d4",
               "--cache-cost-s", "0.05"])
    assert rc == 0
    result = CandidateResult(**json.loads(capsys.readouterr().out))
    # A fresh worker process starts with an empty cache and repays the build
    # cost -- the subprocess half of the phase-10 comparison.
    assert result.latency_s >= 0.04
