# toolathlon-gen — Toolathlon trajectory generation for agent-state replay

Generates agent trajectories for the 15 offline-replayable tasks of the
Toolathlon benchmark (cloned at `benchmarks/Toolathlon`, tasks under
`tasks/finalpool/`) and converts them into the same `.steps.jsonl` replay
schema used by the SWE-bench (`benchmarks/trajectory-gen`) and terminal-bench
(`benchmarks/terminal-bench-gen`) families, consumable by
`benchmarks/agent-state/harness.py`.

## Why only 15 tasks

Toolathlon's 108 finalpool tasks are MCP tool-use tasks; most depend on
external SaaS (notion, github, google-*, snowflake, ...) or self-hosted
service containers (canvas, poste mail, woocommerce, kind k8s) whose state
lives outside the workspace filesystem. The 15 tasks in
`toolathlon-tasks.json` were verified fully offline: local-effect MCP
servers only (filesystem/terminal/pdf-tools/excel/word/pptx/memory/
howtocook), no `web_search`, no credentials, local-only preprocess and
evaluation. Information sources that the official harness serves over MCP
are materialized as plain workspace files at seed time (howtocook recipe
DB, memory.json), so the pi agent works purely with bash/file tools.

Note: the HF dataset `hkust-nlp/Toolathlon-Verified_Trajectories` is NOT
usable for this pipeline (gated, no-redistribution terms, chat-format
message logs with no fs-effect capture). We generate our own, like we did
for OSWorld.

## Layout

- `toolathlon-tasks.json` — registry of the 15 tasks (shared image,
  workspace `/workspace`, per-task seed/prompt notes, replay_class).
- `seed_workspace.py` — builds a task's initial workspace host-side:
  copies `initial_workspace/`, runs the task's own `preprocess/main.py`
  (PYTHONPATH pointed at the Toolathlon repo so `utils.*` imports
  resolve), applies `seed_extra` (howtocook data). Used by generate.py,
  replay_check.py, and future fixture builds.
- `generate.py` — runs pi headless inside the task image,
  one container per task, workspace seeded at `/workspace`; converts the
  pi session with `../trajectory-gen/pi_session_to_replay.py`.
- `Dockerfile.agentstate` — derivative of the Toolathlon task image
  (`toolathlon-task-image-agentstate:20260909`) preinstalling the Python
  libs the tasks need (openpyxl/pandas/pdfplumber/python-docx/python-pptx/
  PyPDF2/PyMuPDF/xlrd/Pillow) plus unzip/poppler-utils. Without it agents
  `pip install` at generation time (network on) and every such step
  diverges at replay time (`--network none`) — the same failure class the
  terminal-bench family lost 19/50 trajectories to.
- `freeze.py` — copies a generation corpus into `frozen/` + FREEZE.json
  (frozen/*.steps.jsonl are gitignored data artifacts).
- `replay_check.py` — null-arm replay validation: each frozen trajectory
  in the task image with `--network none`, reporting rc histograms and
  network-dependent steps (the divergence gate before harness adoption).
- `replay_fidelity.py` — pairs replay rcs with generation-time pi
  toolResult.isError flags to separate faithful replays of the agent's own
  failed iterations from true environment divergence (port of
  terminal-bench-gen/replay_fidelity.py).
- `fetch_howtocook_assets.sh` — one-time, online: fetches the pinned
  HowToCook-mcp package and extracts `all_recipes.json` (needed only by
  `dietary-health`).

## Usage

```bash
# one-time
docker pull docker.io/lockon0927/toolathlon-task-image:1016beta
docker build --network host -f Dockerfile.agentstate \
    -t toolathlon-task-image-agentstate:20260909 .   # host net: no bridge egress here
bash fetch_howtocook_assets.sh            # only needed for dietary-health
cp gen-config.example.json gen-config.json  # fill in provider/base_url/model/api_key

# dry-run (no API key needed): lists tasks + seeded workspace stats
python3 generate.py --config gen-config.json --dry-run

# generate (all 15 tasks, or a subset)
python3 generate.py --config gen-config.json [--only arrange-workspace,imagenet]

# freeze + validate offline replayability
python3 freeze.py [--corpus out/<run_id>]
python3 replay_check.py --all             # or --task <name>
python3 replay_fidelity.py --all          # faithful vs DIVERGED classification
```

## First frozen corpus (2026-09-09, deepseek-v4-flash, thinking=high)

515 steps over 15/15 tasks (`out/20260909-130632`). Null-arm replay:
10/15 trajectories with zero failing steps; fidelity pass shows **14/15
fully faithful** (the 4 remaining failing steps are the agent's own failed
iterations, reproduced with matching rc). Only `cooking-guidance` carries
one diverged step (a read-only `pip list | grep; find /` probe whose rc is
environment-sensitive) — registry `replay_class: "low"`; the other 14 are
`"clean"`.

Output per run: `out/<run_id>/{gen-config.snapshot.json,
<task>.prompt.md, <task>.steps.jsonl, <task>.meta.json,
<task>/sessions/*.jsonl}`.

## agent-state integration (landed 2026-09-09)

- `benchmarks/agent-state/adapters_toolathlon.py` — arms `ta-null`
  (docker `--network none`, seeded workspace mounted at /workspace),
  `ta-agentvfs-fc` (RAFS packs from `fc_fixture_toolathlon.sh`), and
  `ta-agentenv-fc` (per-task images `localhost:5050/toolathlon-ta-<task>`
  pushed by `toolathlon_agentenv_images.sh`).
- Plumbing: `toolathlon_rootfs_export.sh` (one shared 8.1G rootfs),
  `fc_fixture_toolathlon.sh` (hardlinked per-task injection + seeded
  workspace + baked shapes), `guest-init-toolathlon.sh`,
  `toolathlon_matrix.sh`, and the regression gate
  `scripts/gate27-toolathlon-matrix.sh` (4 diverse tasks × 3 shapes).
- First gate run: **28/28 green** (`/mnt/disk/tmp/gate27-toolathlon`,
  2026-09-09): 4 ta-null references + 12 ta-agentvfs-fc + 12
  ta-agentenv-fc cells. agentvfs-fc vs agentenv-fc medians: linear
  checkpoint 113 vs 418 ms, rollback 274 vs 493 ms, fork 1.7 vs 3.7 s;
  agentenv's no-dedup store writes ~8–25× more bytes per cell, the §3d
  storage trade-off reproduced on this family.
- Only `replay_class: "clean"` tasks enter the matrix (14 tasks;
  cooking-guidance stays out until its one env-sensitive probe step is
  registered in `ACCEPTED_RC_DIVERGENCE`).

## Licensing note

The Toolathlon repo ships no LICENSE; task assets are used here only to
generate our own trajectories. Do not redistribute Toolathlon task data or
the HF trajectory dumps; the frozen `.steps.jsonl` we produce are our own
artifacts (same distribution model as the terminal-bench family: tarball).
