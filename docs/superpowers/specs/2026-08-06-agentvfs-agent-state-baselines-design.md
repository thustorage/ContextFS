# AgentVFS Agent-State Baselines: SWE-bench Trajectory-Replay Limitations Evaluation

- Status: **draft for review** (2026-08-06)
- Parent: `docs/explore.md` ("What Remains Open" — recorded product gaps);
  `docs/design/agent-state-as-a-file.md` (the agent-state claim this
  evaluation motivates)
- Discussion: 2026-08-06 — scope fixed with the user: agent-state axis
  (memory + filesystem together); four baselines (git worktree + CRIU,
  BranchFS + CRIU, DeltaBox, AgentENV) + AgentVFS; SWE-bench workload;
  pre-recorded trajectories, no live LLM. Decisions confirmed same day:
  all three trajectory shapes (linear / fanout / reset) are required;
  Firecracker is the only VM substrate (no QEMU arm); trajectories are
  **self-generated one time via the LLM API** (R3) and frozen as the
  replay artifact — no live LLM in any measured run, and no public
  trajectory source is used.

## Context

The landed and gated machinery (Gates 0–12) makes the agent-state claim:
fork a running sandbox — memory *and* filesystem — by reference, with
file-granular checkpoint/rollback/branch, CAS-shaped memory snapshots,
and cross-host lazy resume. The latex paper
(`docs/papers/agentvfs-latex/`) predates this: it describes filesystem
state only and explicitly declares process memory out of scope
(`3-Motivation.tex:121`). What is missing is the **measured limitations
analysis of existing agent-state approaches** — the evidence base that
motivates AgentVFS on the agent-state axis.

Two requirements shape the evaluation:

1. **Eliminate LLM interference.** No live model calls: nondeterminism
   and response-time variance would swamp the state-management numbers.
   Pre-recorded trajectories are replayed identically on every baseline.
   Precedent: Gate 10's deterministic-engine cross-mode oracle (identical
   trajectories and hit rates byte-for-byte across mechanisms).
2. **Every limitation is structural, then measured.** Each baseline is
   analyzed for the capability its contract cannot express, and every
   claim is then either demonstrated by a test arm or stamped
   "cannot express". An absence is a result, not a skip.

## Baselines and the limitation each is expected to expose

| Baseline | Shape | Expected structural limits (to be demonstrated, not assumed) |
|---|---|---|
| git worktree + CRIU | stock tools composed, process-level | no atomic memory↔fs pairing (two systems, two commit protocols); fs coverage gap (untracked artifacts, package installs invisible to git); CRIU dumpability refusals; no hardware isolation |
| BranchFS + CRIU | agent-fs composed, process-level | pairing gap and CRIU constraints as above; whole-file copy-up; mmap SIGBUS after commit/abort vs restored process mappings; no intra-branch history |
| DeltaBox | paired C/R, Firecracker (arXiv 2605.22781) | custom guest-kernel filesystem + patched CRIU (no stock images); layer-switch rollback is all-or-nothing (no one-file restore, no directory branch); no content addressing (no cross-sandbox/host dedup or lazy fetch); template-pool resident-RAM tradeoff. Split into **deltabox-paper** (cited numbers) and **deltabox-sim** (measured userspace simulation, `2026-08-06-deltabox-simulation-design.md`) |
| AgentENV | production VM fork (`thirdparty/AgentENV`) | block-level COW — no file-granular restore/branch; not content-addressed; monolithic memory snapshots per snapshot; crash-consistency vs fs-level checkpoint |
| AgentVFS (ours) | explore-branch machinery (Gates 0–12) | — |

Honesty constraints, recorded up front: DeltaBox's reported 14 ms
checkpoint / ≤6 ms template-fork restore beats AgentVFS's capture and
resume numbers — the tradeoff (resident template pool, custom kernel
filesystem, no distribution) is presented as a tradeoff table, not hidden.
AgentENV's block-rootfs shape gets clean-page sharing on restore that
AgentVFS pays the uffd machinery for (Gate 9b) — the known price of file
granularity.

## Verified facts (from recon, 2026-08-06)

