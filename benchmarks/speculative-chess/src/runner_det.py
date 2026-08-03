"""The deterministic-mode speculative runner and its candidate backends
(Phase 10, step 4).

:func:`run_det` plays the same bounded per-ply speculation game as
:func:`src.runner_spec.run_spec` — same race shape, same hit/miss/prepared
lifecycle, same :class:`~src.metrics.StepRecord` rows and lossless
postcondition — but the *candidate isolation mechanism* is abstracted behind
a small backend interface so the two deterministic modes differ ONLY in how
a candidate is isolated:

* :class:`CgroupDetBackend` (``spec-det``) — today's mechanism: per-candidate
  cgroup routed onto a private AgentVFS fs-branch, a subprocess worker
  (:mod:`src.det_worker`) with a cold cache. This backend deliberately
  re-uses the real machinery unchanged: :class:`~src.agentvfs.AgentVFS`,
  :class:`~src.candidate_worker.CandidateFactory`,
  :class:`~src.verifier.Verifier`, and runner_spec's own
  :func:`require_cleanup` / :func:`consume_prepared`.
* :class:`VmforkDetBackend` (``spec-vmfork``) — per-ply the candidates are
  forked child microVMs: actor move chosen in VM0 (``choose_move`` op,
  deep search + ponder), ``snapshot()``, ``fork()`` the predicted branches,
  each child ``reply_for`` + ``apply_move`` its prediction, on a hit the
  winner's ``game.json`` + ``prepared_response.json`` are extracted over
  vsock and M3-applied into VM0's live mount, then an apisock checkpoint
  moves the head; losers are ``discard()``ed.

Two documented mechanism differences fall out of the physics and are part of
what the gate measures (not hidden):

* ``needs_actor_before_launch`` — a cgroup candidate can launch WHILE the
  actor is still thinking (the LLM-mode overlap); a microVM child forks from
  a snapshot, and snapshotting requires the guest quiescent, so the actor's
  ``choose_move`` must complete first. The vmfork window's speculative
  compute is serialized after the actor's think; what makes a hit cheap
  anyway is the ponder entry the child inherits via memory COW.
* ``latency_s`` convention in :meth:`VmforkDetBackend.collect` — a cache-HIT
  child paid ~0 for its reply, so reporting the paid time would understate
  what speculation saved. The convention: a hit child reports the entry's
  AVOIDED build cost (what a cold candidate would have paid, i.e. the
  cache's configured cost_s); a miss child reports its paid build_s. The raw
  values (``cache_hit``/``build_s``/``reply_latency_s``) are recorded per
  candidate in ``candidates.csv`` alongside.

Per-candidate telemetry (spin-up cost, ``fork_ms``, per-ply ``snapshot_ms``,
fs divergence bytes, memory-served bytes from the memsnap serve logs) is
collected in ``candidate_rows`` and written to ``results/candidates.csv``;
summaries land in ``totals.csv`` via the meta dict.
"""

from __future__ import annotations

import csv
import json
import re
import time
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from dataclasses import dataclass
from pathlib import Path

from src.agentvfs import AgentVFS, VerbRecord
from src.candidate_worker import (CandidateResult, CleanupError,
                                  PreparedResponse, CandidateWorkError)
from src.game import GameState, StateError, replay
from src.llm import Actor, Speculator
from src.metrics import (RunConfig, RunOutcome, StepRecord, compute_totals,
                         write_results)
from src.runner_spec import (_capture_call, _resolve_actor,
                             _resolve_speculator, consume_prepared,
                             require_cleanup)
from src.verifier import Verifier

# candidates.csv column order (fixed, self-documenting; empty string for
# fields a mechanism does not produce).
CANDIDATES_HEADER: tuple[str, ...] = (
    "ply", "index", "mechanism", "candidate_id", "predicted_move",
    "outcome", "spinup_ms", "snapshot_ms", "daemons_ms", "fork_ms",
    "cache_hit", "build_s", "reply_latency_s", "prepared_move",
    "divergence_bytes", "mem_served_bytes",
)


