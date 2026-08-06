# trajectory-gen — one-time SWE-bench trajectory generation via pi

Generates the frozen replay trajectories for the agent-state baselines
evaluation (`docs/superpowers/specs/2026-08-06-agentvfs-agent-state-baselines-design.md`,
R3). This is the **one-time, online** step: it calls the LLM API and pulls
Docker images. No measured evaluation run ever does either — replay consumes
the frozen artifact offline.

## How it works

Per SWE-bench Verified instance:

1. Pulls `swebench/sweb.eval.x86_64.<instance>:latest` (repo at base commit,
  conda env baked in). Containers run with `--network host`: bridge egress
  is not guaranteed on every host, and the container needs outbound access
  to the npm registry and the LLM API (verified 2026-08-06 on the gate
  host: bridge has no egress, host network works).
2. Copies a pinned node tarball in and `npm install -g`s the pinned pi CLI
  (`@earendil-works/pi-coding-agent`, the same pi as `thirdparty/pi`).
3. Runs pi headless in `/testbed` on the instance's problem statement
  (`pi -p`), with extensions/skills/prompt-templates/context-files disabled
  for reproducibility. `PATH` is `/opt/node/bin` + the image's
  `/opt/miniconda3/envs/testbed/bin` + image defaults — the image's own
  PATH carries only conda base, and pytest/repo deps live in the
  `testbed` env (verified against the astropy image).
4. Extracts the pi session JSONL and converts it with
  `pi_session_to_replay.py` into `<iid>.steps.jsonl` — `think` / `exec` /
  `write` / `edit` steps with recorded think gaps (pi session messages carry
  Unix-ms timestamps; the 2024 public SWE-agent `.traj` format does not —
  that is why we generate).
5. Writes `<iid>.meta.json` with provenance (model, provider, pi/node
  versions, image digest, timing, step stats).

## Usage

```bash
cp gen-config.example.json gen-config.json   # then edit: api_key + model
# optional: check instances and image availability without spending API tokens
benchmarks/SWE-bench/.venv/bin/python generate.py --config gen-config.json --dry-run
# generate (tens of dollars for the default 8 instances with a frontier model)
benchmarks/SWE-bench/.venv/bin/python generate.py --config gen-config.json
# one instance only (smoke test)
benchmarks/SWE-bench/.venv/bin/python generate.py --config gen-config.json --only <iid>
```

Config fields:

| field | meaning |
|---|---|
| `provider` | pi provider name — any string for a custom endpoint (used in models.json); a built-in name (`anthropic`, `openai`, `google`) to use stock providers |
| `base_url` | third-party OpenAI-compatible endpoint (e.g. `https://api.example.com/v1`). **Set this and the driver writes a models.json custom provider** (`openai-completions` API) into the container; leave empty for built-in providers |
| `model` | model id the endpoint expects |
| `api_key` | the LLM API key (gitignored config only). Prefer `api_key_env` if you'd rather keep it in the environment |
| `reasoning` / `thinking` | does the model support extended thinking, and the pi thinking level to use. Third-party models: keep `false` / `off` unless the endpoint documents reasoning controls |
| `context_window` / `max_tokens` | model limits written into models.json |
| `compat` | OpenAI-compat quirk flags passed verbatim into models.json — see below |
| `pi_version` | pinned pi CLI version (host default 0.80.6) |
| `node_version` | pinned node tarball for the containers |
| `instances` | explicit instance id list; empty = first `instance_count` of the dataset |
| `max_minutes_per_instance` | hard cap per run; on timeout the session is salvaged and marked `timed_out` |
| `workdir` | output directory (under `benchmarks/trajectory-gen/`), per-run subdir |

### `compat` cheatsheet (third-party OpenAI-compatible endpoints)

Start with `{}`. If requests fail, the usual fixes (pi docs, `models.md`):

Note: `pi --list-models` does not show custom-provider models unless a
login is stored — that check ignores the CLI `--api-key`. This is cosmetic;
runs pass `--api-key` and work regardless (verified against a local stub).

| symptom | fix |
|---|---|
| server rejects the `developer` role | `{"supportsDeveloperRole": false}` |
| server rejects `reasoning_effort` | `{"supportsReasoningEffort": false}` |
| no usage stats / stream errors on `stream_options` | `{"supportsUsageInStreaming": false}` |
| server rejects `max_completion_tokens` | `{"maxTokensField": "max_tokens"}` |
| thinking via DashScope-style `enable_thinking` | `{"thinkingFormat": "qwen"}` |
| DeepSeek-style `thinking.type` | `{"thinkingFormat": "deepseek"}` |

## Output layout

```
out/<run-id>/
  gen-config.snapshot.json   # config with the API key redacted
  <iid>.prompt.md            # the exact prompt sent
  <iid>.steps.jsonl          # replay steps (spec format, no meta line)
  <iid>.meta.json            # provenance + stats
  <iid>/sessions/...         # raw pi session file(s)
```

After generation, review the trajectories for realism (spec R3), select 5–8
instances, then freeze: the chosen `.steps.jsonl` + `.meta.json` become the
published artifact. State-verb annotations (`checkpoint`/`fork`/`rollback`)
are added at replay-annotation time, not here.