- SWE-bench sizes: full 2,294 instances (12 Python repos); Lite 300;
  Verified 500 (human-validated, standard leaderboard set, full prebuilt
  x86_64 image coverage); Multimodal 617 (JavaScript/visual — out of
  scope); Multilingual 300. Dataset on HuggingFace
  (`princeton-nlp/SWE-bench_*`); harness checkout at
  `benchmarks/SWE-bench/`. Instances are drawn from **Verified** — the
  move to self-generated trajectories (R3) removes the public-source
  constraint that had pushed the set to Lite.
- Public SWE-agent trajectory sources, surveyed 2026-08-06 (the reason
  R3 is self-generation): the official `SWE-bench/experiments` repo has
  purged all `trajs/` folders (authenticated code search: 0 `.traj`
  files; its README still documents them — stale); the
  `getappmap/SWE-bench_experiments` fork (HEAD `99e56570`) retains two
  April-2024 Lite runs (300 trajectories each, GPT-4 / Claude 3 Opus,
  classic ACI format, **no per-step timestamps** — verified by sampling
  `astropy__astropy-12907.traj`); `SWE-bench/SWE-smith-trajectories` on
  HuggingFace (5,017 trajectories, SWE-agent + Claude 3.7 Sonnet) covers
  SWE-smith tasks, not SWE-bench instances, and stores fine-tuning chat
  transcripts (`messages` field), not raw action logs. No recent
  replayable SWE-bench trajectory exists publicly.
- DeltaBox design (from the paper): DeltaFS is a standalone Linux kernel
  filesystem with hot layer switching (rollback = layer switch,
  per-inode generation counters redirect active fds); DeltaCR is a CRIU
  extension (incremental dumps for durability + fork() from a bounded,
  LRU-evicted pool of frozen template processes for restore; async-warm
  thread absorbs post-restore COW faults). Reported: ~14 ms coupled
  checkpoint, ≤6 ms P95 template-fork restore, state-management overhead
  cut from 47–77% to 3–6% of trajectory time on SWE-bench MCTS
  workloads. Artifact availability: **unresolved — recon item R1**.
- AgentENV (`thirdparty/AgentENV`): `SandboxBackend` trait
  (pause/snapshot/fork, terminal-vs-recoverable capture errors,
  `src/sandbox/backend.rs:172-260`); Firecracker backend with
  `overlaybd_snapshot.rs` (block-level LSMT COW over ublk), `pool.rs`;
  memory snapshots monolithic per snapshot. Buildability on this host:
  **unresolved — recon item R2**.
- Replay-harness precedent: `benchmarks/agent-sim/` — per-method adapter
  drivers (`drivers/*.sh`) emitting one result schema (`perop.csv`,
  `totals.csv`, `summary.md`); exit non-zero on any failed verb. This is
  the fs-state-only predecessor of this evaluation's harness.
- Determinism caveat (Gate 9.7 stamp): guest page touches are not
  bit-exact deterministic — memory images are compared by size and
  latency, never by hash. The determinism contract covers commands,
  fs-visible effects, and the state-verb sequence only.

## Recon items (must close before budgets are frozen)

- **R1 — DeltaBox artifact. RESOLVED 2026-08-06 (no public artifact).**
  arXiv (2605.22781 v1/v2) and code search find only the paper and reviews
  of it; no DeltaFS module, no patched CRIU, no organization repository.
  Consequence: the DeltaBox row splits into `deltabox-paper` (cited
  numbers, clearly marked, never mixed with measured cells) and
  `deltabox-sim` (measured userspace mechanism simulation — spec
  `2026-08-06-deltabox-simulation-design.md`, code `baselines/deltabox-sim/`).
- **R2 — AgentENV build. PARTIALLY RESOLVED 2026-08-07.** Revision pinned:
  `thirdparty/AgentENV` at `07933a6` (v0.1.0-10-g07933a6, submodule).
  `cargo build --workspace` clean in 2m35s (rustc 1.94.0 stable,
  `/dev/kvm` present). Host kernel has `CONFIG_BLK_DEV_UBLK=m`
  (ublk_drv.ko present, not loaded). Remaining for the adapter phase:
  one-time root setup (`server --setup-host --runtime-user …
  --runtime-group …`, `modprobe ublk_drv`, deps provisioning), then one
  Firecracker snapshot→fork cycle as the smoke.
