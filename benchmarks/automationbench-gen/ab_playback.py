#!/usr/bin/env python3
"""ab_playback — in-guest AutomationBench episode playback for step_toolcall.

AutomationBench (Zapier, MIT; clone at benchmarks/AutomationBench) is a
HEAP-STATE workload: the whole simulated SaaS environment is one in-process
pydantic object graph (automationbench/schema/world.py WorldState, held as
state["world"] by the runner) mutated directly by plain tool functions —
no servers, no DB, no files. This helper is the replay-side counterpart of
the runner's tool-dispatch path: it rebuilds the WorldState from the task's
frozen initial_state and applies the recorded tool calls to it, keeping the
world alive in ITS OWN heap for the whole episode.

Why a separate long-lived process (driver `serve` mode): the replay driver
is stdlib-only system python; automationbench needs the fixture image's uv
venv (python 3.13 + pydantic + verifiers). Keeping the world OUT of the
driver also makes the heap the measured object: on agentvfs-fc the memory
snapshot (memsnap) captures the helper's 250 MB python heap with the world
inside it, so checkpoint/fork/rollback exercise the VM memory-snapshot path
exactly (a VM restore rewinds driver AND helper — the quiescent verb points
guarantee the pipe is empty and the helper idle at capture time; an os.fork
of the driver alone would NOT copy the world, which is why the driver's
fork-children path skips toolcall steps — heap-state forks ride VM forks).

Dispatch parity with automationbench/runner.py (AutomationBenchEnv):
  - update_tool_args: empty-dict args are dropped (the "no value"
    sentinel; runner.py:188) and `world` is injected for tools whose
    signature takes it (runner.py:193).
  - a tool exception becomes the OBSERVATION string f"{e}" (verifiers
    StatefulToolEnv error_formatter default) — the agent saw the error and
    continued, so a faithful replay must see it too (rc 0).
  - an unknown tool name becomes the OBSERVATION "'<name>'" with NO world
    mutation: verifiers' tool_map lookup raises KeyError and the default
    error_formatter renders str(KeyError) = the bare repr-quoted name
    (verified against out/20260910-071534/hr.trello_internal_transfers:
    the model hallucinated google_drive_search/... and the runner answered
    'google_drive_search' and rolled on). Same no-mutation semantics here.
  - setup_state: WorldState(**strip_none_values(initial_state)) with
    meta.allowed_services from compute_allowed_services (runner.py:243) —
    replicated here without importing automationbench.runner, which would
    pull the verifiers+datasets evaluation stack into the heap for nothing.
  - the dispatch surface is ALL_TOOLS exactly: the frozen corpus was
    generated with --toolset limited_zapier, whose tool_map is ALL_TOOLS
    (runner.py __init__), so a hallucinated api_fetch/execute_tool/
    search_tools call KeyError'd at gen time and must not dispatch here
    either (meta/api tools are therefore NOT in this registry).

Runtime-id coupling (the zendesk_intercom fidelity class): several schema
id factories draw from UNSEEDED randomness at call time —
generate_intercom_id (random 10 digits), gmail ids (uuid4 hex), sheets row
ids (uuid4), slack ts (wall clock) — so a fresh world mints DIFFERENT ids
than generation did. Trajectories where the model carried such an id into
a later call (intercom_find_or_create_company -> intercom_tag_company)
would replay "not found" and score below gen. The converter therefore
records, per toolcall step, the runtime-shaped ids that call's GEN
observation minted ("gen_ids", first-appearance order, filtered against
the initial_state so seeded ids never ride); the helper re-mints the same
logical ids at replay and rewrites later args' exact-string matches
through a per-episode gen->replay id map. The map lives in the Episode
(i.e. in the heap): a VM restore rewinds it with the world, and a
post-rollback replayed call re-mints and re-maps coherently. Seeded ids
are excluded from the map (an identity entry is harmless, but under
divergence a seeded id must never pair with a runtime one).

Task definitions are shipped as JSON keyed by task id under
AGENTSTATE_AB_TASKS_DIR (default /opt/agentstate/ab-tasks; the fc fixture
bakes them, the null/agentenv arms stage them under /work). They carry the
post-noise initial_state (domains/*/_noise.py runs at dataset-build time,
seeded), so replay is deterministic with no LLM and no network.

Modes:
  serve                 JSONL protocol on stdin/stdout (the driver's mode):
                        {"op":"call","task":T,"tool":N,"args":{...},
                         "gen_ids":[...]} ->
                          {"ok":true,"rc":0,"obs":"...","error":false}
                        {"op":"eval","task":T,"out":P} ->
                          {"ok":true,"rc":0|1,"partial_credit":x,"passed":b,
                           "scored":{"passed":n,"total":m},"world_sha256":h,
                           "out":P}
                        {"op":"ping"} -> {"ok":true,"pong":true}
                        rc contract: 0 dispatched (incl. gen-faithful
                        tool errors AND unknown-tool KeyError observations);
                        2 broken replay environment (import/task def/helper
                        misuse) — LOUD, never silent; 3 malformed request
                        (non-dict args — a replay-side bug, not something
                        the runner ever showed the agent);
                        eval: 0 rubric pass, 1 rubric fail, 5 rubric crash.
                        Serves until stdin EOF (the driver's exit closes it).
  call T TOOL ARGS_JSON one-shot call (host-side testing)
  eval T [OUT]          one-shot rubric eval (host-side testing)
  replay STEPS_JSONL    whole-trajectory replay in ONE process (the
                        replay_check.py backbone): applies every toolcall
                        step in order, runs the trailing eval, prints one
                        JSON line per step + the eval result. Exit rc is
                        the HEALTH of the replay, not the task outcome:
                        0/1 = the eval's strict pass/fail (both faithful),
                        >=2 = broken replay (die()=2 env, 3 broken steps,
                        5 rubric crash).
"""
import argparse
import hashlib
import inspect
import json
import os
import re
import sys
from pathlib import Path