@dataclass
class DetCandidate:
    """One launched speculative candidate, either mechanism.

    ``handle`` is the mechanism's own object (a
    :class:`~src.candidate_worker.CandidateAttempt` for cgroup, a
    :class:`~src.vmfork.fc_backend.ChildHandle` for vmfork); ``row`` is the
    candidates.csv row, mutated as the lifecycle produces values.
    """
    index: int
    predicted_move: str
    handle: object
    row: dict
    winner_game: dict | None = None
    winner_files: dict | None = None


def _du_bytes(path: Path) -> int:
    import subprocess
    out = subprocess.run(["du", "-sb", str(path)], capture_output=True,
                         text=True)
    return int(out.stdout.split()[0]) if out.returncode == 0 and out.stdout else 0


# --- cgroup backend (spec-det): today's subprocess-on-a-branch mechanism -------


class CgroupDetBackend:
    """``spec-det`` candidate backend over the landed cgroup/fs-branch stack.

    Method bodies mirror run_spec's ordering step for step (create ->
    base-verify -> launch; siblings cleaned before the merge; winner cleaned
    after; cleanup/main-unchanged postconditions at the same points) so the
    deterministic mode exercises the same lifecycle the LLM ``spec`` mode
    does, with only the worker command and the actor swapped.
    """

    needs_actor_before_launch = False
    MECHANISM = "cgroup-subprocess"

    def __init__(self, *, avfs: AgentVFS, mount: Path, verifier: Verifier,
                 factory, results_dir: Path):
        self.avfs = avfs
        self.mount = Path(mount)
        self.verifier = verifier
        self.factory = factory
        self.results_dir = Path(results_dir)
        self.candidate_rows: list[dict] = []
        self._live: list = []  # CandidateAttempts not yet cleaned (run_spec's `live`)

    @property
    def verbs(self) -> list[VerbRecord]:
        return self.avfs.verbs

    @property
    def verification_failures(self) -> int:
        return self.verifier.failures

    def start(self) -> GameState:
        self.avfs.checkpoint("chess-initial", step=-1)
        self.verifier.snapshot_main()
        return GameState.load(self.mount / "game.json")

    def has_prepared(self) -> bool:
        return (self.mount / "prepared_response.json").exists()

    def consume_prepared(self, ply: int) -> str:
        move = consume_prepared(self.mount)
        self.avfs.checkpoint(f"chess-ply-{ply}", step=ply)
        self.verifier.snapshot_main()  # re-baseline after main mutated
        return move

    def launch_candidates(self, ply: int,
                          predictions: tuple[str, ...]) -> tuple[list[DetCandidate], int]:
        launched: list[DetCandidate] = []
        failures = 0
        for idx, pmv in enumerate(predictions):
            attempt = None
            spinup_t0 = time.monotonic()
            try:
                attempt = self.factory.create(step=ply, index=idx,
                                              predicted_move=pmv)
                # Append BEFORE base-verify/launch so a verifier or work
                # exception cannot leak the attempt from cleanup (run_spec).
                self._live.append(attempt)
                self.verifier.check_candidate_base(attempt)
                attempt.launch()
                row = {"ply": ply, "index": idx, "mechanism": self.MECHANISM,
                       "candidate_id": attempt.branch,
                       "predicted_move": pmv, "outcome": "launched",
                       "spinup_ms": (time.monotonic() - spinup_t0) * 1000.0,
                       "snapshot_ms": "", "daemons_ms": "", "fork_ms": "",
                       "cache_hit": "", "build_s": "", "reply_latency_s": "",
                       "prepared_move": "", "divergence_bytes": "",
                       "mem_served_bytes": ""}
                self.candidate_rows.append(row)
                launched.append(DetCandidate(idx, pmv, attempt, row))
            except CandidateWorkError:
                # Candidate-local failure (run_spec's taxonomy): clean the
                # returned attempt if any, count it, keep healthy siblings.
                # A CleanupError from create's own failed cleanup propagates
                # fail-closed.
                if attempt is not None:
                    require_cleanup([attempt])
                    if attempt in self._live:
                        self._live.remove(attempt)
                failures += 1
        self.verifier.check_main_unchanged()
        return launched, failures

    def collect(self, cand: DetCandidate, timeout_s: float) -> CandidateResult:
        result = cand.handle.collect(timeout_s)  # CandidateWorkError propagates
        # Post-collect postconditions at the same point run_spec runs them.
        self.verifier.check_candidate(cand.handle, result)
        cand.row["reply_latency_s"] = result.latency_s
        cand.row["prepared_move"] = result.prepared_move
        return result

    def merge_hit(self, match: DetCandidate, siblings: list[DetCandidate],
                  ply: int) -> None:
        cleaned_attempts = [c.handle for c in [match, *siblings]]
        store_before = self.avfs.store_bytes()
        if siblings:
            require_cleanup([c.handle for c in siblings])
            for sib in siblings:
                if sib.handle in self._live:
                    self._live.remove(sib.handle)
                sib.row["outcome"] = "discarded-sibling"
        self.verifier.check_main_unchanged()
        self.avfs.branch_merge(match.handle.branch, into="main", step=ply)
        self.verifier.check_hit_merge(match.handle)
        # Divergence: main-store growth across the merge (net bytes the
        # speculation committed; loser branches were deleted before this).
        match.row["divergence_bytes"] = self.avfs.store_bytes() - store_before
        require_cleanup([match.handle])
        if match.handle in self._live:
            self._live.remove(match.handle)
        match.row["outcome"] = "merged-winner"
        self.verifier.check_cleanup(
            cleaned_attempts, [a.branch for a in cleaned_attempts])
        self.verifier.snapshot_main()  # re-baseline after the merge

    def discard_all(self, cands: list[DetCandidate]) -> None:
        cleaned = list(self._live)
        require_cleanup(self._live)  # clears self._live
        self.verifier.check_cleanup(cleaned, [a.branch for a in cleaned])
        self.verifier.check_main_unchanged()
        for cand in cands:
            cand.row["outcome"] = "discarded-miss"

    def commit_actor_move(self, ply: int, move: str) -> None:
        state = GameState.load(self.mount / "game.json").apply(move)
        state.save(self.mount / "game.json")
        self.avfs.checkpoint(f"chess-ply-{ply}", step=ply)
        self.verifier.snapshot_main()  # re-baseline after the sequential commit

    def abort(self) -> None:
        """run_spec's outer-handler semantics: retry cleanup for every live
        attempt, raise :class:`CleanupError` only for survivors."""
        leftover = [attempt for attempt in self._live if not attempt.cleanup()]
        if leftover:
            names = ", ".join(attempt.branch for attempt in leftover)
            raise CleanupError("candidate cleanup failed: " + names)

    def close(self) -> None:
        # The daemon itself is torn down by the CLI's finally (stop_daemon);
        # candidates must already be gone. Fail closed on stragglers.
        self.abort()