- **R3 — Trajectory source. RESOLVED 2026-08-06 (self-generated, one
  time, offline; per user decision).** No recent replayable public
  SWE-bench trajectory exists (survey above), so trajectories are
  generated once via the LLM API and frozen as the replay artifact:
  - **Harness: pi** (the vendored `thirdparty/pi` monorepo, run as the
    pinned `@earendil-works/pi-coding-agent` CLI inside the instance
    container). Its mutating built-in tools map 1:1 to replay steps
    (`bash` → `exec`, `write` → `write`, `edit` → `edit` with
    oldText/newText replacements); `read`/`grep`/`find`/`ls` are
    read-only — dropped in the original 8-instance frozen corpus (their
    latency still accumulates into think gaps), but KEPT as replayable
    steps since the 2026-09 full-I/O corpus regeneration (`read` →
    native `read` step, grep/find/ls → reconstructed `exec`), and an
    in-container fanotify fs/exec trace now records every read/write of
    the bash steps as well (`session_trace_to_replay.py`). Its session
    JSONL carries Unix-ms timestamps per message, so
    think gaps are recorded, not estimated — the 2024 public SWE-agent
    `.traj` format has no timestamps. Generator implemented at
    `benchmarks/trajectory-gen/` (driver + session converter, converter
    tested against the documented session format).
  - **One pinned frontier coding model + pinned parameters**, recorded
    in the artifact header; one attempt per instance; generation cost is
    tens of dollars for the whole set.
  - **Recording**: the pi session file, converted once into the JSONL
    replay format (Design 1) and frozen.
  - **Selection**: keep instances whose trajectory did substantive work
    (edits + test runs + ≥ 1 package install — the A2 probes need them);
    task resolution is not graded.
  - The frozen artifact is published with the paper's artifacts.
- **R4 — CRIU on this host. RESOLVED 2026-08-07.** Version pinned: **criu
  4.1.1** (Ubuntu questing debs; bookworm's 3.17 fails vdso kerndat on
  kernel 6.17 — deltabox-sim Dockerfile note). Dump/restore of the replay
  driver process tree (shell → python/pytest) is proven by Gate 13 G2/G3.
  Confinement list for all CRIU baselines (one list, three findings
  columns): no live network (replay requirement, removes --tcp-established
  cases); no external unix sockets; no GPU/device fds; the driver must not
  be a session leader (Gate 13 finding — session pins struct pid → criu
  EEXIST); template forks reap SIGCHLD (zombies pin pids for clone3
  set_tid); criu restore is a long-lived companion, not a oneshot. Any
  further refusal hit during the runs appends to this list as a finding.
- **R5 — rootfs extraction. RESOLVED 2026-08-07 (paths pinned).** The
  canonical instance env is the swebench image content itself:
  `docker export` of `pallets__flask-5014` measures **2.79 GB**
  uncompressed (small end of the frozen set — expect 2.8–8 GB across
  repos). Extraction paths per VM baseline: **agentvfs-FC** — export →
  `nydus-image create` → RAFS (blob + bootstrap) → guest root on the
  AgentVFS layer (Gate 9c fixture shape, replay driver added in-guest);
  **AgentENV** — the image is OCI, which its resolver converts to
  overlaybd natively (`regctl` copy + per-layer `.commit` conversion —
  no manual step). **Guest RAM: 2 GiB** (the 512 MiB gate fixture is too
  small for conda-env pytest at SWE-bench scale; frozen from warmup
  evidence — flask-idle vs scikit-learn pytest peaks).
- **R6 — offline package mirror. RESOLVED 2026-08-07 (contents; replay
  verification at adapter time).** The frozen 8's
  install commands enumerate: swebench (+HF datasets), httpbin,
  pytest-mock, pytest-httpbin, pysocks, appdirs, numpy, mock, docutils,
  jinja2, pygments, sphinxcontrib-{applehelp,devhelp,jsmath,qthelp,
  serializinghtml}, sphinx==4.2.0 (py36 env), and apt `dvipng` (with a
  `conda install` fallback in the trajectory). Mirror at
  `benchmarks/agent-state/mirror/` (builder `build-mirror.sh`,
  re-runnable): `wheels/py3` 97 MB, `wheels/py36` 17 MB, `hf` 7.5 MB
  datasets snapshot, `debs` = dvipng + dependency chain (6 .debs, ubuntu
  20.04 — `--network host` required for the download, bridge has no
  egress on this host). The spec's verification criterion — one install
  trajectory replays byte-identical fs effects twice against the mirror,
  network off — runs at adapter time and freezes the mirror contents.

