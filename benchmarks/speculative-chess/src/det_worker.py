"""Deterministic candidate worker for ``spec-det`` (Phase 10, step 4).

The ``spec-det`` counterpart of :mod:`src.candidate_worker`: same lifecycle
(per-candidate cgroup routed onto a private AgentVFS branch, same
``run_candidate`` contract, same single-line ``CandidateResult`` JSON on
stdout), but the opposing "actor" is :class:`~src.det_models.DetReplyActor`
-- the deterministic deep search with the cache-cost knob instead of an LLM
call. Each worker process builds a FRESH cold cache, so every candidate
repays the build cost a forked microVM child inherits for free via memory
COW; that asymmetry is the comparison the phase-10 gate isolates.
"""

import argparse
import json
import sys
from dataclasses import asdict
from pathlib import Path
from typing import Optional

from src.candidate_worker import run_candidate
from src.det_models import DetReplyActor
from src.game import StateError


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        prog="det_worker", description=__doc__)
    parser.add_argument("--root", required=True)
    parser.add_argument("--predicted-move", required=True)
    parser.add_argument("--cache-cost-s", type=float, required=True,
                        help="SPECCHESS_CACHE_COST equivalent: artificial "
                             "seconds paid per cold-cache search")
    args = parser.parse_args(argv)

    try:
        result = run_candidate(Path(args.root), args.predicted_move,
                               DetReplyActor(args.cache_cost_s))
    except StateError as exc:
        sys.stderr.write(f"det worker: state error: {exc}\n")
        return 3

    sys.stdout.write(json.dumps(asdict(result)) + "\n")
    sys.stdout.flush()
    return 0


if __name__ == "__main__":  # pragma: no cover - exercised by the runner
    sys.exit(main())
