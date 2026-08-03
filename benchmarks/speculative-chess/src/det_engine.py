"""Deterministic search engine shared by the host benchmark and the guest
agent (Phase 10, step 4).

The deterministic comparison modes (``regular-det`` / ``spec-det`` /
``spec-vmfork``) replace the LLM with a reproducible stand-in whose every
value is a pure function of the position, so all three modes commit the exact
same game trajectory and any divergence is a correctness bug, not model
noise. The engine here is the single source of that determinism: the
in-guest agent (``guest/agent.py``) calls :func:`search_reply` from its
``ChessEngine``, and the host-side actors/predictor
(:mod:`src.det_models`) call the same functions, so host and guest provably
play the same moves.

The "search" (mirroring the phase-10 brief: SHA-256 over the FEN over the
legal moves):

* :func:`move_score` -- one SHA-256 digest per (position, move) pair. This
  stands in for the position evaluation: a fixed, position-keyed total
  ordering of the legal moves.
* :func:`search_reply` -- the deep search: the legal move with the maximum
  score. Deterministic, position-keyed, and identical host-side and
  in-guest. The artificial compute cost is NOT here; it lives in
  :class:`SearchCache` (the ``SPECCHESS_CACHE_COST`` knob), which stands in
  for real search effort per evaluated position.
* :func:`shallow_predictions` -- the honest imperfect predictor behind the
  deterministic Speculator: a *lower-precision* evaluation. It quantizes the
  deep score by dropping ``shift`` low bits, so positions whose top moves
  are separated by less than 2**shift resolve differently than the deep
  search (near-ties break by UCI string). ``shift=0`` is a perfect
  predictor; larger shifts disagree more often. Tunable, deterministic, and
  the disagreement is a real function of the position -- hit/miss is never
  scripted.

:class:`SearchCache` is the Phase-10 value knob: an in-memory
position->reply cache whose misses cost ``build_cost_s`` seconds (the
artificial stand-in for search effort). A forked microVM child inherits the
parent's entries via memory COW; a subprocess candidate starts empty and
repays the cost. ``guest/agent.py`` keeps its own inline copy of this class
(the guest file stays self-contained when the bundle lacks the engine
imports); the two copies are byte-identical in behavior -- get_or_build
semantics, stats shape -- and the guest-side tests pin both.

``chess`` is imported INSIDE the functions, not at module level: the guest
agent imports this module unconditionally (for :class:`SearchCache`), and a
module-level ``chess`` import would make the import fail on a bundle without
python-chess, killing the agent's clearly-marked stub-engine fallback.
"""

from __future__ import annotations

import hashlib
import time


class DetSearchError(ValueError):
    """No legal reply exists (the game is over)."""


def move_score(position_fen: str, move_uci: str) -> int:
    """The position-keyed evaluation of one legal move (SHA-256 digest)."""
    digest = hashlib.sha256(f"{position_fen}|{move_uci}".encode("utf-8")).digest()
    return int.from_bytes(digest, "little")


def _legal_moves(position_fen: str) -> list[str]:
    import chess  # function-level: see module docstring

    board = chess.Board(position_fen)
    return [move.uci() for move in board.legal_moves]


def search_reply(position_fen: str) -> str:
    """The deep search: the highest-scoring legal move in ``position_fen``.

    Ties (colliding digests) break toward the larger UCI string; with a
    per-move digest this is a total order, so the result is independent of
    iteration order and identical on any host.
    """
    legal = _legal_moves(position_fen)
    if not legal:
        raise DetSearchError("no legal reply: the game is over")
    return max(legal, key=lambda m: (move_score(position_fen, m), m))


def shallow_predictions(position_fen: str, k: int, shift: int) -> tuple[str, ...]:
    """The coarse (shallower) search: top-``k`` moves by QUANTIZED score.

    Scores are shifted right by ``shift`` bits before ranking, so moves whose
    deep scores agree on all but the low ``shift`` bits are ties for this
    predictor and break by UCI string (larger wins, matching the deep
    tie-break). At ``shift=0`` the top prediction always equals
    :func:`search_reply`; the gate's shift is frozen so the hit rate over the
    scripted game is comfortably inside (0%, 100%).
    """
    legal = _legal_moves(position_fen)
    if not legal:
        raise DetSearchError("no legal reply: the game is over")
    ranked = sorted(
        legal,
        key=lambda m: (move_score(position_fen, m) >> shift, m),
        reverse=True)
    return tuple(ranked[:k])


def fen_after(position_fen: str, move_uci: str) -> str:
    """The position after ``move_uci`` (raises ValueError if illegal)."""
    import chess  # function-level: see module docstring

    board = chess.Board(position_fen)
    board.push(chess.Move.from_uci(move_uci))
    return board.fen()


class SearchCache:
    """In-memory position -> search-result cache; the Phase-10 value knob.

    Entries are keyed by position FEN and cost ``build_cost_s`` seconds to
    BUILD (an artificial stand-in for real search effort). A forked child
    microVM inherits every entry via memory COW; a fresh subprocess starts
    with an empty dict and repays the build cost on each miss. This is a
    behavioral twin of the cache in ``guest/agent.py`` (see module docstring).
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