## Design

1. **Trajectory format (JSONL, one record per step).** Step kinds:
   `exec` (argv, optional stdin, env overlay), `think` (sleep seconds —
   the recorded inter-tool-call gap), `checkpoint <label>`, `fork <N>
   <label>`, `rollback <label>`, `probe <name>` (measurement points
   defined in item 5). Derived from the self-generated trajectories (R3)
   with state-verb annotations added from trajectory shape; three
   shapes: **linear** debug-test loop, **fanout** (MCTS-style
   branch-and-backtrack at a decision point), **reset** (RL-rollout-style
   repeated restore of a warm starting state) — all three required.
   Generation corpus: **all 500 SWE-bench Verified instances** (one
   trajectory each), produced by the parallel generator
   (`benchmarks/trajectory-gen/`, concurrency + pull backoff). The arms
   A1–A7 run on a reviewed 5–8 instance subset whose trajectories did
   substantive work (edits + test runs; task resolution not graded);
   the full 500-trajectory corpus serves the scale analyses
   (per-verb latency distributions, step-count coverage).
2. **Canonical rootfs per instance, shared by every baseline** — host
   directory for the process-level baselines, guest rootfs for the VM
   baselines (Gate 10's shared-fixture principle). Network off; package
   installs replay against the R6 mirror.
3. **Per-baseline adapter implementing one verb set**: `exec`,
   `checkpoint`, `fork N`, `rollback`, plus the probes. Adapters emit
   the identical result schema (item 6). Think gaps are replayed as
   recorded sleeps (capped at a value frozen in the gate header) —
   mechanisms that amortize work into think time (DeltaBox's async
   pipeline, AgentVFS's Phase 12 pool drains) must not be penalized by
   gap-free replay.
4. **Pairing glue is part of the finding.** The CRIU compositions have
   no atomic memory↔fs pairing anywhere; the adapter builds the
   quiesce → CRIU dump → git-commit / branch-commit protocol itself,
   and every CRIU refusal routed around (R4) is logged as a finding row.
5. **Arms** (each either demonstrates a limitation or stamps
   `cannot-express`; budgets frozen pre-run):
   - **A1 atomicity** — file written immediately before the checkpoint
     boundary; after restore: held-fd read == fresh-open read ==
     expected bytes (Gate 6 probe shape).
   - **A2 coverage** — untracked build artifacts, a pip install, a
     background subprocess, an mmap'd executable, each observed across
     checkpoint → fork → restore.
   - **A3 granularity** — restore one clobbered file without discarding
     unrelated progress; branch one directory without branching the
     workspace.
   - **A4 fork economics** — physical store bytes and resident RAM for
     N=4 children vs N independent runs; scaling in N.
   - **A5 C/R frequency** — state-management share of trajectory wall
     time (DeltaBox's own metric; neutral ground), plus per-verb
     checkpoint/restore latency distributions.
   - **A6 distribution** — bytes to materialize the same state on a
     second host; lazy resume. Expected: AgentVFS-only; others stamped
     cannot-express (whole-image transfer recorded as their cost).
   - **A7 durability** — kill mid-capture; torn image; verified
     adoption vs silent acceptance.
6. **Result schema** (extends agent-sim): `perop.csv` =
   baseline, instance, shape, step_idx, verb, latency_us,
   store_bytes_delta, rss_bytes_delta, status
   (`ok|failed|cannot-express|paper-cited`); `findings.csv` =
   baseline, arm, claim, evidence (measured | artifact-absent |
   paper-cited), note. 3 consecutive counted runs + 1 independent
   verification; miscalibrations stamped, not retconned.
   **Amended by owner 2026-08-09: 2 counted runs, no verification
   run** (stamped in `matrix.json`).
7. **Non-goals**: no SWE-bench resolve-rate grading (task success is
   not the measurement); no live LLM; no DeltaBox *kernel-module*
   reimplementation (the userspace mechanism simulation is spec'd at
   `2026-08-06-deltabox-simulation-design.md`); no new AgentVFS features
   (a bug found in landed machinery gets its own fix commit and gate
   note); no QEMU arm (Firecracker is the VM baseline substrate).

## Gate sketch (budgets frozen pre-run from warmup evidence)

Matrix: baselines × instances × 3 shapes; arms A1–A7 per shape.
Assertions: the determinism contract holds on every baseline (same
commands, same fs-visible effects within tolerance, same verb sequence);
every expected-limitation row in the baselines table is either
demonstrated by an arm or explicitly withdrawn; findings.csv has no
empty evidence column. Regression: `cargo test -p agentvfs` + gate9d
(the FC machinery the VM arms ride on).

## Risks / open questions

- DeltaBox without an artifact is covered by the split row: deltabox-sim
  carries measured cells (mechanism-level, deviations D1–D6 stamped), and
  deltabox-paper carries the cited cells; the kernel-ioctl number stays
  paper-cited and is never blended into measured cells.
- Self-generated trajectories (R3): one harness, one model, one attempt
  per instance — the trajectories represent one agent design; say so in
  the paper rather than claiming generality. Generation nondeterminism
  is acceptable (the artifact is frozen once, before budgets), but the
  selected trajectories must be reviewed for realism before the freeze,
  and the artifact is published so the review is reproducible.
- CRIU refusals may confine the workload (no live network, restricted
  fds) — the confinement list is itself reported as a finding.
- SWE-bench image size vs guest RAM (R5): if instances need > 2 GiB
  guest RAM, capture-latency arms need re-budgeted expectations — freeze
  from warmup evidence.
- Think-gap cap choice trades wall time vs fairness; record the cap and
  the sensitivity (one arm with cap 0 vs cap frozen) if cheap.

## Issues recorded — matrix run v5 (2026-08-09 13:57 UTC → 2026-08-10 03:28 UTC)

First full-matrix execution: 6 instances × 16 cells × 2 counted runs =
192 cells, **78 ok / 114 failed (GATE14_FAIL)**. Raw:
`/mnt/disk/tmp/p14-gate/`; measured numbers and the per-cell census:
`benchmarks/agent-state/baselines-config.md` §8. Every failure triaged;
classified below per this spec's honesty rules (a demonstrated
limitation is a result; our own bugs get fix commits, not findings
rows).

### Demonstrated limitations (structural — the A-row evidence base)

- **L1 — git-as-checkpointer pairing glue (A4/A5).** Checkpoint is
  dominated by the fs scan (`git add -A` over the 1.6 GB conda env:
  503–5033 ms checkpoints). Fork = 44.1–49.9 s + **8.4–10.1 GB**
  by-value store per 4-child fanout. And the glue itself exceeds the
  2 GiB workload envelope: **45 memcg OOM kills logged in the run
  window** (git at ~2.0 GB anon RSS; the replay driver died as a
  bystander on 3 cells). Stock-tool composition pays for pairing in
  latency, disk, *and* memory.
- **L2 — branchfs FUSE POSIX fidelity (A2 family).** Real agent
  workloads break on semantics, not speed: `rmdir` tombstones non-empty
  dirs (pip's `os.removedirs` deleted the conda env from the view →
  `python: command not found` mid-trajectory); `rename` drops the open
  source inode (pytest `_write_pyc` storms — 12–24 tracebacks per pylint
  cell, zero elsewhere); create/mkdir never clear tombstones (git
  lockfile class). Baseline patched conservatively (makes it stronger);
  patches recorded in baselines-config.md §8b-B.
- **L3 — branchfs at doc-build scale.** All sphinx cells time out in
  every shape, both runs (6/6) — FUSE branching does not survive
  doc-build file churn at this instance's scale.
- **L4 — AgentENV restore scaling.** Reset shape times out at the 900 s
  cell budget on the four heavier instances in both runs (8 cells);
  passes on the two lightest. Under investigation; candidate limitation
  (rollback-to-warm-state is the reset shape's whole pattern).
- **L5 — fork store asymmetry (A4 headline).** Per 4-child fork:
  agentvfs **1.0–8.1 MB** (CAS by-reference + lazy serve) vs agentenv
  73–272 MB (block-level child uppers) vs branchfs 2.6–74 MB *visible*
  (by-value base copies behind it, §3 caveat) vs git-criu 8.4–10.1 GB.
- **L6 — environment reproduction is the process arms' quiet gap.** 58
  cells failed rc-validation on environment grounds alone (missing
  tools, differing egress behavior), with zero state-semantics
  divergences on the VM arms beyond our own bugs below. Composing stock
  tools does not reproduce the agent *environment*; VM-level state does.
  (Our minimal harness image is the specific instance of the gap —
  config bug, kept as evidence of the composition burden.)

### Our bugs (agentvfs — fix commits + gate notes, per non-goal 7)

- **/dev was served by agentvfs, not devtmpfs** (fixture repack
  flattened device nodes; the initrd's devtmpfs mount failed silently —
  stderr swallowed *into* the agentvfs `/dev/null` regular file).
  pylint's multiprocessing POSIX-semaphore traffic (`/dev/shm/sem.*`)
  then churned the committed store and deleted `/dev/null` mid-run
  (pylint fanout, rc 128 git class). Fix: initrd `mount --move /dev`
  into the real root + tmpfs `/dev/shm` + loud mount verification.
- **Guest-env fidelity**: `HOME=/` breaks matplotlib `import` (font
  cache) at orig 1; django orig 74 (rc 1 vs 0) same family. Fix lands
  with the /dev fix in guest-init.

### Harness bugs (fixed in the harness; not findings)

- `agentstate-criu:questing` minimal image lacks curl/dvipng/… vs the
  full SWE image the null reference runs (58 cells).
- git-criu's driver ran under the conda py3.6 (ASCII default) →
  `UnicodeDecodeError` on UTF-8 trajectories (django ×6); branchfs and
  deltabox already override to `/usr/bin/python3`.
- **Completeness blind spot**: a cell whose driver died mid-run scored
  rc-validation 0/0 (unexecuted steps are unexamined). Fix: the gate
  asserts `ASRUN_DONE` rc + step-count completeness per cell.

### Protocol notes

- Run protocol amended by owner 2026-08-09 (item 6): 2 counted runs, no
  verification run.
- `psf__requests-1921/-6028` excluded (stamped `excluded_instances`):
  post-mirror-fix their trajectories run 9 full `test_requests.py`
  suites each, ~30–60 min/step under no-egress → hours per cell.
  Pending owner decision: overnight side-matrix vs accept the 6-instance
  matrix.
- Full-matrix re-run follows the fix package (image rebuild, branchfs
  fs.rs ×3, initrd/guest-init, harness completeness assert, AgentENV
  restore investigation); §8 numbers are preliminary until then.

## Fix package — landed 2026-08-10 (pre-v6)

Owner decisions (stamped in `matrix.json`): envelope **2 GiB → 4 GiB on
all five arms** (D1 — the aligned envelope is the fairness contract; v5
§8 numbers are the 2 GiB era); requests pair → **overnight side-matrix**
with per-instance timeouts (gate14 reads `side_matrix.cell_timeout_s`;
executed as a single findings pass, no bound assertions); **reset cell
budget 900→1200 s** (post-E-fix sympy measures ~686 s — legitimately
slow, not stuck).

Per-cause disposition (current-arm config: `baselines-config.md` §2–§6;
full fix-package detail: pre-condensation revision `0889a1f` §8b-B):

- **A image (58 cells)** — `agentstate-criu:questing` rebuilt from a
  codified recipe (`benchmarks/agent-state/criu-image/`); missing-tool
  set mined empirically (curl ×25 steps, conda PATH ×2, python3.10 ×1,
  texlive/gs ×1); 6-instance trajectory replay vs the null references:
  **0 rc mismatches**. L6 stands as the finding.
- **B branchfs fidelity** — four conservative patches (rmdir ENOTEMPTY;
  rename keeps open inodes; create/mkdir/symlink clear tombstones;
  unlink/rename-overwrite preserve open-fd backing via an orphan slot),
  plus a dangling-symlink unlink companion. Suites: 31/31 + 7/7 + 11/11
  against the release binary inside the criu image.
- **C /dev** — initrd `mount -o move /dev` into the real root + tmpfs
  `/dev/shm` + loud ASRUN_FATAL verification; fixtures re-pack on
  guest-init/fc_fixture edits (the v5 staleness hole). Spot check:
  pylint fanout green.
- **D1** — envelope raised (owner); git-criu sweep cells green at 4 GiB,
  fork 29.7 s median (no OOM deaths; store unchanged 8.35 GB — the A4
  evidence stands).
- **D2** — git-criu driver on `/usr/bin/python3`.
- **E agentenv reset** — root cause was NOT restore scaling: post-restore
  egress flips REJECT→blackhole, so replayed curls burned full timeouts.
  Adapter shim `_restore_egress_fastfail` (in-guest rtnetlink; keeps
  envd/DNS routes, drops default, self-probes) after every rollback/fork
  resume. Validated: sympy reset 686 s PASS 81/81 (v5: timed out),
  django reset 43 s (v5: stalled ≥880 s). Server-side fix remains the
  proper remedy (noted for the AgentENV vendored copy).
- **F branchfs sphinx scale** — **withdrawn as a limitation**: it was
  bug-driven, not scale-driven. With the B-series patches the sphinx
  cells complete with full rc parity.
- **G guest-env** — guest-init forces `HOME=/root` (PID 1 inherits
  `HOME=/`; `${HOME:-...}` never fired). django linear green.
- **H completeness** — harness asserts per-cell step-count completeness
  + clean-exit marker (steps-log.csv / `ASRUN_DONE rc=0`); gate14
  phase 2 requires the field. Validated on old + new cell trees.

Two emergent items from the v6 validation itself:

- **NEW agentvfs bug — fixed.** Mutating a base-backed directory
  synthesized a virtual WorkingTree ancestor and flipped the dir's
  lookup identity Base→Overlay (second nodeid for a live directory);
  the guest kernel invalidated the stale dentry and processes parked in
  that cwd failed `getcwd()` with ENOENT — the true mechanism under v5's
  matplotlib orig-1 (masked then by the HOME=/ font-cache failure).
  Fix: `AgentVfs::child_identity` (vfs.rs) — plain virtual ancestors are
  identity-transparent; regression test
  `mutation_under_base_dir_keeps_lookup_nodeid_stable`; 303/303; gate
  note k (§7b); gate9d r4 pin 302→303.
- **agentenv-fc 7-vs-6 network-off expression (stamped, not fixed).**
  The sandbox keeps DNS + fast-fail REJECT (curl rc 7); the null
  reference's `--network none` has no DNS (rc 6). Identical fs-visible
  effect. 25 curl steps stamped in `ACCEPTED_RC_DIVERGENCE` (key shape
  tightened to (arm, instance, orig)); the stamp table is itself a
  findings row on substrate expression of "network off".

4 GiB warmup re-measure (calibration instance, 15/15 green): every
frozen calibration bound holds with ≥2.7× headroom — **no re-budget
required** (agentvfs-fc Full c1 grew 1406→2424 ms; bounds assert
medians, where Diff rows dominate). Regression: cargo test 303/0;
gate9d clean outside the stamped D4 flap family. v6 full-matrix re-run
+ requests side-matrix follow; §8 numbers remain the 2 GiB v5 record
until v6 lands.

## v6 outcome (2026-08-11/12; supersedes the v5 issue log's "re-run follows" note)

v6: 170 ok / 22 failed, deterministic across both counted runs. The 22
triaged to two fixable causes — a latent branchfs setattr-follows-symlink
deadlock (patch #5) and our git-criu fork glue (worktree pointer repair +
ignored-artifact overlay) — plus one structural family. v6.1 re-ran the
affected cells (both runs, same tree): **final merged tree 182 ok / 10
failed**, the 10 all structural git-criu divergences (§9c in
baselines-config.md): gitignored-file state is uncapturable by commit-based
capture, and the checkpointer's commits are workload-visible (the
stash-drain family). Owner decision 2026-08-12: **the gate stays red on
those 10 cells** — behavior-class divergences are the demonstration; no
comparator stamps for them (the agentenv 7-vs-6 expression-class stamps
stand). Arm records: agentvfs-fc 36/36, agentenv-fc 36/36, deltabox-sim
36/36, branchfs-criu 36/36, git-criu 26/36, null 12/12. Measured verbs and
the A4 headline: baselines-config.md §9a/§9d. Requests side-matrix:
**abandoned 2026-08-12 (owner decision)** — two start attempts proved the
multi-hour cell walls (a 32-cell pass is days, not "overnight"); cost ≫
marginal evidence. The requests pair stays excluded; the 6-instance matrix
is the counted matrix.