# --- vmfork backend (spec-vmfork): forked child microVMs -------------------------


class VmforkDetBackend:
    """``spec-vmfork`` candidate backend over :class:`FCForkBackend`.

    Per speculation window: ``snapshot()`` VM0 (the actor's choose has
    completed — see module docstring), ``fork()`` one child per prediction,
    every child ``reply_for`` + ``apply_move`` its predicted move
    (concurrently; all joined so per-candidate telemetry is complete), then
    on a hit the winner's contract files are M3-applied into VM0 and
    checkpointed; losers (or all, on a miss) are ``discard()``ed. Child
    divergence (fs store bytes, memory-served bytes from the memsnap serve
    log) is measured at discard time.
    """

    needs_actor_before_launch = True
    MECHANISM = "vmfork-child"

    def __init__(self, *, fc_backend, results_dir: Path, echo=print):
        from src.det_models import GuestActor

        self.fc = fc_backend
        self.results_dir = Path(results_dir)
        self.echo = echo
        self.verbs: list[VerbRecord] = []
        self.candidate_rows: list[dict] = []
        self._children: dict[str, object] = {}  # live ChildHandles by child_id
        self._prepared: PreparedResponse | None = None
        self._committed: list[str] = []
        self.verification_failures = 0
        self.actor = GuestActor(lambda: self.fc.client)

    # --- helpers ---------------------------------------------------------------

    def _log(self, msg: str) -> None:
        self.echo(f"[vmfork-backend] {msg}")

    def _checkpoint(self, step: int) -> str:
        t0 = time.perf_counter_ns()
        status = "ok"
        try:
            return self.fc.parent_checkpoint()
        except Exception:
            status = "error"
            raise
        finally:
            latency_us = (time.perf_counter_ns() - t0) // 1000
            self.verbs.append(VerbRecord("checkpoint", step, latency_us,
                                         status, _du_bytes(self.fc.parent_store)))

    def _guest_state(self) -> GameState:
        """The guest's committed state, validated by the host's own replay."""
        return GameState.from_dict(self.fc.client.extract_result()["game"])

    def _require_parity(self) -> None:
        """Fail closed unless the guest's move list is exactly ours."""
        game = self._guest_state()
        if list(game.moves) != self._committed:
            raise StateError(
                "guest committed trajectory diverged from the runner: "
                f"guest {list(game.moves)} != host {self._committed}")

    def _served_bytes(self, child_id: str) -> int | None:
        """Total bytes the child's memsnap serve pushed (log line at exit)."""
        log = self.fc.work_dir / f"serve-{child_id}.log"
        try:
            text = log.read_text(errors="replace")
        except OSError:
            return None
        match = re.search(r"^SERVED faults=\d+ pages=\d+ bytes=(\d+)",
                          text, re.MULTILINE)
        return int(match.group(1)) if match else None

    def _discard_child(self, cand: DetCandidate, outcome: str) -> None:
        handle = cand.handle
        # fs divergence BEFORE discard removes the store; memory-served bytes
        # AFTER (the serve's SERVED line is written on its SIGTERM exit).
        cand.row["divergence_bytes"] = _du_bytes(handle.store_dir)
        self.fc.discard(handle)
        self._children.pop(handle.child_id, None)
        served = self._served_bytes(handle.child_id)
        cand.row["mem_served_bytes"] = served if served is not None else ""
        cand.row["outcome"] = outcome

    # --- lifecycle ---------------------------------------------------------------

    def start(self) -> GameState:
        self.fc.start_parent()
        state = self._guest_state()
        self._committed = list(state.moves)
        self._checkpoint(step=-1)  # chess-initial boundary (run_spec parity)
        return state

    def has_prepared(self) -> bool:
        return self._prepared is not None

    def consume_prepared(self, ply: int) -> str:
        prep = self._prepared
        if prep is None:
            raise StateError("no prepared response staged")
        state = self._guest_state()
        prep.validate_against(state)  # StateError fail-closed
        self.fc.client.apply_move(prep.prepared_move)
        deleted = self.fc.client.delete_file("prepared_response.json")
        if not deleted["deleted"]:
            raise StateError("staged prepared_response.json missing in guest")
        self._checkpoint(step=ply)
        self._committed.append(prep.prepared_move)
        self._require_parity()
        self._prepared = None
        return prep.prepared_move

    def launch_candidates(self, ply: int,
                          predictions: tuple[str, ...]) -> tuple[list[DetCandidate], int]:
        snap_t0 = time.monotonic()
        self.fc.snapshot()
        snapshot_ms = (time.monotonic() - snap_t0) * 1000.0
        self.verbs.append(VerbRecord("snapshot", ply, int(snapshot_ms * 1000),
                                     "ok", _du_bytes(self.fc.parent_store)))
        child_ids = [f"p{ply}c{idx}" for idx in range(len(predictions))]
        handles = self.fc.fork(child_ids)
        candidates: list[DetCandidate] = []
        for idx, (handle, pmv) in enumerate(zip(handles, predictions)):
            self._children[handle.child_id] = handle
            row = {"ply": ply, "index": idx, "mechanism": self.MECHANISM,
                   "candidate_id": handle.child_id, "predicted_move": pmv,
                   "outcome": "launched",
                   "spinup_ms": (self.fc.timings[f"daemons_{handle.child_id}_ms"]
                                 + handle.fork_ms),
                   "snapshot_ms": snapshot_ms,
                   "daemons_ms": self.fc.timings[f"daemons_{handle.child_id}_ms"],
                   "fork_ms": handle.fork_ms,
                   "cache_hit": "", "build_s": "", "reply_latency_s": "",
                   "prepared_move": "", "divergence_bytes": "",
                   "mem_served_bytes": ""}
            self.candidate_rows.append(row)
            candidates.append(DetCandidate(idx, pmv, handle, row))
        # Each child speculates on its OWN predicted move, blind: reply_for
        # (stage the prepared reply) + apply_move (commit the prediction).
        # Concurrent across children (independent vsock connections); all
        # joined so the telemetry is complete and no child is mid-op at
        # discard. A child failure here is a correctness error (fail closed),
        # not a degradable candidate failure.
        with ThreadPoolExecutor(max_workers=len(candidates)) as pool:
            futures = [pool.submit(self._speculate, cand) for cand in candidates]
            for future in futures:
                future.result()
        return candidates, 0

    def _speculate(self, cand: DetCandidate) -> None:
        handle = cand.handle
        reply = handle.client.reply_for(cand.predicted_move)
        handle.client.apply_move(cand.predicted_move)
        cand.row["cache_hit"] = reply["cache_hit"]
        cand.row["build_s"] = round(reply["build_s"], 6)
        cand.row["reply_latency_s"] = round(reply["latency_s"], 6)
        cand.row["prepared_move"] = reply["prepared_move"]

    def collect(self, cand: DetCandidate, timeout_s: float) -> CandidateResult:
        handle = cand.handle
        # Validate the child committed exactly main + its prediction
        # (the cgroup path's verifier.check_candidate equivalent).
        expected = self._guest_state().apply(cand.predicted_move)
        got = GameState.from_dict(handle.client.extract_result()["game"])
        if got != expected:
            raise StateError(
                f"candidate {handle.child_id} state is not main + "
                f"{cand.predicted_move}: fen {got.fen!r} != {expected.fen!r}")
        wfiles = {p: handle.client.read_file(p)
                  for p in ("game.json", "prepared_response.json")}
        prepared = PreparedResponse.from_dict(
            json.loads(wfiles["prepared_response.json"]))
        prepared.validate_against(got)
        cand.winner_game = got.to_dict()
        cand.winner_files = wfiles
        # latency convention (module docstring): a cache-hit child reports
        # the AVOIDED build cost (the cache's configured cost_s — what a cold
        # candidate paid for the same reply); a miss child reports paid time.
        cost_s = float(handle.client.ping()["cache"]["cost_s"])
        latency_s = cost_s if cand.row["cache_hit"] else float(cand.row["build_s"])
        return CandidateResult(predicted_move=cand.predicted_move,
                               prepared_move=prepared.prepared_move,
                               position_fen=prepared.position_fen,
                               latency_s=latency_s)

    def merge_hit(self, match: DetCandidate, siblings: list[DetCandidate],
                  ply: int) -> None:
        # Siblings discarded before the merge (run_spec's ordering).
        for sib in siblings:
            self._discard_child(sib, "discarded-sibling")
        if match.winner_files is None or match.winner_game is None:
            raise StateError("merge_hit before collect extracted the winner")
        parent = self.fc.client
        parent.apply_move(match.predicted_move)  # == the actor's actual move
        for path, data in match.winner_files.items():
            parent.write_file(path, data)
        parent.flush()
        self._checkpoint(step=ply)
        self._committed.append(match.predicted_move)
        self._require_parity()
        # The merged parent must equal the winner's game byte-for-byte in
        # state terms (the e2e merge proof, per hit).
        if self._guest_state().to_dict() != match.winner_game:
            raise StateError("merged parent state != winner child state")
        self._prepared = PreparedResponse.from_dict(
            json.loads(match.winner_files["prepared_response.json"]))
        self._discard_child(match, "merged-winner")

    def discard_all(self, cands: list[DetCandidate]) -> None:
        for cand in cands:
            self._discard_child(cand, "discarded-miss")

    def commit_actor_move(self, ply: int, move: str) -> None:
        self.fc.client.apply_move(move)
        self._checkpoint(step=ply)
        self._committed.append(move)
        self._require_parity()

    def abort(self) -> None:
        leftover = []
        for cand_id, handle in list(self._children.items()):
            try:
                self.fc.discard(handle)
            except Exception:
                leftover.append(cand_id)
            finally:
                self._children.pop(cand_id, None)
        if leftover:
            raise CleanupError("vmfork candidate cleanup failed: "
                               + ", ".join(leftover))

    def close(self) -> None:
        self.abort()
        self.fc.stop_all()
        strays = self.fc.stray_processes()
        if strays:
            raise CleanupError(
                f"stray processes after stop_all: {strays}")


