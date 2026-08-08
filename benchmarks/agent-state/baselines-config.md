# Agent-state baselines — per-baseline & per-operation configuration (REVIEW)

Status: **fairness fixes landed 2026-08-08** (cgroup envelope, host-disk dumps, vCPU alignment, agentenv store du). Sources: `benchmarks/agent-state/adapters_{git,branchfs,deltabox,agentenv,fc}.py`
and warmup cells on `pytest-dev__pytest-5631` (reset, 3 checkpoints + 3 rollbacks; fanout N=4), re-run after the fixes.

## 0. Shared workload environment (identical across all five)

| item | value |
|---|---|
| workload | frozen replay of `benchmarks/trajectory-gen/frozen/<iid>.steps.jsonl` (same `replay_driver.py`, same steps, think-cap 0) |
| instance env | canonical SWE-bench image content (`/testbed` + `/opt/miniconda3`); identical bytes on all arms |
| network | off; installs replay against the offline mirror (`--network none` / `allowInternetAccess:false` / FC guest has no NIC) |
| state verbs | `checkpoint k`, `rollback k`, `fork N=4` at annotated points; checkpoints fire at quiescent go-waits (driver parked between steps) |
| measurement | perop.csv: latency_us, store_bytes_delta, rss_bytes_delta per verb |

## 1. Resource envelope (aligned)

| arm | CPU | RAM | snapshot/dump target | captured at checkpoint (warmup) |
|---|---|---|---|---|
| git-criu | 2 (`--cpus=2`) | 2 GiB, no swap (`--memory=2g --memory-swap=2g`) | host disk (bind `cell/criu-images`) | CRIU dump ~21 MB |
| branchfs-criu | 2 (same) | 2 GiB (same) | host disk (same) | CRIU dump 7.3–7.5 MB |
| deltabox-sim | 2 (same) | 2 GiB (same) | host disk (same) | CRIU dump 7.7→22 MB |
| agentenv-fc | 2 vCPU (server default) | 2048 MB guest | host disk (`snapshot-store/`) | diff snapshot 242–504 MB |
| agentvfs-fc | 2 vCPU (`adapters_fc.py:167`, was 1) | 2048 MiB guest | host disk (sandbox dir) | vmstate+memsnap 183→488 MB |

Captured-state asymmetry is architectural, not a config bug: at quiescent checkpoints the driver process tree is ~7–21 MB RSS while a VM snapshot covers the whole 2 GiB guest (both VM arms pay hundreds of MB of store for it). This **is** a finding — perop `store_bytes_delta` records it; the process tree is not inflated artificially.

## 1a. Coverage boundary & probe suite (2026-08-08)

**Covered mutable scope**: `/testbed`, `/opt/miniconda3`, `/tmp`, `/root` — identical across the three process-level arms and content-equivalent on the VM arms (whole guest). **`/var` is excluded as infra noise** — the coverage boundary is itself a findings row.

**Probe suite** (`annotate.py` + `replay_driver.py`, arm-agnostic; verdicts land in `run/coverage-probes.json` via each adapter's teardown): around every checkpoint, deterministic files at `/tmp` + conda env + `/root` and a detached background ticker (`setsid` + orphaned — what an agent's `cmd &` produces) are written pre- and post-checkpoint; after each rollback the suite asserts both directions: pre material must survive (files byte-exact, ticker alive with counter consistent with the checkpoint instant) and post material must be gone (files absent, ticker dead).

- **fs coverage**: all three CRIU arms pass both directions post-change; both VM arms pass.
- **runtime coverage = VM-arms-only** (measured): on the CRIU arms the detached ticker is never in the dump tree and never killed at rollback — the pre-checkpoint ticker survives with its counter skewed past the checkpoint instant (git/deltabox: gap in the visible log; branchfs: echo-reopen resumes the restored file, occasionally passing by timing luck), and the post-checkpoint ticker survives and recreates its log within one tick. Expected and recorded per arm; the expectation flips only with a full-machine restore.
- **agentvfs-fc hazard (measured)**: a background writer through the checkpoint window breaks the fs commit — see §6.

## 2. git-criu

**Substrate**: `docker run -d --init --privileged --network none --memory=2g --memory-swap=2g --cpus=2 -v cell/criu-images:/criu-images -v cell/testbed:/testbed -v cell/opt/miniconda3:/opt/miniconda3 agentstate-criu:questing` (criu 4.1.1; tini PID 1 reaps zombies; teardown chowns all bind sources so cells self-clean).

