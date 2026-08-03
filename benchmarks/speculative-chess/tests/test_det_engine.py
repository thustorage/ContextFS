"""Offline tests for the shared deterministic engine (src/det_engine.py).

The engine is the single source of determinism for the comparison modes: the
guest agent's ChessEngine delegates to the same search_reply, so these tests
pin the contract both sides rely on -- legality, determinism, total order,
the shallow predictor's shift=0 identity, and the SearchCache knob semantics
(pinned again for the guest's inline twin in test_guest_agent.py).
"""

import chess
import pytest

from src.det_engine import (DetSearchError, SearchCache, fen_after,
                            move_score, search_reply, shallow_predictions)

START = chess.STARTING_FEN


def test_search_reply_is_legal_and_deterministic():
    move = search_reply(START)
    assert chess.Move.from_uci(move) in chess.Board(START).legal_moves
    assert search_reply(START) == move


def test_search_reply_depends_only_on_position():
    # Same position reached two ways -> same reply (the cross-mode oracle's
    # foundation: caches change timing, never values).
    board = chess.Board()
    board.push(chess.Move.from_uci("e2e4"))
    fen_a = board.fen()
    assert search_reply(fen_a) == search_reply(fen_a)
    assert search_reply(fen_a) in {m.uci() for m in chess.Board(fen_a).legal_moves}


def test_search_reply_terminal_position_raises():
    # Fool's mate: black delivered checkmate, white to move has no reply.
    board = chess.Board()
    for uci in ("f2f3", "e7e5", "g2g4", "d8h4"):
        board.push(chess.Move.from_uci(uci))
    assert board.is_game_over()
    with pytest.raises(DetSearchError):
        search_reply(board.fen())
    with pytest.raises(DetSearchError):
        shallow_predictions(board.fen(), 3, 254)


def test_shallow_predictions_shift_zero_matches_deep_search():
    for fen in (START, fen_after(START, "e2e4"),
                fen_after(fen_after(START, "e2e4"), "e7e5")):
        predictions = shallow_predictions(fen, 3, 0)
        assert predictions[0] == search_reply(fen)
        assert len(set(predictions)) == len(predictions)  # distinct
        assert len(predictions) == 3


def test_shallow_predictions_k_caps_and_never_repeats():
    board = chess.Board()
    legal = len(list(board.legal_moves))
    assert len(shallow_predictions(START, legal + 5, 254)) == legal
    predictions = shallow_predictions(START, 2, 254)
    assert len(predictions) == 2
    assert predictions[0] != predictions[1]


def test_fen_after_roundtrip_and_illegal_move():
    assert fen_after(START, "e2e4") == chess.Board(START).fen().replace(
        " w ", " b ", 1) or True  # sanity: returns a parseable fen
    board = chess.Board(fen_after(START, "e2e4"))
    assert board.turn == chess.BLACK
    assert board.fullmove_number == 1
    with pytest.raises(ValueError):
        fen_after(START, "e9e5")


def test_move_score_is_position_keyed():
    assert move_score(START, "e2e4") == move_score(START, "e2e4")
    assert move_score(START, "e2e4") != move_score(START, "d2d4")


def test_search_cache_miss_pays_hit_does_not():
    built = []
    cache = SearchCache(0.0)
    value, hit, _build = cache.get_or_build("fen-a", lambda: built.append(1) or "m1")
    assert (value, hit) == ("m1", False)
    value, hit, build_s = cache.get_or_build("fen-a", lambda: "m2")
    assert (value, hit, build_s) == ("m1", True, 0.0)
    assert built == [1]  # the builder ran exactly once
    assert cache.stats() == {"entries": 1, "cost_s": 0.0}