# --- the runner ------------------------------------------------------------------


def _prepared_step(ply: int, move: str) -> StepRecord:
    return StepRecord(
        ply=ply, source="prepared", actor_latency_s=0.0, spec_latency_s=0.0,
        predictions="", predicted_hit=False, prelaunched_hit=False,
        hit_idx=None, window_missed=False, candidate_failures=0,
        head_start_s=0.0, latency_saved_s=0.0, missed_window_wait_s=0.0,
        actor_tokens_in=0, actor_tokens_out=0, spec_tokens_in=0,
        spec_tokens_out=0, committed_move=move)


def run_det(actor: Actor, speculator: Speculator, cfg: RunConfig, backend,
            *, mode: str, meta: dict) -> RunOutcome:
    """Play a deterministic speculative game; see the module docstring.

    Mirrors run_spec's per-ply structure (race -> window -> hit/miss ->
    prepared consumption -> lossless postcondition) with the candidate
    mechanism delegated to ``backend``. ``meta`` leads the totals dict
    (mode, engine, det knobs); mechanism summaries are appended after
    :func:`compute_totals`.
    """
    results_dir = Path(cfg.results_dir)
    started = time.perf_counter()

    state = backend.start()
    steps: list[StepRecord] = []
    committed: list[str] = list(state.moves)

    try:
        for ply in range(state.ply, cfg.max_plies):
            if state.result != "*":
                break

            # Consume a prepared reply staged by a prior ply's hit (run_spec).
            if backend.has_prepared():
                move = backend.consume_prepared(ply)
                state = state.apply(move)
                committed.append(move)
                steps.append(_prepared_step(ply, move))
                continue

            position = state.position()
            window_missed = False
            head_start_s = 0.0
            missed_window_wait_s = 0.0
            predictions: tuple[str, ...] = ()
            spec_latency = 0.0
            candidate_failures = 0
            launched: list[DetCandidate] = []

            # --- one bounded per-ply race (run_spec's shape) ---
            with ThreadPoolExecutor(max_workers=2) as pool:
                actor_future = pool.submit(
                    _capture_call, actor.choose_move, position)
                spec_future = pool.submit(
                    _capture_call, speculator.predict_moves, position, cfg.k)
                done, _not_done = wait(
                    {actor_future, spec_future},
                    return_when=FIRST_COMPLETED)
                actor_outcome = (actor_future.result()
                                 if actor_future in done else None)
                spec_outcome = (spec_future.result()
                                if spec_future in done else None)
                if actor_outcome is not None and spec_outcome is not None:
                    spec_won = (spec_outcome.completed_at
                                < actor_outcome.completed_at)
                else:
                    spec_won = spec_outcome is not None

                if spec_won:
                    assert spec_outcome is not None
                    spec_done_at = spec_outcome.completed_at
                    (predictions, spec_latency, _sin,
                     _sout) = _resolve_speculator(
                        spec_outcome, ply, results_dir)
                    predictions = predictions[:cfg.k]
                    if backend.needs_actor_before_launch:
                        # vmfork: snapshotting needs a quiescent guest, so the
                        # actor's choose must land before the fork window
                        # opens (the overlap the cgroup path gets for free is
                        # physically unavailable here — measured, not hidden).
                        if actor_outcome is None:
                            actor_outcome = actor_future.result()
                    launched, candidate_failures = backend.launch_candidates(
                        ply, predictions[:cfg.k_launch])
                    if actor_outcome is None:
                        actor_outcome = actor_future.result()
                    actor_move_result = _resolve_actor(
                        actor_outcome, ply, results_dir)
                    actor_done_at = actor_outcome.completed_at
                    head_start_s = max(0.0, actor_done_at - spec_done_at)
                else:
                    # Actor finished first: window missed (structural; the
                    # deterministic speculator never loses in practice, but
                    # the path stays identical to run_spec's).
                    if actor_outcome is None:
                        actor_outcome = actor_future.result()
                    actor_done_at = actor_outcome.completed_at
                    window_missed = True
                    actor_move_result = _resolve_actor(
                        actor_outcome, ply, results_dir)

            actor_move = actor_move_result.move

            if window_missed:
                if spec_outcome is None:
                    spec_outcome = spec_future.result()
                spec_done_at = spec_outcome.completed_at
                missed_window_wait_s = max(0.0,
                                           spec_done_at - actor_done_at)
                (predictions, spec_latency, _sin,
                 _sout) = _resolve_speculator(spec_outcome, ply, results_dir)
                predictions = predictions[:cfg.k]

            predicted_hit = actor_move in predictions
            prelaunched_hit = False
            hit_idx = None
            latency_saved_s = 0.0

            match = None
            for cand in launched:
                if cand.predicted_move == actor_move:
                    match = cand
                    hit_idx = predictions.index(actor_move)
                    break

            if match is not None and predicted_hit:
                cand_result = None
                try:
                    cand_result = backend.collect(
                        match, cfg.candidate_timeout_s)
                except CandidateWorkError:
                    cand_result = None
                    candidate_failures += 1

                if cand_result is not None:
                    siblings = [c for c in launched if c is not match]
                    backend.merge_hit(match, siblings, ply)
                    # run_spec's bound: the winner's prepared reply is "free"
                    # only up to the smaller of its own work cost and the
                    # head start the speculator bought.
                    latency_saved_s = min(cand_result.latency_s, head_start_s)
                    state = state.apply(actor_move)
                    committed.append(actor_move)
                    prelaunched_hit = True
                    steps.append(StepRecord(
                        ply=ply, source="spec",
                        actor_latency_s=actor_move_result.latency_s,
                        spec_latency_s=spec_latency,
                        predictions=",".join(predictions),
                        predicted_hit=True, prelaunched_hit=True,
                        hit_idx=hit_idx, window_missed=False,
                        candidate_failures=candidate_failures,
                        head_start_s=head_start_s,
                        latency_saved_s=latency_saved_s,
                        missed_window_wait_s=0.0,
                        actor_tokens_in=0, actor_tokens_out=0,
                        spec_tokens_in=0, spec_tokens_out=0,
                        committed_move=actor_move,
                        candidate_token_usage_unknown=max(
                            0, len(launched) - 1)))
                    continue

            # --- miss path (no match, unhealthy match, or window missed) ---
            backend.discard_all(launched)
            backend.commit_actor_move(ply, actor_move)
            state = state.apply(actor_move)
            committed.append(actor_move)
            steps.append(StepRecord(
                ply=ply, source="actor",
                actor_latency_s=actor_move_result.latency_s,
                spec_latency_s=spec_latency,
                predictions=",".join(predictions),
                predicted_hit=predicted_hit, prelaunched_hit=False,
                hit_idx=None, window_missed=window_missed,
                candidate_failures=candidate_failures,
                head_start_s=head_start_s, latency_saved_s=0.0,
                missed_window_wait_s=missed_window_wait_s,
                actor_tokens_in=0, actor_tokens_out=0,
                spec_tokens_in=0, spec_tokens_out=0,
                committed_move=actor_move,
                candidate_token_usage_unknown=len(launched)))
    except BaseException as original:
        # run_spec's outer-handler semantics: clean every live candidate,
        # then re-raise the original correctness error.
        try:
            backend.abort()
        except CleanupError as cleanup:
            raise original from cleanup
        raise

    wall_s = time.perf_counter() - started

    # Lossless postcondition (run_spec parity): replay the committed moves
    # from the initial fen and require exact equality with the final state.
    replayed = replay(state.initial_fen, committed)
    if replayed != state:
        raise RuntimeError(
            "deterministic runner lossless check failed: "
            f"replayed fen {replayed.fen!r} != state fen {state.fen!r}")

    totals = compute_totals(
        steps, backend.verbs, wall_s, dict(meta),
        verification_failures=backend.verification_failures)
    _append_mechanism_totals(totals, backend)
    write_results(results_dir, steps, backend.verbs, totals, state)
    _write_candidates(results_dir, backend.candidate_rows)

    return RunOutcome(
        state=state,
        steps=tuple(steps),
        wall_s=wall_s,
        committed_moves=tuple(committed),
        totals=totals,
    )