**Coverage (full-fs, 2026-08-08)**: the covered mutable scope is `/testbed`, `/opt/miniconda3`, `/tmp`, `/root`. Two repos: the testbed's own SWE-bench repo (kept separate — an embedded repo added from a parent repo becomes a gitlink, and the trajectory's `git log/diff` steps need it), plus a repo at `/` whose `.git/info/exclude` is `/*` + negations for `/opt/miniconda3`, `/tmp`, `/root` (git never descends /proc, /sys, /criu-images, /work, /mirror; `clean` on it is `-fd` **without** -x — ignored == excluded == protected). Initial /-repo add at prepare: 15.5 s (1.6 GB conda env, one-time, off the verb path).

| verb | mechanism | config |
|---|---|---|
| checkpoint k | driver quiescent at atverb → `criu dump -t PID -D /criu-images/k --track-mem --leave-running --shell-job` → `git add -A && git commit` in both repos | post-fullfs warmup 539–1235 ms (dump 100–196 ms; fs split: testbed 121–274 ms, /-repo 234–1014 ms — the conda add scan is the pairing-glue cost); store = dump + both .git dirs (644–669 MB cumulative) |
| rollback k | SIGKILL driver → truncate driver.log to dump-time size → `git reset --hard` + `git clean` in both repos → `criu restore` (eager) → parked at k's go-wait → `go {resume_step}` | post-fullfs warmup 1.16–2.88 s (fs 0.37–1.42 s) |
| fork N=4 | per child one worktree per repo; driver self-forks and binds all four covered paths from them (private mount ns) | post-fullfs warmup setup **41–51 s**, store ≈ **8.35 GB/fork** — by-value children (the conda env is materialized per child); the A4 fork-economics finding |

Probe verdicts (reset, both directions): fs coverage present+absent **pass all**; runtime ticker probes **fail as designed** (pre-checkpoint ticker survives unmanaged — counter skew vs checkpoint instant; post-checkpoint ticker never dies and recreates its log within one tick).

## 3. branchfs-criu

Same container/CRIU half as git-criu; fs half is BranchFS (FUSE) over per-path content stores.

**Coverage (full-fs, 2026-08-08)**: one store per covered path (`/work/branchfs-data/{testbed,conda,tmp,root}`) — a branchfs store keys to ONE base tree (`BranchManager.base_path`); the per-mount branch map + `.branchfs_ctl switch:<name>` would let several mountpoints show the same branch, but a branch versions only its own store's base, so four stores with group verbs. Bases re-bound ro at `/base-ro/<key>`; mounts at the real paths. `--passthrough` is NOT used: criu cannot re-open the dumped process's passthrough-FUSE fds via /proc (EIO — measured); plain FUSE dumps fine. The driver runs the rootfs python3: its interpreter pages must not be mmap'd from a mount whose branch switches under it (post-switch page-in kills the process — measured).

| verb | mechanism | config |
|---|---|---|
| checkpoint k | same `criu dump` → per mount: `create <k> -p <current>` + `create work-<k> -p <k>` | post-fullfs warmup 907–975 ms (fs group 705–817 ms). NOTE: `-p <current>` is load-bearing — bare `create` forks **main** and silently drops everything written since the last checkpoint (measured; the pre-fullfs arm had this latent loss at c2/c3 — nothing measured it until the coverage probes) |
| rollback k | kill driver → per mount `abort` (discards work-<k>, falls back to the frozen <k>) → same eager `criu restore` | post-fullfs warmup 1.11–1.23 s (fs 0.35–0.44 s) |
| fork N=4 | per child per path: staging mount + child branch off the checkpoint branch; driver self-forks onto the 4 binds | warmup setup 3.8–4.6 s; store ≈ 73–75 MB mid-run, but every branch materializes a full base copy — **2.1 GB per branch on the conda store (25 GB total in one fanout cell)**: by-value across branches (the old 0.85 MB/child "by-reference" number was an artifact of the 18 MB testbed base) |