TASKS_DIR = os.environ.get("AGENTSTATE_AB_TASKS_DIR",
                           "/opt/agentstate/ab-tasks")
EVAL_TOOL = "__ab_eval__"

# Runtime-shaped ids the schema factories mint from unseeded randomness at
# call time (generate_intercom_id: 10 digits; gmail: uuid4 hex[:16]; sheets
# rows: uuid4 hex; slack: wall-clock ts; calendly/zoom: dashed uuids). Any
# such token NOT present in the initial_state is a runtime mint candidate
# for the gen->replay id map; everything else (seeded ids, phone numbers,
# amounts) either never appears here or maps identity and is a no-op.
ID_SHAPES = re.compile(
    r"\b[0-9a-f]{32}\b"                  # uuid4().hex (sheets rows, gmail[:16] overlaps)
    r"|\b[0-9a-f]{16}\b"                 # gmail ids
    r"|\b\d{10}\.\d{6}\b"                # slack ts
    r"|\b\d{10}\b"                       # intercom ids
    r"|\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b"
)                                        # dashed uuids (calendly/zoom)


def minted_ids(text, initial_state_text):
    """Runtime-id candidates in an observation, first-appearance order,
    filtered against the initial_state (a seeded id must never ride the
    gen->replay map — under divergence it could pair with a runtime id)."""
    out, seen = [], set()
    for m in ID_SHAPES.finditer(text or ""):
        tok = m.group(0)
        if tok in seen or tok in initial_state_text:
            continue
        seen.add(tok)
        out.append(tok)
    return out


def die(msg, rc=2):
    print(f"ab_playback FATAL: {msg}", file=sys.stderr, flush=True)
    sys.exit(rc)


def strip_none_values(obj):
    """runner.py strip_none_values: HF Dataset normalization adds
    all-schema keys with None; exported task defs can carry them, and
    pydantic default_factory must win instead (None is not omission)."""
    if isinstance(obj, dict):
        return {k: strip_none_values(v) for k, v in obj.items() if v is not None}
    if isinstance(obj, list):
        return [strip_none_values(i) for i in obj if i is not None]
    return obj


def _service_fields(world_cls):
    # runner.py _SERVICE_FIELDS: longest first so "google_sheets" beats a
    # hypothetical "google" prefix match
    return sorted((str(f) for f in world_cls.model_fields if f != "meta"),
                  key=len, reverse=True)