def _append_mechanism_totals(totals: dict, backend) -> None:
    """Mechanism summaries from the per-candidate rows (appended after
    compute_totals so the meta block still leads)."""
    rows = backend.candidate_rows

    def _mean(values: list[float]) -> float:
        return sum(values) / len(values) if values else 0.0

    spinups = [r["spinup_ms"] for r in rows if r["spinup_ms"] != ""]
    forks = [r["fork_ms"] for r in rows if r["fork_ms"] != ""]
    snapshots = [r["snapshot_ms"] for r in rows if r["snapshot_ms"] != ""]
    divergences = [r["divergence_bytes"] for r in rows
                   if r["divergence_bytes"] != ""]
    served = [r["mem_served_bytes"] for r in rows
              if r["mem_served_bytes"] != ""]
    totals["candidates_launched"] = len(rows)
    totals["candidate_spinup_ms_mean"] = round(_mean(spinups), 1)
    totals["candidate_spinup_ms_max"] = round(max(spinups), 1) if spinups else 0.0
    totals["fork_ms_mean"] = round(_mean(forks), 1)
    totals["fork_ms_max"] = round(max(forks), 1) if forks else 0.0
    totals["snapshot_ms_mean"] = round(_mean(snapshots), 1)
    totals["snapshot_ms_max"] = round(max(snapshots), 1) if snapshots else 0.0
    totals["divergence_bytes_max"] = max(divergences) if divergences else 0
    totals["mem_served_bytes_max"] = max(served) if served else 0


def _write_candidates(results_dir: Path, rows: list[dict]) -> None:
    """Always write candidates.csv (header even for zero rows), mirroring
    write_results' always-parseable contract."""
    results_dir.mkdir(parents=True, exist_ok=True)
    with open(results_dir / "candidates.csv", "w", newline="") as fh:
        writer = csv.writer(fh)
        writer.writerow(CANDIDATES_HEADER)
        for row in rows:
            writer.writerow([row.get(name, "") for name in CANDIDATES_HEADER])
