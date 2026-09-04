# osworld-gen — OSWorld-V2 trajectory generation with in-guest FS tracing

Generates replayable OSWorld trajectories for the agent-state evaluation, the
OSWorld counterpart of `benchmarks/trajectory-gen/`. This is the **one-time,
online** step: it calls an external LLM API and boots VMs. No measured
evaluation run ever does either — replay consumes the frozen artifact offline.

Why this exists: the published OSWorld trajectory dumps (screenshots +
runtime.log) are recordings, not executable artifacts — GUI actions reference
exact screen states and cannot be re-driven offline. To get an OSWorld
workload the agent-state harness can replay, we must generate it ourselves
and capture **filesystem and process effects** while the agent runs.

## How it works

Per task (`generate.py`):

1. Boots the VM via OSWorld-V2 (`benchmarks/OSWorld-V2`, `DesktopEnv`,
   `vm_provider`, default `docker`) and resets to the task config — the
   task's own `config` setup steps run inside the guest as usual.
2. Installs the in-guest tracer (`guest/osw_trace.py`, pushed over the
   osworld-server HTTP channel by `trace_remote.py`; no ssh needed):
   - **reads**: fanotify `FAN_ACCESS` (real read() calls), aggregated per
     (pid, path) each second
   - **writes**: fanotify `FAN_CLOSE_WRITE` → the file content is snapshotted
     into a shadow store (`/var/log/oswtrace/shadow/`) at each version
   - **modifies**: `FAN_MODIFY` counts (stats)
   - **execs**: auditd `execve` rules when auditd is present, plus a bash
     `PROMPT_COMMAND` hook covering interactive shells — the terminal is
     where OSWorld agents type most shell commands
3. Runs the agent loop (`mm_agents.PromptAgent`, external LLM API configured
   in `gen-config.json`), recording per step: think latency (predict wall
   time), the GUI action dict, action wall time, reward/done, and the step
   screenshot (`raw/<task>/step_*.png` + `screenshot_sha256` in traj.jsonl —
   used for replay-time divergence detection and debugging, not by replay
   itself).
4. Phase marks (`agent_start`, `eval_start`) are written into the trace so
   the converter can split setup/agent/eval effects and align guest/host
   clocks.
5. `env.evaluate()` produces the task score; the trace tarball is pulled out
   of the guest (`controller.get_file`).
6. `osw_trace_to_replay.py` converts to `<task_id>.steps.jsonl` +
   `<task_id>.meta.json` under `out/<run_id>/`.

**Disk rule: nothing touches `/tmp` on the host.** Host-side temp lives under
`tmp_root` (default `/mnt/disk/tmp/oswgen`); guest trace lives in the VM's
`/var/log/oswtrace`. A disk guard (`min_free_gb`) aborts early.

## Extended step schema

Superset of the trajectory-gen format (`think`/`exec`/`write`/`edit`), adding
GUI actions, reads, and phase markers:

```json
{"kind": "marker", "phase": "setup|agent|eval"}
{"kind": "think", "seconds": 2.019}
{"kind": "gui", "action": {"type": "click", "x": 1321, "y": 294, ...}, "orig_duration_s": 0.4, "step": 12}
{"kind": "exec", "command": "cd /home/user/Desktop && ls -l", "pid": 4123, "comm": "bash"}
{"kind": "read", "path": "/home/user/Desktop/music.mp3", "count": 38}
{"kind": "write", "path": "/home/user/notes.txt", "content": "..."}
{"kind": "write", "path": "/home/user/out.png", "content_b64": "..."}
{"kind": "edit", "path": "/home/user/score.mscx", "unified_diff": "--- ...", "old_sha256": "...", "new_sha256": "..."}
```

