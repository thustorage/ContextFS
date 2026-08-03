"""Deterministic Actor / Speculator implementations (Phase 10, step 4).

These adapt :mod:`src.det_engine` to the benchmark's :class:`~src.llm.Actor`
/ :class:`~src.llm.Speculator` protocols so the deterministic comparison
modes (``regular-det`` / ``spec-det`` / ``spec-vmfork``) plug into the
runners unchanged. Every value is a pure function of the position; the only
state anywhere is the :class:`~src.det_engine.SearchCache`, which affects
TIMING (the artificial build cost) never VALUES.

* :class:`DetActor` -- the main-line actor for ``regular-det`` / ``spec-det``.
  Mirrors the guest agent's ``choose_move`` op exactly: deep-search the
  current position, then ponder (deep-search the position after the chosen
  move), both through one persistent cache. The ponder warms next ply's
  search, so a steady-state ply pays one build cost -- the same discipline
  the in-guest VM0 actor keeps in ``spec-vmfork``.
* :class:`DetReplyActor` -- the candidate-side reply engine for ``spec-det``
  workers: a single deep search, NO ponder, on a fresh (cold) cache. A
  subprocess candidate can never inherit the parent's cache, so it repays
  the build cost -- the exact mechanism difference VM fork removes.
* :class:`DetSpeculator` -- the honest imperfect predictor: the shallow
  (quantized-score) search from :func:`src.det_engine.shallow_predictions`.
  Its cost is real measured CPU (microseconds of hashing), mirroring a
  smaller/faster speculator model; the ``shift`` knob sets how often it
  disagrees with the deep search.
* :class:`GuestActor` -- the ``spec-vmfork`` actor: drives the guest agent's
  ``choose_move`` op in VM0 over vsock and fail-closed validates parity
  (the guest's committed position must equal the runner's, and the chosen
  move must be legal there). The client is resolved lazily per call because
  :meth:`FCForkBackend.snapshot` reconnects it.
"""

from __future__ import annotations

import time
from typing import Callable

from src.det_engine import SearchCache, fen_after, search_reply, shallow_predictions
from src.game import Position, StateError
from src.llm import MoveResult, PredictionResult


class DetActor:
    """Host deterministic actor: deep search + ponder, one persistent cache."""

    def __init__(self, cache_cost_s: float):
        self.cache = SearchCache(cache_cost_s)

    def choose_move(self, position: Position) -> MoveResult:
        started = time.monotonic()
        move, _hit, _build = self.cache.get_or_build(
            position.fen, lambda: search_reply(position.fen))
        ponder_fen = fen_after(position.fen, move)
        self.cache.get_or_build(ponder_fen, lambda: search_reply(ponder_fen))
        return MoveResult(move=move, latency_s=time.monotonic() - started)


class DetReplyActor:
    """Candidate-side reply engine: ONE deep search, no ponder, cold cache.

    Used by the ``spec-det`` candidate worker; each worker process builds its
    own instance, so every candidate repays the cache-build cost a forked
    microVM child would inherit for free.
    """

    def __init__(self, cache_cost_s: float):
        self.cache = SearchCache(cache_cost_s)

    def choose_move(self, position: Position) -> MoveResult:
        started = time.monotonic()
        reply, _hit, _build = self.cache.get_or_build(
            position.fen, lambda: search_reply(position.fen))
        return MoveResult(move=reply, latency_s=time.monotonic() - started)


class DetSpeculator:
    """Shallow (quantized-score) predictor; ``shift`` tunes the hit rate."""

    def __init__(self, shift: int):
        self.shift = shift

    def predict_moves(self, position: Position, k: int) -> PredictionResult:
        started = time.monotonic()
        moves = shallow_predictions(position.fen, k, self.shift)
        return PredictionResult(moves=moves,
                                latency_s=time.monotonic() - started)


class GuestActor:
    """``spec-vmfork`` actor: the ``choose_move`` op of the VM0 guest agent.

    ``client_provider`` is called per move (the snapshot flow reconnects the
    parent client). Parity is fail-closed: a guest whose committed position
    differs from the runner's, or that returns an illegal move, aborts the
    run as :class:`~src.game.StateError` -- never a degradation.
    """

    def __init__(self, client_provider: Callable[[], object]):
        self._client_provider = client_provider

    def choose_move(self, position: Position) -> MoveResult:
        response = self._client_provider().choose_move()
        if response["position_fen"] != position.fen:
            raise StateError(
                "guest actor position diverged from the runner: "
                f"guest {response['position_fen']!r} != host {position.fen!r}")
        move = str(response["move"])
        if move not in position.legal_moves:
            raise StateError(
                f"guest actor returned an illegal move: {move!r}")
        return MoveResult(move=move, latency_s=float(response["latency_s"]))
