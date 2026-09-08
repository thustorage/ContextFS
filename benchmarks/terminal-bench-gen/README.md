# terminal-bench-gen — terminal-bench-4.0 trajectory generation via harbor + pi

Generates replay trajectories for terminal-bench-4.0 (66 tasks,
`terminal-bench/terminal-bench@4.0.0`) using the `pi` agent, mirroring
`benchmarks/trajectory-gen` (SWE-bench). Output converts with the **same**
`pi_session_to_replay.py` into the same `.steps.jsonl` schema.

## Usage

```bash
cp gen-config.example.json gen-config.json   # fill in api_key (gitignored)
./run.sh                                      # launches `harbor run`
python3 harvest.py --job /mnt/disk/tmp/tbgen/jobs/<job> --out /mnt/disk/tmp/tbgen/corpus
python3 freeze.py                             # corpus -> frozen/ (+ FREEZE.json)
tar czf /mnt/disk1/benchmarks/terminal-bench-trajectories-frozen-$(date +%F).tar.gz -C benchmarks/terminal-bench-gen frozen
```

frozen/*.steps.jsonl are gitignored data artifacts (same convention as
osworld-gen); FREEZE.json and the small meta.json files are tracked.

`run.sh` translates gen-config.json into a harbor invocation. Key knobs:
`include_tasks`/`exclude_tasks` (registry-qualified names, globs ok),
`n_concurrent`, `agent_timeout_multiplier` (tasks default to an 8h agent
timeout; 0.1 ~= 48 min, the SWE-bench 45-min cap equivalent),
`disable_verification`, `agent_version` (pin pi). Re-running `./run.sh` with
an unchanged config resumes the job dir; any config change needs a fresh
`job_name`.

## Host constraints (this gate host)

- **No docker bridge egress** (verified for SWE-bench trajgen): `run.sh`
  injects `host-network.yaml` via `--extra-docker-compose`, putting each
  task's `main` service on the host network. This **breaks multi-container
  compose tasks** (main can't resolve sidecar names) — exclude them.
- 3 tasks need an H100 GPU; local docker cannot allocate GPUs. Exclude them.
  Both excluded groups can be run on Modal (`env = "modal"`, `uv tool install
  'harbor[modal]'`) if needed.
- Disk rule: nothing on `/tmp`. jobs/tmp under `tmp_root` (default
  `/mnt/disk/tmp/tbgen`); docker root is already `/mnt/disk/docker`;
  `~/.cache/harbor` is symlinked to `$tmp_root/harbor-cache`.

## Output

`<jobs_dir>/<job>/<task>__<id>/agent/pi/sessions/*.jsonl` (raw pi session,
converter input), `verifier/reward.txt`, `result.json` (cost/tokens/timing).
`harvest.py` converts every trial into `<task>.steps.jsonl` +
`<task>.meta.json` (reward/cost/exception/steps_stats provenance).

## Null-arm replay validation

Before any agent-state harness adapter work, validate replayability offline
(the `osworld-gen/replay_check.py` gate, terminal-bench edition):

```bash
python3 replay_check.py --task data-anonymization   # one task
python3 replay_check.py --all --concurrency 4       # whole frozen set
python3 replay_fidelity.py --all                    # align replay rcs vs generation
```

Replays each frozen trajectory in the task's own digest-pinned prebuilt image
(from the harbor task package cache) in a `--network none` container via
`benchmarks/agent-state/replay_driver.py` (think-cap 0, no verbs). Per-task
report (`/mnt/disk/tmp/tbgen/replay/<task>-*/report.json`): rc histogram and
which failing steps look network-dependent (`net_hint`) — those need a
/mirror extension before harness adoption. The harbor task package cache
(`$tmp_root/harbor-cache`) and the jobs dir (for session cwd) must still
exist. The driver runs as the image's default user (generation-time
fidelity); `/work/run` is chmod-777'd so non-root images (e.g. USER nobody)
can write logs. `replay_fidelity.py` then pairs every replayed step with its
generation-time `toolResult.isError` and classifies: faithful / own-failure /
DIVERGED (orig ok, replay fails — offline gap, mostly pip-install cascades
that a wheel mirror fixes) / diverged-benign.

Trajectories capture a capped, possibly-unfinished agent run — intended as
filesystem-workload replays for the agent-state harness, not task-resolution
scores (reward is recorded as metadata only).
