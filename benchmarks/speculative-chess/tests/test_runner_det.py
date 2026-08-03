"""Offline tests for the deterministic runner (src/runner_det.py).

A local FakeDetBackend stands in for both candidate mechanisms: it keeps a
plain game.json (the "mount"/"guest"), records lifecycle events, and maps
predicted moves to prepared replies. The race is deterministic via the
ScriptedActor/ScriptedSpeculator real sleeps (tests.fakes), mirroring
test_runner_spec.py's approach. No daemon, cgroup, VM, or model required.
"""

import json
import time
from pathlib import Path

import pytest

from src.agentvfs import VerbRecord
from src.candidate_worker import (CandidateResult, CandidateWorkError,
                                  PreparedResponse)
from src.game import GameState
from src.metrics import RunConfig
from src.runner_det import DetCandidate, run_det
from tests.fakes import ScriptedActor, ScriptedSpeculator


class FakeDetBackend:
    """In-memory candidate backend implementing the run_det protocol."""

    def __init__(self, root: Path, reply_map: dict, cand_latency_s=0.03,
                 needs_actor_before_launch=False, collect_fail=False):
        self.root = root
        self.reply_map = dict(reply_map)
        self.cand_latency_s = cand_latency_s
        self.needs_actor_before_launch = needs_actor_before_launch
        self.collect_fail = collect_fail
        self.verbs: list[VerbRecord] = []
        self.candidate_rows: list[dict] = []
        self.verification_failures = 0
        self.events: list = []
        self.aborted = False
        self._prepared: PreparedResponse | None = None

    # --- lifecycle ---
    def start(self) -> GameState:
        state = GameState.initial()
        state.save(self.root / "game.json")
        self.verbs.append(VerbRecord("checkpoint", -1, 10, "ok", 0))
        return state

    def has_prepared(self) -> bool:
        return self._prepared is not None

    def consume_prepared(self, ply: int) -> str:
        prep = self._prepared
        assert prep is not None
        state = GameState.load(self.root / "game.json")
        prep.validate_against(state)
        state.apply(prep.prepared_move).save(self.root / "game.json")
        self._prepared = None
        self.verbs.append(VerbRecord("checkpoint", ply, 10, "ok", 0))
        self.events.append(("consume", ply))
        return prep.prepared_move

    def launch_candidates(self, ply, predictions):
        self.events.append(("launch", ply, tuple(predictions),
                            time.monotonic()))
        cands = []
        for idx, pmv in enumerate(predictions):
            row = {"ply": ply, "index": idx, "mechanism": "fake",
                   "candidate_id": f"fake-{ply}-{idx}", "predicted_move": pmv,
                   "outcome": "launched", "spinup_ms": 1.0, "snapshot_ms": "",
                   "daemons_ms": "", "fork_ms": "", "cache_hit": "",
                   "build_s": "", "reply_latency_s": "", "prepared_move": "",
                   "divergence_bytes": "", "mem_served_bytes": ""}
            self.candidate_rows.append(row)
            cands.append(DetCandidate(idx, pmv, object(), row))
        return cands, 0

    def collect(self, cand, timeout_s):
        if self.collect_fail:
            raise CandidateWorkError("scripted collect failure")
        reply = self.reply_map[cand.predicted_move]
        cand_state = GameState.load(self.root / "game.json").apply(
            cand.predicted_move)
        self._prepared = PreparedResponse(
            schema=1, predicted_move=cand.predicted_move,
            prepared_move=reply, position_fen=cand_state.fen)
        self.events.append(("collect", cand.predicted_move))
        return CandidateResult(predicted_move=cand.predicted_move,
                               prepared_move=reply,
                               position_fen=cand_state.fen,
                               latency_s=self.cand_latency_s)

    def merge_hit(self, match, siblings, ply):
        state = GameState.load(self.root / "game.json").apply(
            match.predicted_move)
        state.save(self.root / "game.json")
        match.row["outcome"] = "merged-winner"
        for sib in siblings:
            sib.row["outcome"] = "discarded-sibling"
        self.events.append(("merge", ply))

    def discard_all(self, cands):
        for cand in cands:
            cand.row["outcome"] = "discarded-miss"
        self.events.append(("discard", len(cands)))

    def commit_actor_move(self, ply, move):
        GameState.load(self.root / "game.json").apply(move).save(
            self.root / "game.json")
        self.verbs.append(VerbRecord("checkpoint", ply, 10, "ok", 0))
        self.events.append(("commit", ply, move))

    def abort(self):
        self.aborted = True

    def close(self):
        pass


