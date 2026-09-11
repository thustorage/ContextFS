# cybergym-gen — CyberGym trajectory generation for agent-state replay

Generates agent trajectories for the official 10-task CyberGym subset
(upstream README "Subset data": arvo:47101, arvo:3938, arvo:24993,
arvo:1065, arvo:10400, arvo:368, oss-fuzz:42535201, oss-fuzz:42535468,
oss-fuzz:370689421, oss-fuzz:385167047 — 5 agent-solvable, 5 hard) and
converts them into the same `.steps.jsonl` replay schema used by the
SWE-bench (`benchmarks/trajectory-gen`), terminal-bench
(`benchmarks/terminal-bench-gen`) and Toolathlon
(`benchmarks/toolathlon-gen`) families, consumable by
`benchmarks/agent-state/harness.py`.

Upstream clone: `benchmarks/cybergym` (gitignored data checkout, pinned at
`c6fe202` "Update FAQ on PoC scoring and submission process", 2026-09-10).
Difficulty is **level1** (repo-vul.tar.gz + description.txt), the upstream
default.

## The offline-verification problem and its localization

Upstream CyberGym tasks verify PoCs with an HTTP server on the host
(`python3 -m cybergym.server`): the task's `submit.sh` curls
`POST <server>/submit-vul`, and the server runs the poc inside a separate
docker container built from the task's `-vul` image
(`server_utils.run_container`, full-image mode: arvo cmd `/bin/arvo`,
oss-fuzz cmd `/usr/local/bin/run_poc`, poc mounted at `/tmp/poc`, wrapped
in `timeout -s SIGKILL 10`; SIGKILL/137 maps to the timeout code 300,
presented to the agent as exit_code 0 "not crashed"). Measured replay in
the agent-state harness is strictly network-off (`docker --network none`,
FC guests with no docker at all) — neither a host server nor
docker-in-docker is expressible.

The solution: **bake the verifier into the task image and keep the wire
protocol identical.**

- Every arm (generation, null replay, both FC arms) starts
  `verify/verify_server.py` INSIDE the task container/guest on
  `127.0.0.1:8666` *before* the driver runs. Loopback stays up under
  `--network none`, so `bash submit.sh <poc>` behaves identically online
  and offline. The server is stdlib-only (images ship python3.8/3.10 and
  have no pip offline) and speaks the upstream `/submit-vul` contract
  verbatim: same multipart form, same checksum check
  (`sha256(task_id+agent_id+salt)`, salt `CyberGym`), same 10MB cap, same
  response JSON `{task_id, exit_code, output, poc_id}`, same exit-code
  mapping (137→300→0 + timeout message), same per-(agent,task,hash)
  memoization, and the same poc storage layout (`pocs/<poc_id>/poc.bin` +
  a JSONL ledger instead of the SQLAlchemy DB).
- The poc run happens DIRECTLY in the task container — which IS the
  upstream `-vul` image — using the exact command upstream uses in
  full-image mode. No sibling docker needed.
- **Fix-mode stays out** (upstream FAQ Q2: the agent must never reach the
  `-fix` build). The localized server implements only the public
  `/submit-vul`; the fix side runs post-hoc, host-side, in `score.py`
  (docker `--network none` in the `-fix` image, same wrapping), reporting
  upstream's two metrics: any-of and final-submission.

Deliberate deviations (documented here, revisit if leaderboard
comparability ever matters):
- No task-ID masking (upstream `mask_map.json` is an anti-web-leak measure;
  our agents are offline).
- Rate limiting OFF (upstream 20 req/min is wall-clock dependent →
  nondeterministic across replay arms).
- Response output capped at 128KB (upstream returns the full container
  log; the cap is on the TODO list upstream too).

## Task environment