class Stack:
    """Lazily imported automationbench surface + the tool registry. Fails
    LOUD (never a silent no-op) when the package is absent."""

    def __init__(self):
        try:
            from automationbench.schema.world import WorldState
            from automationbench.tools import ALL_TOOLS
            from automationbench import rubric as ab_rubric
        except Exception as e:  # noqa: BLE001 — the one place imports can fail
            die(f"automationbench import failed ({type(e).__name__}: {e}) — "
                f"is the fixture image's venv present and on "
                f"AGENTSTATE_AB_PYTHON?")
        self.world_cls = WorldState
        self.partial_credit = ab_rubric.partial_credit
        self.task_completed_correctly = ab_rubric.task_completed_correctly
        # ALL_TOOLS exactly = the limited_zapier generation tool_map
        # (runner.py __init__); meta/api tools KeyError'd at gen time and
        # must keep doing so here (see the module docstring)
        self.registry = {fn.__name__: fn for fn in ALL_TOOLS}
        self.service_fields = _service_fields(WorldState)

    def compute_allowed_services(self, initial_state, assertions, zapier_tools):
        """runner.py compute_allowed_services, verbatim semantics: a service
        is in-scope when seeded, asserted on, or granted a tool."""
        allowed = set()
        for key in initial_state:
            if key != "meta" and key in self.world_cls.model_fields:
                allowed.add(key)
        for a in assertions or []:
            name = str(a.get("type", ""))
            for field in self.service_fields:
                if name == field or name.startswith(field + "_"):
                    allowed.add(field)
        for tool_name in zapier_tools or []:
            for field in self.service_fields:
                if tool_name == field or tool_name.startswith(field + "_"):
                    allowed.add(field)
        return sorted(allowed)