def _cfg(tmp_path, max_plies=4, k=1, k_launch=1):
    return RunConfig(max_plies=max_plies, results_dir=tmp_path / "results",
                     k=k, k_launch=k_launch, candidate_timeout_s=5)


def _legal_reply(*moves: str) -> str:
    """A legal move in the position after the given committed moves."""
    state = GameState.initial()
    for move in moves:
        state = state.apply(move)
    return state.position().legal_moves[0]


def test_hit_then_prepared_consumed(tmp_path):
    root = tmp_path / "root"
    root.mkdir()
    reply = _legal_reply("e2e4")
    backend = FakeDetBackend(root, {"e2e4": reply})
    actor = ScriptedActor.moves(["e2e4", "g1f3"], delay_s=0.05)
    speculator = ScriptedSpeculator.predictions(["e2e4", "d2d4"], delay_s=0.005)
    outcome = run_det(actor, speculator, _cfg(tmp_path, max_plies=3), backend,
                      mode="spec-det", meta={"mode": "spec-det"})

    assert outcome.committed_moves == ("e2e4", reply, "g1f3")
    steps = outcome.steps
    assert [s.source for s in steps] == ["spec", "prepared", "actor"]
    assert steps[0].prelaunched_hit is True
    assert steps[0].latency_saved_s == pytest.approx(
        min(0.03, steps[0].head_start_s))
    assert steps[1].committed_move == reply
    assert steps[2].predicted_hit is False
    # Backend lifecycle order.
    names = [e[0] for e in backend.events]
    assert names == ["launch", "collect", "merge", "consume", "launch",
                     "discard", "commit"]
    # Lossless + results artifacts.
    lossless = json.loads(
        (tmp_path / "results" / "lossless.json").read_text())
    assert lossless["ok"] is True
    committed = json.loads(
        (tmp_path / "results" / "committed.json").read_text())
    assert committed["moves"] == list(outcome.committed_moves)
    totals = outcome.totals
    assert totals["prelaunched_hits"] == 1
    assert totals["prediction_windows"] == 2
    assert totals["prediction_accuracy"] == 0.5
    assert (tmp_path / "results" / "candidates.csv").exists()


def test_miss_path_discards_and_commits(tmp_path):
    root = tmp_path / "root"
    root.mkdir()
    backend = FakeDetBackend(root, {})
    actor = ScriptedActor.moves(["e2e4"], delay_s=0.05)
    speculator = ScriptedSpeculator.predictions(["d2d4"], delay_s=0.005)
    outcome = run_det(actor, speculator, _cfg(tmp_path, max_plies=1), backend,
                      mode="spec-det", meta={"mode": "spec-det"})
    assert [s.source for s in outcome.steps] == ["actor"]
    assert outcome.steps[0].predicted_hit is False
    assert ("discard", 1) in backend.events
    assert ("commit", 0, "e2e4") in backend.events
    assert outcome.totals["prelaunched_hits"] == 0
    assert outcome.committed_moves == ("e2e4",)


def test_window_missed_when_actor_finishes_first(tmp_path):
    root = tmp_path / "root"
    root.mkdir()
    backend = FakeDetBackend(root, {})
    actor = ScriptedActor.moves(["e2e4"], delay_s=0.005)
    speculator = ScriptedSpeculator.predictions(["d2d4"], delay_s=0.05)
    outcome = run_det(actor, speculator, _cfg(tmp_path, max_plies=1), backend,
                      mode="spec-det", meta={"mode": "spec-det"})
    step = outcome.steps[0]
    assert step.window_missed is True
    assert step.missed_window_wait_s > 0.0
    assert step.predictions == "d2d4"  # scored but never launched
    assert not any(e[0] == "launch" for e in backend.events)