Notes:
- `edit` uses `unified_diff` (not trajectory-gen's `oldText`/`newText`) —
  GUI-driven file changes are arbitrary; replay-side application needs a
  patch step (future replay_driver extension).
- `read` steps exist so replay can reproduce FS-read pressure (page cache,
  nydusd read path), which the SWE-bench trajectories drop entirely.
- Over-`shadow_max_bytes` writes are recorded as
  `{"kind":"write","path","size","sha256","content_ref":null}` — content not
  captured.

## Setup

```bash
# 1. python env with OSWorld-V2 deps
python3 -m venv ~/.venvs/osworld-gen
~/.venvs/osworld-gen/bin/pip install -r benchmarks/OSWorld-V2/requirements.txt

# 2. OSWorld v2 task set (108 tasks) into evaluation_examples/
python3 benchmarks/OSWorld-V2/scripts/tools/download_osworld_v2_tasks.py

# 3. VM image for the docker provider (pulls the osworld-v2 ubuntu qcow2)
#    see benchmarks/OSWorld-V2/desktop_env/providers/docker/manager.py

# 4. configure the external model API
cp benchmarks/osworld-gen/gen-config.example.json benchmarks/osworld-gen/gen-config.json
#    edit gen-config.json: provider, base_url, model, api_key
```

## Usage

```bash
# list tasks / validate config without spending API tokens
~/.venvs/osworld-gen/bin/python benchmarks/osworld-gen/generate.py \
    --config benchmarks/osworld-gen/gen-config.json --dry-run

# smoke test: one task
~/.venvs/osworld-gen/bin/python benchmarks/osworld-gen/generate.py \
    --config benchmarks/osworld-gen/gen-config.json --only 001

# full run over the configured task list
~/.venvs/osworld-gen/bin/python benchmarks/osworld-gen/generate.py \
    --config benchmarks/osworld-gen/gen-config.json
```

Converter standalone (re-convert a captured raw dir):

```bash
python3 benchmarks/osworld-gen/osw_trace_to_replay.py out/<run>/raw/<task_id> out/<run>/<task_id>
```

## Config fields

| field | meaning |
|---|---|
| `provider` | `openai` (any OpenAI-compatible endpoint incl. DeepSeek — routed through `openai_compat_agent.py`, since upstream `call_llm` only has gpt/claude/qwen/... branches) or `anthropic` |
| `base_url` | third-party OpenAI-compatible endpoint, exported as `OPENAI_BASE_URL` |
| `model` | model id the endpoint expects. Must accept image input for `observation_type: screenshot` — e.g. `deepseek-v4-flash-vision-exp` (plain `deepseek-v4-flash` is text-only) |
| `api_key` / `api_key_env` | LLM API key (gitignored config only), or name of an env var holding it |
| `extra_env` | extra env vars exported before the agent starts (other agent backends) |
| `extra_body` | extra request-body fields merged into every chat-completion call (e.g. reasoning controls) |
| `vm_provider` | OSWorld-V2 provider: `docker` (default), `vmware`, `aws`, ... No firecracker upstream |
| `path_to_vm` / `snapshot_name` | VM image path (provider-specific) and snapshot to revert to |
| `tasks` / `tasks_meta` | explicit task list (`[{"domain": "...", "id": "001"}]`) or a meta JSON (`{"domain": ["001", ...]}`) |
| `max_steps` / `max_minutes_per_task` | step cap and wall-clock cap per task (timeout salvages the trajectory) |
| `ready_wait_s` | settle time after reset before the agent starts (upstream uses 60) |
| `sleep_after_execution` | pause after each action, upstream default behavior |
| `record_reads` | record fanotify read events (default true) |
| `trace_include` / `trace_exclude` | guest path prefixes for write shadowing / extra exclusions |
| `shadow_max_bytes` | max size of a single file snapshotted into the shadow store |
| `shadow_budget_bytes` | total shadow-store budget (default 2 GiB); beyond it writes are recorded with size+sha256 but no content |
| `osworld_repo` | path to the OSWorld-V2 clone (default `../OSWorld-V2`) |
| `tmp_root` / `min_free_gb` | host temp root (never `/tmp`) and disk guard |
| `client_password` | guest sudo password (stock OSWorld image: `osworld-public-evaluation`) |

## Replay validation (null arm)

`replay_check.py` replays a frozen trajectory inside the OSWorld docker VM
with no state capture — validates that the extended replay_driver kinds
(marker/gui/read/write/edit-unified_diff) drive a real desktop to completion
before FC adapter work:

```bash
~/.venvs/osworld-gen/bin/python benchmarks/osworld-gen/replay_check.py \
    --config benchmarks/osworld-gen/gen-config.json --task 001 \
    --think-cap 0 --gui-mode exec [--verify] [--max-steps N]
```

Reported so far (docker provider, think-cap 0): task 001 — 49,859 steps in
~7 min, gui 149/149 rc=0, reads 99.7% present; task 012 — gui 120/150,
exec 2/3 (`sudo vim` is interactive — expected fail), reads 99.8% present;
edit failures concentrate on Thunderbird-internal state files (app rewrites
them nondeterministically). `--verify` uploads recorded screenshots and logs
GUI-VERIFY mean-abs-pixel-diff per gui step.

## Known limitations (spike scope)

- fanotify marks the whole mount; path filtering is userspace, so heavy
  desktop I/O costs some CPU in the guest daemon. Kernel-side subtree ignores
  are used for /proc /sys /dev /run only.
- exec capture without auditd sees interactive bash only (the dominant agent
  vector); osworld-server-spawned processes need auditd.
- GUI replay is quasi-deterministic: same snapshot, same app versions, and
  cached network assets are prerequisites. `gui` steps replay through the
  osworld-server `/execute` channel, not pyautogui on the host.
- Guest/host clock alignment is offset-based (~1s accuracy); effect
  attribution to a specific agent step may shift by one step under skew.