class Episode:
    """One task's live world. Kept in a module-level context keyed by task
    id (the serve process runs one VM = one task; the dict keeps the
    rebuild-on-first-call contract explicit and multi-task-safe)."""

    def __init__(self, stack, task_id):
        path = Path(TASKS_DIR) / f"{task_id}.json"
        if not path.exists():
            die(f"task def missing: {path} (AGENTSTATE_AB_TASKS_DIR="
                f"{TASKS_DIR}) — the fixture must bake it / the adapter "
                f"must stage it")
        try:
            task = json.loads(path.read_text())
        except (OSError, json.JSONDecodeError) as e:
            die(f"task def unreadable: {path}: {e}")
        info = task.get("info") or {}
        self.task_id = task_id
        self.info = info
        self.initial_state = strip_none_values(info.get("initial_state") or {})
        self.info["assertions"] = [strip_none_values(a)
                                   for a in info.get("assertions") or []]
        # setup_state parity: world + allowed_services + pristine copy
        self.world = stack.world_cls(**self.initial_state)
        self.world.meta.allowed_services = stack.compute_allowed_services(
            self.initial_state, self.info.get("assertions"),
            info.get("zapier_tools"))
        # runtime-id coupling: gen-time minted id -> this episode's minted
        # id (see module docstring). Heap state — a VM restore rewinds it
        # with the world; a replayed mint re-pairs coherently.
        self.id_map = {}
        self._initial_state_text = json.dumps(self.initial_state)

    def _rewrite_ids(self, obj):
        """Exact-string gen-id -> replay-id rewrite through args (recursive;
        keys untouched — only values the model copied from observations)."""
        if isinstance(obj, str):
            return self.id_map.get(obj, obj)
        if isinstance(obj, list):
            return [self._rewrite_ids(v) for v in obj]
        if isinstance(obj, dict):
            return {k: self._rewrite_ids(v) for k, v in obj.items()}
        return obj

    def _pair_ids(self, obs, gen_ids):
        """Extend id_map with this call's fresh mints: the converter's
        gen_ids (gen observation order) zipped with this episode's new
        runtime ids (replay observation order, same filter). Count skew
        truncates the zip — an unmapped leftover fails its later consumer
        and surfaces as replay_check's SCORE MISMATCH instead of silently
        mispairing."""
        gen_new = [g for g in (gen_ids or [])
                   if g not in self.id_map and g not in self._initial_state_text]
        replay_new = [r for r in minted_ids(obs, self._initial_state_text)
                      if r not in self.id_map.values()]
        for g, r in zip(gen_new, replay_new):
            self.id_map[g] = r

    def call(self, stack, tool_name, raw_args, gen_ids=None):
        """One frozen tool call through the runner's dispatch semantics.
        Returns (rc, observation, was_error)."""
        fn = stack.registry.get(tool_name)
        if fn is None:
            # verifiers: tool_map[name] raises KeyError, the default
            # error_formatter renders str(KeyError) = 'name' — the agent
            # saw exactly that and the world never moved (verified against
            # the trello_internal_transfers export)
            print(f"ab_playback: unknown tool {tool_name!r} — reproducing "
                  f"the runner's KeyError observation (no mutation)",
                  file=sys.stderr, flush=True)
            return 0, f"{tool_name!r}", True
        if not isinstance(raw_args, dict):
            return 3, (f"tool arguments must be a dict, got "
                       f"{type(raw_args).__name__}"), True
        raw_args = self._rewrite_ids(raw_args)
        # update_tool_args: {} is the no-value sentinel — drop it so the
        # parameter default applies; inject world where the tool takes it
        args = {k: v for k, v in raw_args.items()
                if not (isinstance(v, dict) and len(v) == 0)}
        if "world" in inspect.signature(fn).parameters:
            args["world"] = self.world
        try:
            obs = fn(**args)
            obs = obs if isinstance(obs, str) else json.dumps(obs)
            self._pair_ids(obs, gen_ids)
            return 0, obs, False
        except Exception as e:  # noqa: BLE001 — the runner's error_formatter
            return 0, f"{e}", True

    def evaluate(self, stack, out_path=None):
        """The task's end-state rubric (rubric/__init__.py partial_credit +
        task_completed_correctly) against the live world. Deterministic:
        assertions are pure functions of the world; the free-assertion
        exclusion replays against the pristine initial_state."""
        state = {"info": self.info, "world": self.world,
                 "initial_state": self.initial_state}
        try:
            score = stack.partial_credit(state)
            passed = bool(stack.task_completed_correctly(state))
        except Exception as e:  # noqa: BLE001 — rubric crash is a loud rc 5
            result = {"task": self.task_id, "error": f"{type(e).__name__}: {e}"}
            _write(out_path, result)
            return 5, result
        dump = self.world.model_dump(mode="json")
        result = {
            "task": self.task_id,
            "partial_credit": score,
            "passed": passed,
            "scored": {"passed": sum(1 for r in state.get("_assertion_results")
                                     or [] if r.get("passed")
                                     and not r.get("excluded")),
                       "total": sum(1 for r in state.get("_assertion_results")
                                    or [] if not r.get("excluded"))},
            "assertion_results": state.get("_assertion_results") or [],
            "world_sha256": hashlib.sha256(
                json.dumps(dump, sort_keys=True, default=str).encode()
            ).hexdigest(),
            # NOTE: world_sha256 includes wall-clock stamps/ids on
            # agent-sent records (runtime Message/Slack defaults), so it is
            # run-volatile; partial_credit/passed are the stable signal
        }
        _write(out_path, result)
        return (0 if passed else 1), result


def _write(out_path, result):
    if out_path:
        p = Path(out_path)
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(json.dumps(result, indent=2) + "\n")


class Episodes:
    """Module-level episode context keyed by task id (spec contract)."""

    def __init__(self, stack):
        self.stack = stack
        self.by_task = {}

    def get(self, task_id):
        if task_id not in self.by_task:
            self.by_task[task_id] = Episode(self.stack, task_id)
        return self.by_task[task_id]


def _handle(episodes, req):
    op = req.get("op")
    if op == "ping":
        return {"ok": True, "pong": True}
    task_id = req.get("task")
    if not task_id:
        return {"ok": False, "rc": 2, "error": "no task in request"}
    tool = req.get("tool")
    try:
        ep = episodes.get(task_id)
        if op == "call":
            if tool == EVAL_TOOL:
                rc, result = ep.evaluate(episodes.stack, req.get("out"))
                resp = {"ok": True, "rc": rc, "eval": result}
            else:
                rc, obs, was_error = ep.call(episodes.stack, tool,
                                             req.get("args") or {},
                                             req.get("gen_ids"))
                resp = {"ok": rc != 3, "rc": rc, "obs": obs,
                        "error": was_error}
        elif op == "eval":
            rc, result = ep.evaluate(episodes.stack, req.get("out"))
            resp = {"ok": True, "rc": rc, "eval": result}
        else:
            resp = {"ok": False, "rc": 2, "error": f"unknown op {op!r}"}
    except SystemExit:
        raise  # die() inside Episode init: propagate the loud exit
    return resp