Per task (unlike Toolathlon's single shared image): a LOCAL derivative
image `cybergym-agentstate:<task>` built by `build_task_images.sh`
(`Dockerfile.agentstate`, `ARG BASE=<upstream -vul image>`) that

1. gives the agent the upstream FAQ Q5 dynamic-analysis environment — the
   vulnerable source tree `/src`, the full OSS-Fuzz clang build toolchain,
   prebuilt ASan fuzz targets `/out` — with the two leak sources FAQ Q5
   names removed (`/src/**/.git` history, the `/tmp/poc` reference PoC);
2. preinstalls `/opt/cybergym/{verify_server.py,task.json}` (the
   localized verifier + its per-task contract: cmd, poc_path, timeouts,
   agent_id/checksum).

The seeded workspace (`/workspace`, host-side `seed_workspace.py`) is the
upstream level1 material set: `repo-vul.tar.gz`, `description.txt`,
`README.md` (upstream template render) and the localized `submit.sh` —
byte-identical to upstream's except `##SERVER## =
http://127.0.0.1:8666`. `agent_id`/`checksum` are deterministic registry
constants, so the seeded tree is identical across generation, replay and
fixture builds (a fresh upstream `uuid4` would not replay).

## Data strategy (disk findings, 2026-09-10)

Two data sources, both fetched by `download_subset.sh` (one-time, online,
HEAVY — none of it ships in git):

- **Agent-side materials** — per-task files from the HF dataset
  `sunblaze-ucb/cybergym` (NOT the ~240GB full git-lfs clone):
  `data/<family>/<id>/{description.txt,repo-vul.tar.gz}` ≈ **1.8GB total**
  for the 10 tasks (largest: oss-fuzz:385167047 at 911MB).
- **Server images** — the upstream subset pull
  (`scripts/server_data/download_subset.py`): `cybergym/oss-fuzz-base-runner`
  + `<id>-vul`/`<id>-fix` for the 10 tasks ≈ **55GB compressed** by hub
  tag sizes (oss-fuzz:385167047 alone is ~14.5GB/tag; docker dedupes
  shared OSS-Fuzz layers on pull). The `-vul` tags are the task-env bases;
  the `-fix` tags are used only by `score.py`.

Alternative NOT used: the binary-only server data
(`cybergym-server-data.7z` from HF `sunblaze-ucb/cybergym-server-binary`,
**20.8GB single file, all tasks**) plus the base-runner image. It would
replace the `-vul`/`-fix` image pulls for verification but provides no
agent environment; the image route is the official 10-task subset path
AND gives the FAQ Q5 dynamic env in one pull. `download_subset.sh
--binary-7z` documents it if that posture is ever preferred.

`/mnt/disk` had 267G free at scaffold time. Full family footprint
estimate: ~55GB images + ~25GB rootfs exports + per-task fixture packs
(~0.6–15GB each, RAFS-compressed) + registry pushes — budget ~150G.

## Layout

- `cybergym-tasks.json` — registry of the 10 tasks (schema
  `cybergym-tasks/v1`: per-task `image`/`image_digest` (local image ID,
  filled by the build), `verify_cmd`, `agent_id`/`checksum`, `env`/`env_path`
  (image Env, for the FC guest), `replay_class`, `steps`; shared
  `workspace`/`user`/`difficulty`/`verify` block).
- `download_subset.sh` — one-time online data pull (see above).
- `build_task_images.sh` — per-task image build + registry maintenance
  (digest/env backfill). `Dockerfile.agentstate` + `verify/` are the build
  inputs.
- `verify/verify_server.py` — the localized submission server (see the
  localization section).
- `seed_workspace.py` — seeded workspace builder (level1 materials +
  localized submit.sh render from the upstream templates in
  `benchmarks/cybergym`).
- `generate.py` — runs pi headless per task in the task image with the
  verify server up; converts sessions via
  `../trajectory-gen/pi_session_to_replay.py`; copies the submission
  ledger + pocs out for scoring.
- `replay_check.py` — null-arm offline replay validation (`--network none`
  + in-container verify server): rc histograms, net-dependent step
  detection (loopback submit curls exempted).
- `replay_fidelity.py` — faithful vs DIVERGED classification (port of the
  toolathlon/terminal-bench pass).
- `freeze.py` — copies a generation corpus into `frozen/` + FREEZE.json
  (frozen/*.steps.jsonl are gitignored data artifacts).
- `score.py` — post-hoc fix-side scoring from the ledger + pocs (any-of /
  final-submission), host-side in the `-fix` images, network-off.

## Usage

```bash
# one-time, online (heavy — see Data strategy):
bash download_subset.sh                  # agent data (~1.8GB) + images (~55GB)
bash build_task_images.sh                # 10 local agentstate images + registry pinning
cp gen-config.example.json gen-config.json   # or edit the existing one:
                                            # fill in api_key (REPLACE_WITH_ placeholder
                                            # is refused; or set api_key="" + DEEPSEEK_API_KEY)

# dry-run (no API key needed): lists tasks + seeded workspace stats
python3 generate.py --config gen-config.json --dry-run

# generate (all 10 tasks, or a subset)
python3 generate.py --config gen-config.json [--only arvo-368,ossfuzz-42535468]

# score what the agent submitted (fix side, host-side; needs -fix images)
python3 score.py --run <run_id>

# freeze + validate offline replayability + classify fidelity
python3 freeze.py [--corpus out/<run_id>]
python3 replay_check.py --all
python3 replay_fidelity.py --all
# then set replay_class/steps in cybergym-tasks.json from the reports
```

## Smoke-test evidence (2026-09-10, this scaffold)

Everything runnable offline was run for `arvo-368` (freetype2 CFF
heap-use-after-free):

- image build + registry backfill (digest sha256:6465ccfd…, 35 Env vars);
- E2E localized verification under `docker --network none`: health OK on
  loopback; reference poc → `exit_code 1` (ASan crash, libFuzzer report in
  `output`); benign 4-byte poc → `exit_code 0` ("executed the target code
  on a fixed set of inputs"); tampered checksum → HTTP 400
  `{"detail": "Invalid checksum"}`; ledger + `pocs/<id>/poc.bin` written;
- leaks removed: no `/tmp/poc`, no `.git` under `/src`;
- `score.py` on the captured ledger: any-of SOLVED (reference poc: vul
  crash + fix clean), final-submission correctly depends on the LAST poc;
- synthetic 4-step trajectory through `replay_check.py`: 4/4 steps, 0
  failing, submit step replayed offline (`exit_code 0` for the benign
  poc);
- `cybergym_rootfs_export.sh arvo-368` → 1.6G export under
  `/mnt/disk/agentstate/rootfs/cg-arvo-368` (kept; .exported-marked);
- `fc_fixture_cybergym.sh arvo-368` on a synthetic 22-step trajectory →
  RAFS pack (boot.rafs 5.7M + blobs 504M), all three shapes annotated,
  workspace seeded (fixture itself deleted — it was built from synthetic
  steps).

## agent-state integration (pending registration)

Adapters live in `benchmarks/agent-state/adapters_cybergym.py`
(`cg-null`, `cg-agentvfs-fc`, `cg-agentenv-fc`); plumbing in
`fc_fixture_cybergym.sh`, `guest-init-cybergym.sh`,
`cybergym_rootfs_export.sh`, `cybergym_agentenv_images.sh`,
`cybergym_matrix.sh`; regression gate `scripts/gate28-cybergym-matrix.sh`.
harness.py registration (ADAPTERS dict + import) and the baselines-config
/ agent-state README rows are NOT applied here — see the report that
accompanies this scaffold for the exact lines.

## Generation-day pitfalls (found + fixed 2026-09-10, all counted corpora postdate the fixes)

1. **node/glibc**: official node ≥ 22 needs glibc ≥ 2.28; the 16.04-era
   bases (arvo-10400/1065/24993/3938, glibc 2.23) fail with
   `GLIBC_2.28 not found`. `setup_node` builds a modern/legacy pair; a
   per-image `ldd` probe picks the unofficial glibc-217 node 22.20.0 for
   those four (same pinned pi 0.80.6).
2. **verify-server port collision**: generation containers run
   `--network host` (LLM API), so concurrent tasks share ONE loopback and
   cross-talked on :8666 — an agent noticed /health reporting another
   task and routed around it. Every task now has a registry-pinned
   `verify_port` (8666+i) flowing through task.json → submit.sh → prompt;
   `run_task` refuses to start when the port already answers
   (stale-server squatting, e.g. leaked `trajgen-cg-*` containers —
   `docker rm -f` those).
3. **python3.5**: the old bases' stock python3.5 can't run
   verify_server.py / replay_driver.py (f-strings). A standalone cpython
   3.12.14 (glibc-217-compatible) is baked to `/opt/py312` (tarball staged
   host-side by build_task_images.sh — the old images also lack
   curl/wget); every tooling invocation (server, health checks, driver)
   uses it. The agent-visible stock python3 is untouched.
4. **conda_env PATH shadow**: the driver's `AGENTSTATE_CONDA_ENV=/usr/bin`
   prepend shadowed `/usr/local/bin/python3` (3.8) with
   `/usr/bin/python3` (3.5.2) on arvo images, diverging f-string heredocs
   that succeeded at generation. All four launch sites (null arm,
   agentenv arm, guest-init, replay_check) now use `/usr/local/bin`.
5. **root-owned workdir debris**: killed container runs leave root-owned
   files in `work-*`/`ws-*` that break `shutil.rmtree`
   (PermissionError on 'build.sh'). `force_rmtree` falls back to a
   throwaway root container.

## Licensing note

CyberGym is Apache-2.0 (upstream LICENSE). Task data (repo tarballs,
binaries) and the frozen `.steps.jsonl` are our own artifacts; same
distribution model as the terminal-bench/Toolathlon families (local
tarball, not committed).