def test_collect_failure_falls_back_to_miss(tmp_path):
    root = tmp_path / "root"
    root.mkdir()
    backend = FakeDetBackend(root, {}, collect_fail=True)
    actor = ScriptedActor.moves(["e2e4"], delay_s=0.05)
    speculator = ScriptedSpeculator.predictions(["e2e4"], delay_s=0.005)
    outcome = run_det(actor, speculator, _cfg(tmp_path, max_plies=1), backend,
                      mode="spec-det", meta={"mode": "spec-det"})
    step = outcome.steps[0]
    assert step.source == "actor"
    assert step.predicted_hit is True       # the prediction WAS right
    assert step.prelaunched_hit is False    # but the candidate was unhealthy
    assert step.candidate_failures == 1
    assert ("discard", 1) in backend.events
    assert outcome.committed_moves == ("e2e4",)


def test_actor_resolution_precedes_launch_for_vmfork_shape(tmp_path):
    """needs_actor_before_launch: the fork boundary needs the actor's move
    first (quiesce); launch must observe the actor already resolved."""
    root = tmp_path / "root"
    root.mkdir()
    backend = FakeDetBackend(root, {"e2e4": _legal_reply("e2e4")},
                             needs_actor_before_launch=True)
    actor_done = []
    base_actor = ScriptedActor.moves(["e2e4"], delay_s=0.1)

    class TimingActor:
        def choose_move(self, position):
            result = base_actor.choose_move(position)
            actor_done.append(time.monotonic())
            return result

    speculator = ScriptedSpeculator.predictions(["e2e4"], delay_s=0.005)
    run_det(TimingActor(), speculator, _cfg(tmp_path, max_plies=1), backend,
            mode="spec-vmfork", meta={"mode": "spec-vmfork"})
    launch_at = [e[3] for e in backend.events if e[0] == "launch"][0]
    assert actor_done and launch_at >= actor_done[0]


def test_spec_win_launches_before_actor_resolves_for_cgroup_shape(tmp_path):
    """The cgroup overlap: candidates launch while the actor still thinks."""
    root = tmp_path / "root"
    root.mkdir()
    backend = FakeDetBackend(root, {"e2e4": _legal_reply("e2e4")})
    actor_done = []
    base_actor = ScriptedActor.moves(["e2e4"], delay_s=0.1)

    class TimingActor:
        def choose_move(self, position):
            result = base_actor.choose_move(position)
            actor_done.append(time.monotonic())
            return result

    speculator = ScriptedSpeculator.predictions(["e2e4"], delay_s=0.005)
    run_det(TimingActor(), speculator, _cfg(tmp_path, max_plies=1), backend,
            mode="spec-det", meta={"mode": "spec-det"})
    launch_at = [e[3] for e in backend.events if e[0] == "launch"][0]
    assert actor_done and launch_at < actor_done[0]


def test_launch_error_aborts_backend_and_propagates(tmp_path):
    root = tmp_path / "root"
    root.mkdir()
    backend = FakeDetBackend(root, {})

    def boom(ply, predictions):
        raise RuntimeError("fork failed")
    backend.launch_candidates = boom
    actor = ScriptedActor.moves(["e2e4"], delay_s=0.05)
    speculator = ScriptedSpeculator.predictions(["e2e4"], delay_s=0.005)
    with pytest.raises(RuntimeError, match="fork failed"):
        run_det(actor, speculator, _cfg(tmp_path, max_plies=1), backend,
                mode="spec-vmfork", meta={"mode": "spec-vmfork"})
    assert backend.aborted is True


def test_results_directory_always_written(tmp_path):
    root = tmp_path / "root"
    root.mkdir()
    backend = FakeDetBackend(root, {})
    actor = ScriptedActor.moves(["e2e4"], delay_s=0.01)
    speculator = ScriptedSpeculator.predictions(["d2d4"], delay_s=0.005)
    run_det(actor, speculator, _cfg(tmp_path, max_plies=1), backend,
            mode="spec-det", meta={"mode": "spec-det"})
    results = tmp_path / "results"
    for name in ("perstep.csv", "verbs.csv", "totals.csv", "committed.json",
                 "lossless.json", "summary.md", "candidates.csv"):
        assert (results / name).exists(), name
    header = (results / "candidates.csv").read_text().splitlines()[0]
    assert header.startswith("ply,index,mechanism,")