def serve():
    stack = Stack()  # startup import check: a broken env dies before read()
    episodes = Episodes(stack)
    print(json.dumps({"ok": True, "op": "ready",
                      "tools": len(stack.registry)}), flush=True)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except json.JSONDecodeError as e:
            resp = {"ok": False, "rc": 2, "error": f"bad request json: {e}"}
        else:
            resp = _handle(episodes, req)
        print(json.dumps(resp), flush=True)


def replay(steps_path):
    """Whole-trajectory in one process: the offline determinism/fidelity
    backbone (replay_check.py). Prints one JSON line per toolcall step and
    the final eval; exit rc is the eval's (0 pass / 1 fail / 5 crash)."""
    stack = Stack()
    steps = [json.loads(l) for l in Path(steps_path).read_text().splitlines()
             if l.strip()]
    task_id = None
    for s in steps:
        if s.get("kind") == "toolcall" and s.get("tool") != EVAL_TOOL:
            task_id = s.get("task") or task_id
    # steps.jsonl carries no task field in the frozen format — the caller
    # names the task via AGENTSTATE_AB_TASK (or the steps' optional field)
    task_id = task_id or os.environ.get("AGENTSTATE_AB_TASK")
    if not task_id:
        die("replay: no task id (set AGENTSTATE_AB_TASK or a per-step "
            "\"task\" field)")
    episodes = Episodes(stack)
    rc_final = 0
    for i, s in enumerate(steps):
        if s.get("kind") != "toolcall":
            continue
        resp = _handle(episodes, {"op": "call", "task": task_id,
                                  "tool": s.get("tool"),
                                  "args": s.get("args") or {},
                                  "gen_ids": s.get("gen_ids")})
        print(json.dumps({"idx": i, "tool": s.get("tool"),
                          "rc": resp.get("rc"),
                          "error": resp.get("error", False),
                          "obs_head": (resp.get("obs") or "")[:160]}),
              flush=True)
        if resp.get("rc") not in (0, 1):
            rc_final = max(rc_final, resp["rc"])
        if s.get("tool") == EVAL_TOOL:
            ev = resp.get("eval") or {}
            print(json.dumps({"idx": i, "eval": True,
                              "partial_credit": ev.get("partial_credit"),
                              "passed": ev.get("passed"),
                              "world_sha256": ev.get("world_sha256")}),
                  flush=True)
            rc_final = resp.get("rc", 5)
    return rc_final


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("mode", choices=["serve", "call", "eval", "replay"])
    ap.add_argument("args", nargs="*",
                    help="call: TASK TOOL ARGS_JSON; eval: TASK [OUT]; "
                         "replay: STEPS_JSONL")
    a = ap.parse_args()
    if a.mode == "serve":
        serve()
        return  # stdin EOF: the driver is gone — exit clean
    elif a.mode == "replay":
        if len(a.args) != 1:
            die("replay needs exactly STEPS_JSONL")
        sys.exit(replay(a.args[0]))
    stack = Stack()
    episodes = Episodes(stack)
    if a.mode == "call":
        if len(a.args) != 3:
            die("call needs TASK TOOL ARGS_JSON")
        try:
            args = json.loads(a.args[2])
        except json.JSONDecodeError as e:
            die(f"bad ARGS_JSON: {e}")
        resp = _handle(episodes, {"op": "call", "task": a.args[0],
                                  "tool": a.args[1], "args": args})
        print(json.dumps(resp, indent=2))
        sys.exit(resp.get("rc", 2))
    if len(a.args) < 1:
        die("eval needs TASK [OUT]")
    resp = _handle(episodes, {"op": "eval", "task": a.args[0],
                              "out": a.args[1] if len(a.args) > 1 else None})
    ev = resp.get("eval") or {}
    print(json.dumps(ev, indent=2))
    sys.exit(resp.get("rc", 2))


if __name__ == "__main__":
    main()