Probe verdicts: fs coverage **passes both directions** after the `-p` fix; runtime tickers fail as designed (post never dead; "alive" passes only when the surviving writer's counter happens to align — echo-reopen appenders resume writing the restored file). Also measured: FUSE roots expose `@<branch>` selector dirs — fork children can read sibling/parent live branch state (isolation by convention).

## 4. deltabox-sim

Same container; one DeltaFS-sim stack per covered path (`/deltafs/{testbed,conda,tmp,root}`, base lowers ro-bound; real paths are symlinks to `/deltafs/<key>/ws`). Driver cwd is `/work` and the driver runs the rootfs python3 — interpreter mmaps must not sit on a versioned stack (post-switch the next criu dump fails can't-lookup-mount — measured on fanout where no restore refreshes them; D7 family). Deviations D1–D11 stamped (D9/D10 real-driver mappings; D11 = detached background writers).

| verb | mechanism | config |
|---|---|---|
| checkpoint k | `criu dump` (full; D6) → SIGSTOP → per-stack layer switch (4× rename/fresh/mount-move) → SIGCONT | post-fullfs warmup 189–213 ms total (dump 149–163 ms; switches 33–50 ms) |
| rollback k | SIGKILL → per-stack reassembly → eager `criu restore` (D8; fast path cannot-express = D9) | post-fullfs warmup 1.11–1.61 s (fs 0.29–0.35 s) |
| fork N=4 | Topology A per stack: per-child private upper over each shared frozen stack; driver self-forks onto the 4 binds (D10) | post-fullfs warmup setup 1.13–1.19 s; store ≈ 73–77 MB/fork (du `-x` — plain `du` walks through child mounts and counts the shared base per child; fixed in overlay_backend.storage_bytes) |

Probe verdicts: fs coverage **passes both directions**; runtime tickers fail as designed (pre: alive but counter skewed past the checkpoint instant; post: never dead). D2 sweep clean (open-per-write appenders never touch frozen layers).

## 5. agentenv-fc

**Substrate**: AgentENV `07933a6` server (root, host kernel **7.0.0-28** — 6.17.0-35 oopses in `ublk_init_queues`), Firecracker + overlaybd/ublk. `POST /sandboxes-cold {image: swebench/sweb.eval.x86_64.<iid>, timeout: 3600, memoryMB: 2048, autoPause: false, allowInternetAccess: false}` — vCPU unset → server default **2**.

| verb | mechanism | config |
|---|---|---|
| checkpoint k | `POST /sandboxes/{id}/snapshots` — pause → seal overlaybd upper → diff-memsnap package → resume | post-fix warmup 307–537 ms; store = host-side du of `snapshot-store/` + `snapshot-local-cache/` before/after: **242–504 MB per checkpoint** (memory pages dominate) |
| rollback k | **no rollback verb**: archive driver.log → `DELETE /sandboxes/{id}` → `POST /sandboxes {templateID: snapshotID, timeout: 3600, autoPause: false, allowInternetAccess: false}`; memory+disk resume at snapshot instant | post-fix warmup 334–416 ms (delete ~70 + create ~75 + envd-ready ~100 ms) |
| fork N=4 | `POST /sandboxes/{id}/fork {count: 4, timeout: 3600}` — parent snapshotted in place once, N children boot from it | warmup API ~320–340 ms; children exec-ready <100 ms each |

Probe verdicts (full-suite reset, 2026-08-08): **all pass, both directions, files and processes** — pre-checkpoint ticker resumes with its counter exactly at the checkpoint instant (memory↔fs paired); post-checkpoint ticker never exists after rollback. 6/6 verbs; checkpoint 283–483 ms, rollback 345–383 ms.

## 6. agentvfs-fc (system under test)

**Substrate**: Firecracker direct (`machine-config {vcpu_count: 2, mem_size_mib: 2048}`, vendored nydusd + writable CAS layer root, kernel+initrd fixture). In-guest driver over serial/file mailbox.

| verb | mechanism | config |
|---|---|---|
| checkpoint k | FC snapshot (pause → `snap-k.vmstate` + `snap-k.mem` → resume) + memsnap split (manifest + fs root) | post-fix (2 vCPU) warmup total 0.98–1.42 s; store 188→518 MB cumulative (full-guest pages + CAS layer) |
| rollback k | boot fresh FC from `snap-k.{vmstate,mem}` (`mem_backend File`) → driver parked at k's go-wait | post-fix warmup 0.89–0.94 s |
| fork N=4 | N children boot from the same snapshot files **by reference** (no copy) | warmup store 0.1–3.1 MB/child |

Probe verdicts (post-fix, 2026-08-08): with the store_dump read-only fix (§7a), reset 6/6 + fanout 4/4 clean **with the detached writer active through every checkpoint**, both probe directions pass. The pre-fix EIO failure mode and root cause are recorded in §7a. Full sweep numbers in §7b.

## 7. Fairness actions — LANDED 2026-08-08

1. ✅ **C-grouped docker arms**: `--memory=2g --memory-swap=2g --cpus=2` on the `agentstate-criu:questing` container (`adapters_git.py` prepare; deltabox's own `docker run` updated too; branchfs inherits). All five arms now: 2 CPU / 2 GiB / no swap / no net.
2. ✅ **agentvfs-fc vCPU 1→2** (`adapters_fc.py:167`); smoke 6/6 ok.
3. ✅ **R-a resolved**: criu dumps now go to a host-dir bind mount (`cell/criu-images`) — same host disk the VM arms write snapshots to. Post-fix checkpoint latency unchanged within noise (dumps are only 7–21 MB).
4. ✅ **R-b resolved**: agentenv checkpoint `store_bytes_delta` = host-side apparent-size walk of `/mnt/disk/agentenv/home/snapshot-store` + `snapshot-local-cache` before/after the snapshot POST. First real numbers: 242–504 MB per checkpoint.
5. ✅ Bonus fix: docker-arm teardown now chowns `/testbed` + `/opt/miniconda3` too — pre-existing root-owned-dir leak that stranded multi-GB cell dirs is gone (verified: cells self-clean; also reclaimed the two stale cells incl. the Aug-7 one).
6. ✅ **Post-fix warmup sweep (2026-08-08)**: 12/15 cells clean on pytest-5631 — all verbs `ok`, both probe directions pass. agentenv-fc's 3 cells are pending (the AgentENV server was down mid-sweep — connection refused on :8000; re-run queued for its restart). Numbers in §7b.
7. **Guest-env alignment (landed 2026-08-08)**: guest-init.sh now exports `PATH=/opt/miniconda3/bin:$AGENTSTATE_CONDA_ENV:...`, sets `HOME=${HOME:-/root}` (kernel/initrd env leaves HOME unset — `git config --global` silently failed without it), and sets git `safe.directory /testbed`. Verified in-guest: git/conda/pip all functional. **Open for the sweep**: a few `source activate … pip list | grep` composite steps still return different rcs vs the container arms (2 vs 0 / 1 vs 0) — needs the lineage-aware rc comparator and possibly exec-output capture in the driver; settle before counted runs. Null adapter cannot service reset/fanout (no rollback semantics — hangs); the determinism reference for those shapes needs the docker-direct path. **Resolved 2026-08-08** (comparator + exec.log landed): the composite-step divergence is gone at HEAD — with exec output captured, the sweep-era failures trace to guest-side output-write EIOs (`grep: write error: Input/output error`), a boot-state-dependent virtiofs/initrd anomaly under the old DEVNULL-capture driver, not a semantic step difference; current full reset on agentvfs-fc shows 0 cross-arm divergences vs the null reference, so `ACCEPTED_RC_DIVERGENCE` stays empty.
8. **Gate chain env alignment (landed 2026-08-08)**: gate9d/gate9c pin `OUT="$P0"` when calling build-workbench-fixture.sh; the builder mkdirs `$OUT/blobs`; gate9d invokes sub-gates with env-scoped OUT/P0. Whole chain now runs with `OUT=/mnt/disk/tmp/p9d-gate P0=/mnt/disk/tmp/p0` (no /tmp). gate9d: 40/43 — d4_fc_set_exact + d4_qemu_unset_hazard_detected stale on kernel 7.0.0-28 (6.17-era O_DIRECT FUSE pinning assumptions; QEMU-unset no longer corrupts on 7.0 — a finding bounding the erratum), r4 pin raised 225→292. Stamps in the gate9d header.

## 7a. Bug found and fixed during probe bring-up (2026-08-08)

**agentvfs-fc EIO under a live writer (fixed).** Symptom: with a detached background writer in the guest, the first post-checkpoint create/close failed EIO (3/3; clean without). Root cause: the adapter's checkpoint reads the fs root via `store_dump --list` on the **live** store; store_dump opened the pack store read-write, and its open-time `recover()` truncates `data.pack`/`meta.log` to the last fsynced prefix — racing the daemon's continuous appends (per-close flushes from open-per-write traffic), it cut records the daemon still referenced. Bisect: snapshot-only green; snapshot+store_dump red (memsnap exonerated); no-writer green. Fix: store_dump now opens with `ObjectStore::new_pack_read_only` (the never-truncating open the pack store already provided for exactly this case). Regression: `tests/pack_store.rs::store_dump_leaves_live_store_bytes_untouched` (red pre-fix). Verified: reset 6/6 + fanout 4/4 with all coverage/ticker probes both directions. Gate note: gate9d re-run deferred — host reboot to kernel 7.0.0-28 reset `/dev/userfaultfd` perms (gate prints the remedy); re-run before the matrix.

## 7b. Warmup sweep results (2026-08-08, pytest-5631, all fixes in)

Median per-verb latency (ms) and store delta (MB) per cell; raw data in `out/pytest-dev__pytest-5631.<arm>.<shape>/perop.csv`. Every verb status `ok`, 0 bad rows.

| shape | arm | checkpoint ms | rollback ms | fork N=4 | store/ckpt MB |
|---|---|---|---|---|---|
| linear | git-criu | 604 (first cold: 5662) | — | — | 669 |
| linear | branchfs-criu | 922 | — | — | 81 |
| linear | deltabox-sim | 194 | — | — | 81 |
| linear | agentvfs-fc | 859 | — | — | 529 |
| fanout | git-criu | 3504 | — | 51.6 s, +8.35 GB | 681 |
| fanout | branchfs-criu | 961 | — | 3.2 s, +74 MB | 81 |
| fanout | deltabox-sim | 218 | — | 1.15 s, +75 MB | 81 |
| fanout | agentenv-fc | 546 | — | 3.56 / 20.28 s (children to completion, note e), +395 / +39 MB | 564 |
| fanout | agentvfs-fc | 1147 | — | 7.2–68.9 s (note b), +78 MB | 422 |
| reset | git-criu | 1033 | 1778 | — | 669 |
| reset | branchfs-criu | 974 | 1169 | — | 81 |
| reset | deltabox-sim | 199 | 1079 | — | 81 |
| reset | agentenv-fc | 466 | 402 | — | 369 |
| reset | agentvfs-fc | 1036 | 938 | — | 521 |
| linear | agentenv-fc | 534 | — | — | 544 |

All 15/15 cells now complete (agentenv-fc ran 15:21–15:23 after the server restart; rc=0, fork children `probe_sha_match=true` 8/8).

Observations feeding the budget freeze:

a. **git-criu cold vs steady state**: first checkpoint ~5.7 s / ~650 MB (cold dump of /testbed + conda); steady state ~0.6–1.0 s. Its fanout fork materializes a full git worktree per child: 43–60 s and **8.35 GB** store delta — the A4 headline row.
b. **agentvfs-fc fork spread is workload, not noise**: f1 7.2 s vs f2 68.9 s because the post-c2 suffix steps write ~40 MB/child (vs ~0.08 MB post-c1); children run concurrently so wall ≈ slowest child. Fanout budgets need either per-suffix values or a ≥ 90 s envelope.
c. **Store accounting differs by substrate family**: agentvfs-fc/agentenv-fc checkpoint store (~420–530 MB) is guest-memory pages + fs layer; branchfs/deltabox store only fs deltas (~81 MB) because CRIU images (7–21 MB) ride the host bind mount (§7 item 3). Keep this split explicit in findings.csv — never equate "store" across families.
d. **deltabox-sim is the latency floor on every verb** (simulation of the DeltaBox API cost, no real CRIU/VM) — it is the semantics/cost reference, not a performance competitor.
e. **agentenv-fc fork accounting — FIXED 2026-08-08**: the fork verb now blocks until all N children are envd-ready, have replayed the suffix to completion, and pass the probe-hash check (agentvfs-fc semantics; the parent's go goes out only then). Post-fix numbers on pytest-5631: f1 3.56 s / f2 20.28 s (children-done bound; create API itself is 0.3–0.4 s), 8/8 `probe_sha_match`. Store: each child's writable overlaybd upper is walked host-side (`firecracker-work/agentenv-fc-*/overlaybd/upper.*`; sid→dir mapping recovered from the child's serial-log socket path — the runtime dirs are warm-pooled, so mtime/set-diff attribution races, measured). Per-child uppers: f1 4×98.6 MB (395 MB total), f2 4×9.7 MB (39 MB total); the fork's in-place snapshot (530/679 MB) is recorded separately as `fork_snapshot_bytes` — agentvfs-fc pays that cost at checkpoint time. CRIU arms' fork latency covers setup only (materialization/mounts) with `children_done_us` measured alongside — one-line notes stamped in each adapter. Checkpoint/rollback accounting *is* comparable across the VM arms (both full-guest snapshot store: agentenv 369–564 MB vs agentvfs 422–529 MB; agentenv rb 402 ms vs agentvfs 938 ms).
