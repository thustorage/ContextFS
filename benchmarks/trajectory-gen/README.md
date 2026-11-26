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
  When `"trace"` is enabled, the fs/exec tracer
  (`benchmarks/osworld-gen/guest/osw_trace.py`) runs inside the container
  for the duration of the pi run (needs `--cap-add SYS_ADMIN`, added
  automatically), writing fanotify read/write events + shadowed content to
  `/work/trace`; `agent_start`/`agent_end` marks bracket the pi run. An
  instance whose tracer fails to start falls back to session-only
  conversion (`trace_error` in the meta), never to a failed cell.
4. The session converts with `pi_session_to_replay.py` into
  `<iid>.steps.jsonl` — `think` / `exec` / `write` / `edit` / `read` steps
  with recorded think gaps (assistant message ts = stream start, entry ts =
  stream end; verified against a real session). Read-only tool calls
  (read/grep/find/ls) are KEPT by default (2026-09 corpus decision: read
  trajectories are part of the workload): `read` becomes a native `read`
  step, grep/find/ls become reconstructed `exec` commands
  (`--drop-readonly` restores the legacy drop behavior). With tracing on,
  conversion runs `session_trace_to_replay.py` instead: the session merges
  with the trace — traced writes/edits become content-carrying steps
  (recorded bytes; the offline-replay source for network-step outputs such
  as pip installs), deduped against the session's own write/edit steps;
  traced reads become `read` steps with `"source":"trace"` (part of the
  frozen I/O record; the replay driver skips them by default,
  `AGENTSTATE_TRACE_READS=1` re-enables); the raw event stream is kept as
  `<iid>/trace-events.jsonl` (the shadow store is not — its content is in
  the steps).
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
| `include_readonly` | keep read-only tool calls as steps (default true since 2026-09; `false` restores the legacy drop) |
| `trace` | fs/exec tracing: `enabled`, `include`/`exclude` path lists, `shadow_max_mb` per-file and `shadow_budget_mb` total content caps |
| `resume` | skip instances with an ok/timed_out meta already in the run's out dir (default true; lets an interrupted 500-task run restart in place) |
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
- Failed instances are re-runnable: with `resume` (default) just rerun the
  same config — completed instances are skipped. Or
  `grep -l '"status": "failed"' out/<run>/*.meta.json`,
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
  <iid>/trace-events.jsonl   # raw fs/exec trace (only when "trace" enabled)
```

After generation, review the trajectories for realism (spec R3), then
freeze: the chosen `.steps.jsonl` + `.meta.json` become the
published artifact. State-verb annotations (`checkpoint`/`fork`/`rollback`)
are added at replay-annotation time, not here.

## Fidelity gate (pre-freeze)

`replay_check.py` null-arm-replays each generated trajectory inside its own
eval image with `--network none`, then pairs every session step's replay rc
with its generation-time pi `toolResult.isError` (faithful / faithful-failure
/ DIVERGED / diverged-benign) and assigns a `replay_class` (clean / low / high)
for the freeze registry. Trace-sourced steps are histogrammed but not paired.

```bash
python3 replay_check.py --only pytest-dev__pytest-5631          # smoke
python3 replay_check.py --run-dir out/qwen500-full-io --all --concurrency 4
```

Reports land in `/mnt/disk/tmp/swereplay/<iid>-<ts>/report.json` +
`summary-<ts>.json`. Images are re-pulled (they were pruned at generation)
and pruned again after each replay (`--keep-images` to retain).

## Freeze

`freeze.py` promotes a run dir to `frozen500/` (steps + metas + prompts —
gitignored, tarball-distributed) and writes the tracked `frozen500/FREEZE.json`
manifest: per-instance provenance (provider/model/thinking, image digest), step
stats, and the gate's `replay_class`. Raw sessions and trace-events.jsonl stay
in the run dir and the tarball (the steps already carry the merged trace).

```bash
python3 freeze.py    # defaults: out/qwen500-full-io -> frozen500/
```

## Real-workload collaboration replay (Gate39)

`collaboration_replay.py` consumes the frozen sessions/steps without calling an
LLM. It restores exact assistant-turn/tool-call provenance, replays the selected
`clean` episode through a real `agentvfs-repo` HostWorkspace, and commits at
mutating tool boundaries. The image digest, frozen base's ancestry of the
seeded HEAD (including any SWE-bench setup commits), executable-step
completeness, and generation-vs-replay tool error classes are checked. A fresh
materialization of the final replay commit is compared with the replayed
workspace by path, type, mode, and content hash. Containers run as root to match
the generation environment, including traced writes outside the repository. At
each quiescent checkpoint `/testbed` is re-owned to the host uid so the
HostWorkspace can harvest and materialize it safely; effects outside `/testbed`
are replayed for fidelity but are not part of the repository commit. Git's
`safe.directory` is set only through the replay process environment for this
known workspace, so ownership normalization cannot change Git command results.

The collaboration stage uses only recorded write/edit effects. It derives A/B
same-file alternatives, an independent C source, and an independently advancing
integration parent. A clean automatic merge is checked against the recorded B
version or an independent non-overlapping text-merge oracle; a conflict instead
checks durable resolution and replan/continue. Both paths check authority
SIGKILL recovery, idempotent recovery, GC, final content, ancestry, and
provenance. This is
**real single-agent LLM output with a derived branch topology**, not a natural
multi-agent trace or a live task-success evaluation.

```bash
cargo build -p agentvfs --locked --bin agentvfs-repo
AGENTVFS_REPO_BIN="$PWD/target/debug/agentvfs-repo" \
  python3 benchmarks/trajectory-gen/collaboration_replay.py \
  --instance django__django-14404 --out-dir out/gate39-real-workload --census

