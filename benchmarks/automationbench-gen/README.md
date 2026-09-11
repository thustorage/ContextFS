# automationbench-gen — AutomationBench trajectory generation for agent-state replay

Generates agent trajectories for the 30 stratified AutomationBench tasks
(clone at `benchmarks/AutomationBench`, defs frozen under `tasks/`) and
converts them into the `.steps.jsonl` replay schema consumed by
`benchmarks/agent-state/harness.py` — the 6th benchmark family and the
first **heap-state** workload: the whole simulated SaaS environment is one
in-process pydantic `WorldState` (`automationbench/schema/world.py`) mutated
by plain tool functions. No servers, no DB, no files; the only external
dependency is the LLM API at generation time, and replay is deterministic
by design (seeded `random.Random` noise at dataset build, task-pinned
`current_time`).

## Why this family matters

think/exec/write/edit workloads exercise the fs; the `toolcall` step kind
added to `replay_driver.py` (`step_toolcall`) replays recorded SaaS tool
calls against an in-guest episode world that lives in the
`ab_playback.py` process's **heap** — so checkpoint/fork/rollback on
agentvfs-fc exercise the VM memory-snapshot path (memsnap) with a live
~250 MB python heap as payload. `AGENTVFS_FC_CKPT` stays at its default
fs+memory checkpoint on this family by construction (nothing sets it).

## Layout

- `automationbench-tasks.json` — registry of the 30 tasks (shared image,
  `/workspace`, venv-python env, per-task domain/services/replay_class).
- `tasks/<task>.json` — the frozen task defs the replay fixture ships
  (post-noise `initial_state` + `assertions` + granted `zapier_tools`),
  keyed by task id; written by `build_registry.py`.
- `build_registry.py` — one-time, offline: samples 5 tasks per scored
  public domain (smallest worlds, distinct service sets first — a modest
  step-count proxy; the 200-task `simple` set is excluded as in upstream
  scored runs) and writes `tasks/` + the registry.
- `generate.py` — one-time, online: runs the upstream `auto-bench` runner
  per task (toolset `limited_zapier`: the model calls the task's granted
  tools directly) in the clone's uv venv, converts the exported message
  log to steps: one `think` per assistant turn (per-turn average of
  `model_time_s`/`num_model_calls` — the export records no per-turn
  timestamps), one `{"kind":"toolcall","tool":NAME,"args":{...}}` per
  recorded call, and a trailing `{"kind":"toolcall","tool":"__ab_eval__"}`
  step that replays the task's rubric in-guest (the osworld-gen
  phase-marker analogue).
- `ab_playback.py` — the in-guest playback helper (baked into the fixture
  at `/opt/agentstate/ab_playback.py`): rebuilds the `WorldState` from the
  task def on the first call of a task, dispatches frozen calls through
  the runner's own semantics (`update_tool_args` empty-dict normalization
  + `world` injection; tool exceptions become the observation, exactly as
  verifiers' `error_formatter` showed them to the agent), and evaluates
  the end-state rubric (`partial_credit` + strict pass/fail +
  `world_sha256`) into `<run-dir>/ab-eval.json`. Keeps the world in a
  module-level episode context keyed by task id. Serves the driver over
  JSONL (`serve` mode); `call`/`eval`/`replay` modes exist for host-side
  testing.
- `Dockerfile.agentstate` — the shared fixture image: python:3.13-slim +
  uv + `uv sync --locked` of the AutomationBench deps (replay is strictly
  network-off; generation does NOT need this image — the world is
  in-process on the host).
- `freeze.py` — copies a generation corpus into `frozen/` + FREEZE.json
  (frozen/*.steps.jsonl are gitignored data artifacts).
- `replay_check.py` — offline divergence gate: replays each frozen
  trajectory twice through `ab_playback replay` and asserts determinism,
  no broken steps, and **eval == generation-time score** (same initial
  world + same calls through the runner's dispatch semantics ⇒ same end
  state; a mismatch means the conversion dropped/altered a call).

## Usage

```bash
# one-time (offline)
cd benchmarks/AutomationBench && uv sync --no-dev   # host venv for build/replay_check
python3 ../automationbench-gen/build_registry.py    # tasks/ + registry (already run)

# generate (online; fill api_key first)
cp gen-config.example.json gen-config.json   # or edit the existing one
python3 generate.py --config gen-config.json --dry-run
python3 generate.py --config gen-config.json [--only sales.sheets_reconciliation]
# rebuild steps+metas from a run's saved export.json files (offline, no API) —
# e.g. after fixing the converter, without re-running the LLM episodes:
python3 generate.py --config gen-config.json --convert-only out/<run_id> [--only ...]

# freeze + validate offline replayability
python3 freeze.py
python3 replay_check.py --all

# fixture image + plumbing (see benchmarks/agent-state/)
docker build -f benchmarks/automationbench-gen/Dockerfile.agentstate \
    -t automationbench-agentstate:20260910 benchmarks/AutomationBench/
bash benchmarks/agent-state/automationbench_rootfs_export.sh
bash benchmarks/agent-state/fc_fixture_automationbench.sh <task> --dax
bash benchmarks/agent-state/automationbench_agentenv_images.sh
bash benchmarks/agent-state/automationbench_matrix.sh null|fc|aenv|all
OUT=/mnt/disk/tmp/gate29-automationbench scripts/gate29-automationbench-matrix.sh
```

## Step schema (family extension)

```jsonl
{"kind":"think","seconds":1.25}
{"kind":"toolcall","tool":"gmail_send_email","args":{"to":"...","subject":"...","body":"..."}}
{"kind":"toolcall","tool":"__ab_eval__","args":{}}
```

Driver rc contract for `toolcall`: 0 = dispatched (a gen-faithful tool
error IS the observation); 2 = broken replay environment (helper/import/
task def — loud, never silent); 3 = unknown tool; the `__ab_eval__` step's
rc is the strict rubric pass/fail (0/1; 5 = rubric crash), so a restore
that loses heap state shows up as a cross-arm rc mismatch.

## agent-state integration

- `benchmarks/agent-state/adapters_automationbench.py` — arms `ab-null`
  (docker `--network none`, task def + helper staged under the mounted
  /work), `ab-agentvfs-fc` (RAFS packs from
  `fc_fixture_automationbench.sh`), and `ab-agentenv-fc` (ONE shared
  registry image `localhost:5050/automationbench-ab:<tag>` — no per-task
  images: the per-task content is a KB-scale task def uploaded via envd).
- Plumbing: `automationbench_rootfs_export.sh` (one shared ~1G rootfs),
  `fc_fixture_automationbench.sh` (hardlinked per-task injection: task
  def + helper + steps + baked shapes), `guest-init-automationbench.sh`,
  `automationbench_matrix.sh`, and the regression gate
  `scripts/gate29-automationbench-matrix.sh` (4 diverse tasks × 3 shapes;
  budgets provisional until the first measured run).

## Licensing note

AutomationBench is MIT (Zapier). The clone at `benchmarks/AutomationBench`
stays untracked in this repo (the benchmarks/Toolathlon convention); the
frozen task defs under `tasks/` are our exports of the dataset builders
and the frozen `.steps.jsonl` are our own artifacts (tarball distribution
model, same as the terminal-bench/Toolathlon families).
