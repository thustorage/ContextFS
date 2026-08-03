"""Offline tests for the deterministic model adapters (src/det_models.py)."""

import time

import chess
import pytest

from src.det_engine import fen_after, search_reply, shallow_predictions
from src.det_models import (DetActor, DetReplyActor, DetSpeculator,
                            GuestActor)
from src.game import GameState, StateError


def _position_after(*moves: str):
    state = GameState.initial()
    for move in moves:
        state = state.apply(move)
    return state.position()


def test_det_actor_plays_the_deep_search_move():
    position = _position_after()
    result = DetActor(0.0).choose_move(position)
    assert result.move == search_reply(position.fen)
    assert result.move in position.legal_moves


def test_det_actor_ponder_warms_the_next_position():
    actor = DetActor(0.0)
    position = _position_after()
    move = actor.choose_move(position).move
    # The ponder searched the post-move position: it is now a cache hit.
    reply_fen = fen_after(position.fen, move)
    _reply, hit, _build = actor.cache.get_or_build(reply_fen,
                                                   lambda: "unrelated")
    assert hit is True
    # Two entries total: the position itself and the pondered reply.
    assert len(actor.cache) == 2


def test_det_actor_cache_cost_is_real_sleep():
    actor = DetActor(0.05)
    started = time.monotonic()
    actor.choose_move(_position_after())
    # First ply: position miss + ponder miss = two build costs.
    assert time.monotonic() - started >= 0.09


def test_det_reply_actor_single_search_no_ponder():
    reply_actor = DetReplyActor(0.0)
    position = _position_after("e2e4")
    result = reply_actor.choose_move(position)
    assert result.move == search_reply(position.fen)
    assert len(reply_actor.cache) == 1  # no ponder entry


def test_det_speculator_matches_shallow_predictions():
    speculator = DetSpeculator(254)
    position = _position_after()
    result = speculator.predict_moves(position, 3)
    assert result.moves == shallow_predictions(position.fen, 3, 254)
    assert len(result.moves) == 3
    # The shallow predictor is real compute: latency is measured, not fixed.
    assert result.latency_s >= 0.0


def test_det_speculator_perfect_at_shift_zero():
    speculator = DetSpeculator(0)
    position = _position_after("e2e4", "e7e5")
    assert speculator.predict_moves(position, 3).moves[0] == search_reply(
        position.fen)


# --- GuestActor ---------------------------------------------------------------


class _FakeClient:
    """Stands in for a VsockClient bound to a guest agent."""

    def __init__(self, response):
        self.response = response
        self.calls = 0

    def choose_move(self):
        self.calls += 1
        return self.response


def test_guest_actor_validates_and_passes_through():
    position = _position_after()
    move = search_reply(position.fen)
    client = _FakeClient({"move": move, "position_fen": position.fen,
                          "latency_s": 0.5})
    actor = GuestActor(lambda: client)
    result = actor.choose_move(position)
    assert result.move == move
    assert result.latency_s == 0.5
    assert client.calls == 1


def test_guest_actor_fails_closed_on_position_divergence():
    position = _position_after()
    other = _position_after("e2e4")
    client = _FakeClient({"move": search_reply(other.fen),
                          "position_fen": other.fen, "latency_s": 0.0})
    with pytest.raises(StateError, match="diverged"):
        GuestActor(lambda: client).choose_move(position)


def test_guest_actor_fails_closed_on_illegal_move():
    position = _position_after()
    client = _FakeClient({"move": "a1a8", "position_fen": position.fen,
                          "latency_s": 0.0})
    with pytest.raises(StateError, match="illegal"):
        GuestActor(lambda: client).choose_move(position)