# Unit, provenance, and real-authority tests (no Docker or model):
AGENTVFS_REPO_BIN="$PWD/target/debug/agentvfs-repo" \
  python3 benchmarks/trajectory-gen/test_collaboration_replay.py

# Full gate:
bash scripts/gate39-real-workload-collaboration.sh
```

The run directory contains `gate39-report.json`, `corpus-census.json` when
`--census` is enabled, replay/commit logs, and the durable store. Docker image
pulling is the only online operation when the pinned image is not already
present. TLS and per-branch ACLs are not part of this trusted local validation.

## Representative matrix, folding evidence, and mixed cell (Gate40)

Gate40 freezes four representative `clean` episodes rather than selecting new
cases by their outcomes: `django__django-14404`, `django__django-14855`,
`astropy__astropy-14096`, and `matplotlib__matplotlib-13989`. It runs each full
host replay/collaboration path independently, continues past individual episode
failures, and writes an aggregate `matrix-report.json` with replay, provenance,
conflict, resolver, and materialization metrics.

`folding_evidence.py` then reads the persisted annotated steps and commit logs
to measure real multi-session edit chains and distinct heads per turn/tool call.
The current replay records provenance but does not emit AVC3 `edit_ops`, so
these are folding candidates, not measured operation compatibility or merge-rate
improvements.

```bash
# Representative host matrix (sequential episodes, partial-failure report kept):
AGENTVFS_REPO_BIN="$PWD/target/debug/agentvfs-repo" \
  python3 benchmarks/trajectory-gen/collaboration_matrix.py \
  --out-dir out/gate40-real-workload-matrix

# One real-effect three-guest Firecracker/virtio-fs mixed cell:
python3 benchmarks/trajectory-gen/collaboration_mixed.py \
  --out-dir out/gate40-real-workload-mixed

