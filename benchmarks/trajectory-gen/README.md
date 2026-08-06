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
  to the LLM API (verified 2026-08-06 on the gate host: bridge has no
  egress, host network works).
2. node + pi are prepared **once on the host** under `tmp_root`
  (`<tmp_root>/node-v<ver>/`) and bind-mounted read-only at `/opt/node` —
  no per-instance npm install, nothing written into the container layer.
3. A per-instance workdir under `tmp_root` is bind-mounted at `/work`
  (prompt.md, pi-home/models.json, sessions/). pi runs headless in
  `/testbed` on the problem statement (`pi -p`), with
  extensions/skills/prompt-templates/context-files disabled for
  reproducibility. `PATH` is `/opt/node/bin` + the image's
  `/opt/miniconda3/envs/testbed/bin` + image defaults — the image's own
  PATH carries only conda base, and pytest/repo deps live in the
  `testbed` env (verified against the astropy image).
4. The session converts with `pi_session_to_replay.py` into
  `<iid>.steps.jsonl` — `think` / `exec` / `write` / `edit` steps with
  recorded think gaps (assistant message ts = stream start, entry ts =
  stream end; verified against a real session).
5. Writes `<iid>.meta.json` with provenance (model, provider, pi/node
  versions, image digest, timing, step stats), then **removes the
  workdir and prunes the image** (`prune_images_after_run`).

**Disk rule: nothing touches `/tmp`.** All temp files live under
`tmp_root` (default `/mnt/disk/tmp/trajgen`): the node tarball and
extracted runtime, the npm cache, and every per-instance workdir (which
is deleted after its artifacts are extracted). A disk guard
(`min_free_gb`) aborts before pulling if space is short. The only
root-filesystem consumption is the pulled image itself, and only for
the duration of one instance when pruning is on.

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
| `node_version` | pinned node runtime for the containers |
| `tmp_root` | where ALL temp files live (node runtime, npm cache, per-instance workdirs). Default `/mnt/disk/tmp/trajgen`. Never `/tmp` |
| `prune_images_after_run` | `docker rmi` each image after its instance finishes — peak disk is one image instead of the whole set |
| `min_free_gb` | disk guard: abort before pulling if /var/lib/docker or tmp_root has less free |
| `concurrency` | worker threads (instances in parallel). Peak image disk ≈ concurrency × ~6.5 GB on /var/lib/docker — keep it ≤ 4 on this host (38 GiB free) unless docker's data-root moves to /mnt/disk |
| `instances` | explicit instance id list; empty = first `instance_count` of the dataset |
| `max_minutes_per_instance` | hard cap per run; on timeout the session is salvaged and marked `timed_out` |
| `workdir` | output directory (under `benchmarks/trajectory-gen/`), per-run subdir |

### Full-corpus (500 Verified) runs

Set `"instance_count": 500`. Realistic expectations (2026-08-06 host):

- **Wall time**: ~15–18 h at concurrency 4 (per-instance 1–30 min + pulls;
  concurrency 1 would be ~60–70 h).
- **Docker Hub rate limits** are the binding constraint: anonymous pulls
  are ~100/6h/IP, authenticated ~200/6h. 500 distinct images means you
  should `docker login` first; the driver retries failed pulls with
  60s/300s/900s backoff and records persistent failures as instance
  failures (re-run them later with `--only`).
- **Disk**: pruning keeps peak ≈ concurrency × ~6.5 GB; the guard aborts
  before pulling below `min_free_gb`. For higher concurrency, move
  docker's data-root to /mnt/disk (needs sudo; not done by the driver).
- **Cost**: tens of dollars at deepseek-flash prices; hundreds for a
  frontier model.
- Failed instances are re-runnable: `grep -l '"status": "failed"' out/<run>/*.meta.json`,
  collect their ids into `"instances"`, and rerun with a fresh `run_id`.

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