# Full gate, including all adapter tests and folding analysis:
bash scripts/gate40-real-workload-matrix.sh
```

The mixed cell writes the same real A/B/C effects through three independent
Firecracker/virtio-fs guests, injects the corresponding real base files, and
verifies the final B/C/integration-parent digests in a fresh guest after conflict
resolution, authority recovery, and GC. The default p147 Gate38 behavior remains
a separate regression arm. All Gate40 collaboration topologies are derived from
single-agent trajectories; no natural multi-agent or live-model claim is made.

## AVC3 capture and multi-commit folding (Gate41)

Gate41 saves a pre-image immediately before each original Pi `edit` step. The
collaboration adapter constructs byte-range operations only when every old string
is unique in that pre-image, original-coordinate ranges do not overlap, all AVC3
size/count caps hold, and the operations exactly reproduce the checkpoint
post-image. Each operation is also compared with the read-only commit DTO after
persistence. Failures become explicit snapshot fallbacks in the replay metrics;
write/exec-derived effects are never guessed into operations.

The Rust merge path accepts direct single-parent operation chains of bounded
length. Every changed link must satisfy `parent tree + operations == current
tree`; neutral commits are allowed, while missing/tampered logs, merge commits,
unsupported shapes, oversized inputs, and failed replay fail closed. Multi-commit
chains are normalized into base-coordinate byte ranges and then use the existing
three-way operation merge and expected-old CAS publication. The commit DAG is not
rewritten.

```bash
bash scripts/gate41-multi-commit-folding.sh
```

The real matrix uses Django's turn 18/20/24 write/write/edit chain and Astropy's
turn 12/23/30 edit/edit/edit chain. Reports count captured operations and
fallbacks separately from automatic-merge outcomes. Real operation capture does
not by itself prove a merge-rate improvement.

## Shared-pivot final-state merge evaluation (Gate43)

Gate43 finds a pivot in a real Pi edit sequence where two different later edits
can independently apply to the same pivot state. It publishes the pivot chain
once and creates both alternative heads from that exact commit. Every merge plan
must name the shared pivot as `base` and the two published heads as `ours` and
`theirs`.

Two arms evaluate standard final-state three-way merging. The operation arm
commits each alternative with its exact `edit_ops`; the snapshot arm commits the
byte-identical final tree without operations. Both arms therefore have the same
merge-base and final trees, and only operation metadata differs. This is not a
multi-commit folding evaluation.

Independent oracles start at the shared pivot. The operation oracle applies the
recorded operations and diagnoses whether exact operation merging is possible;
a conflict there may legitimately fall back to text or another final-state
merge. Both automatic arms must match the independent final-state oracle derived
from the pivot and final trees. Conflicted merges are explicitly resolved and
checked against the selected alternative.
Fresh materialization, two-parent ancestry, resolver work, restart recovery, and
GC are verified for both arms.

The fixed matrix retains scikit-learn-11310, sympy-21847, sympy-19954,
sympy-13480, django-16667, and matplotlib-26113. Unsupported sequences remain
`supported=false`; infrastructure errors remain failures rather than being
hidden or reclassified.

```bash
bash scripts/gate43-shared-pivot-merge.sh
```

Gate42 is superseded. It republished the pivot separately in each arm with
different timestamps and commit hashes, leaving the original base as merge-base.
Its historical reports therefore do not establish shared-prefix semantics, a
folding benefit, or a need for log-preserving normalization. P152's
distinct-position insertion bugfix and the reusable operation/test infrastructure
remain valid.

Formal Gate43 evidence is in `out/gate43-shared-pivot-merge-final-r2/`.
Across six fixed episodes, four are supported and two remain unsupported. All
four supported cases are `ready` in both arms, with all shared bases and final
trees verified and zero resolver interventions. `operations_changes_outcome=0`,
so operation metadata changes no outcome in this corpus. Django-16667 also shows
why fallback matters: its exact operation oracle conflicts, but the operation
arm still succeeds through final-state merging and matches the final-state
oracle. No multi-commit folding is evaluated or required by these results.


## Layered real-workload merge, resolution, and rebase (Gate45)

`layered_workload_eval.py` reuses the real Django-14404 A/B full-write versions
with the corrected shared-base topology. It verifies an agent-selected
two-parent text merge, a single-parent rebase onto the recorded B commit, and
binary regeneration by compiling the recorded Python source with deterministic
`py_compile` settings. Fresh content, ancestry, old-head retention, GC, authority
SIGKILL recovery, and fresh materialization are checked. The evaluation uses the
recorded effects without repeating the full trajectory replay and makes no
natural multi-agent or live-model claim.

The frozen clean corpus has no JSON path with either two distinct full-write
versions or an independent Pi edit alternative chain. The JSON scenario remains
`supported=false` rather than being replaced with synthetic evidence. Binary
`.pyc` files are regenerated from real source, not semantically merged.

```bash
bash scripts/gate45-layered-workload.sh
```

Formal evidence is under `out/gate45-layered-workload-final/`. Gate45 passes 3/3
with real text merge/rebase, deterministic binary regeneration, and the
unsupported JSON result retained.
