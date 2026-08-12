# Agent-state baselines — per-baseline & per-operation configuration (REVIEW)

Status: **gate14 v6 complete 2026-08-11 — see §9, the current record.** 182 ok / 10 structural-failed of 192 cells × 2 counted runs at the 4 GiB envelope; arm records agentvfs-fc 36/36, agentenv-fc 36/36, deltabox-sim 36/36, branchfs-criu 36/36, git-criu 26/36 (§9c structural), null 12/12. Requests side-matrix abandoned 2026-08-12 (owner decision — cost ≫ marginal evidence). Sources: `benchmarks/agent-state/adapters_{git,branchfs,deltabox,agentenv,fc}.py`; warmup cells in `out/`; matrix raw tree `/mnt/disk/tmp/p14-gate-v6/`.

## 0. Shared workload environment (identical across all five)

| item | value |
|---|---|
| workload | frozen replay of `benchmarks/trajectory-gen/frozen/<iid>.steps.jsonl` (same `replay_driver.py`, same steps, think-cap 0) |
| instance env | canonical SWE-bench image content (`/testbed` + `/opt/miniconda3`); identical bytes on all arms |
| network | off; installs replay against the offline mirror |
| state verbs | `checkpoint k`, `rollback k`, `fork N=4` at annotated points; checkpoints fire at quiescent go-waits |
| measurement | perop.csv: latency_us, store_bytes_delta, rss_bytes_delta per verb |

## 1. Resource envelope (aligned)

All five arms: **2 CPU / 4 GiB / no swap / no net** (docker arms: `--memory=4g --memory-swap=4g --cpus=2`; agentvfs-fc: machine-config; agentenv-fc: `memoryMB: 4096`).

**Amended 2026-08-10 (owner decision, post-v5 triage): 2 GiB → 4 GiB on ALL arms.** v5 cause D1's 45 memcg OOM kills were the git-as-checkpointer glue exceeding the 2 GiB envelope (`git` at ~2.0 GiB anon RSS over the 1.6 GB conda env); because the aligned envelope is the fairness contract, every arm rises together rather than relieving git-criu alone. The §1 warmup table and all §7b/§8 numbers are the **2 GiB era**; calibration latency bounds re-freeze from 4 GiB warmup evidence (§7c) before the v6 run, per the gate14 header's re-budget rule.

| arm | dump/snapshot target | captured at checkpoint (warmup, 2 GiB era) |
|---|---|---|
| git-criu | host bind `cell/criu-images` | CRIU dump ~21 MB |
| branchfs-criu | same | 7.3–7.5 MB |
| deltabox-sim | same | 7.7→22 MB |
| agentenv-fc | `snapshot-store/` | diff snapshot 369–564 MB |
| agentvfs-fc | sandbox dir | Diff memsnap + CAS 218–511 MB; memory counted exactly once (raw mem dropped post-split — opt 3) |

Captured-state asymmetry is architectural, not a config bug: the driver process tree is ~7–21 MB RSS; a VM snapshot covers the whole 2 GiB guest. This **is** a finding (perop `store_bytes_delta` records it); the process tree is not inflated artificially.

## 1a. Coverage boundary & probe suite (2026-08-08)

**Covered mutable scope**: `/testbed`, `/opt/miniconda3`, `/tmp`, `/root` — identical on the process-level arms, content-equivalent on the VM arms (whole guest). `/var` excluded as infra noise; the boundary is itself a findings row.

**Probes** (`annotate.py` + `replay_driver.py`; verdicts in `run/coverage-probes.json`): around every checkpoint, deterministic files at `/tmp` + conda env + `/root` and a detached orphaned ticker are written pre- and post-checkpoint; after each rollback both directions are asserted — pre material survives (files byte-exact, ticker alive at the checkpoint instant), post material is gone (files absent, ticker dead).

- **fs coverage**: all five arms pass both directions.
- **runtime coverage = VM-arms-only (measured)**: on CRIU arms the detached ticker is neither in the dump tree nor killed at rollback (counter skew / log recreation within one tick). Expected per arm; flips only with full-machine restore.

## 2. git-criu

`docker run -d --init --privileged --network none --memory=2g --memory-swap=2g --cpus=2 -v cell/criu-images:/criu-images -v cell/testbed:/testbed -v cell/opt/miniconda3:/opt/miniconda3 agentstate-criu:questing` (criu 4.1.1; tini reaps zombies; teardown chowns binds so cells self-clean).

**Coverage**: two repos — the testbed's own SWE-bench repo (kept separate; an embedded repo added from a parent becomes a gitlink) + a repo at `/` whose `.git/info/exclude` is `/*` + negations for the covered paths (`clean` on it is `-fd` without `-x` — ignored == protected). One-time /-repo add at prepare: 15.5 s, off the verb path.

| verb | mechanism | warmup |
|---|---|---|
| checkpoint k | `criu dump --track-mem --leave-running --shell-job` → `git add -A && git commit` in both repos | 539–1235 ms (dump 100–196; fs 355–1288 — the conda add scan dominates); store 644–669 MB cumulative |
| rollback k | SIGKILL → truncate driver.log → `git reset --hard` + `git clean` in both repos → eager `criu restore` → `go {resume_step}` | 1.16–2.88 s (fs 0.37–1.42 s) |
| fork N=4 | per child one worktree per repo; driver self-forks onto binds (private mount ns) | setup **41–51 s**, store **8.35 GB/fork** — by-value children (conda env materialized per child); the A4 finding |

Probes: fs pass both directions; runtime tickers fail as designed.

## 3. branchfs-criu

Same container/CRIU half as git-criu; fs half is BranchFS (FUSE). One store per covered path (a branchfs store keys to ONE base tree) → 4 stores with group verbs; bases re-bound ro at `/base-ro/<key>`, mounts at the real paths. `--passthrough` NOT used (criu cannot re-open dumped passthrough-FUSE fds — measured). Driver runs rootfs python3: interpreter pages must not be mmap'd from a mount whose branch switches under it (measured).

| verb | mechanism | warmup |
|---|---|---|
| checkpoint k | same dump → per mount `create <k> -p <current>` + `create work-<k> -p <k>` (`-p <current>` is load-bearing — bare `create` forks **main** and silently drops everything since the last checkpoint) | 907–975 ms (fs group 705–817) |
| rollback k | kill driver → per mount `abort` (falls back to frozen `<k>`) → same eager restore | 1.11–1.23 s (fs 0.35–0.44) |
| fork N=4 | per child per path: staging mount + child branch off the checkpoint branch | setup 3.8–4.6 s; 73–75 MB visible, but every branch materializes a full base copy — **2.1 GB/branch on the conda store (25 GB in one fanout cell)**: by-value across branches |

Probes: fs pass both directions post `-p` fix; runtime tickers fail as designed. Also measured: FUSE roots expose `@<branch>` selector dirs — fork children can read sibling/parent branch state (isolation by convention).

## 4. deltabox-sim

Same container; one DeltaFS-sim stack per covered path (`/deltafs/<key>`, real paths symlinked). Driver on rootfs python3 (same mmap constraint — D7 family). Deviations D1–D11 stamped (D9/D10 real-driver mappings; D11 = detached background writers).

| verb | mechanism | warmup |
|---|---|---|
| checkpoint k | `criu dump` (full; D6) → SIGSTOP → per-stack layer switch (4× rename/fresh/mount-move) → SIGCONT | 189–213 ms (dump 149–163; switches 33–50) |
| rollback k | SIGKILL → per-stack reassembly → eager `criu restore` (D8) | 1.11–1.61 s (fs 0.29–0.35) |
| fork N=4 | Topology A per stack: per-child private upper over each shared frozen stack (D10) | setup 1.13–1.19 s; 73–77 MB/fork (du `-x`) |

Probes: fs pass both directions; runtime tickers fail as designed. Latency floor on every verb — simulation of the DeltaBox API cost: a semantics reference, not a performance competitor.

## 5. agentenv-fc

AgentENV `07933a6` server (root, host kernel 7.0.0-28 — 6.17.0-35 oopses in `ublk_init_queues`), Firecracker + overlaybd/ublk, **Diff** snapshots with KVM dirty tracking. `POST /sandboxes-cold {image: swebench/sweb.eval.x86_64.<iid>, memoryMB: 2048, timeout: 3600, autoPause: false, allowInternetAccess: false}`.

| verb | mechanism | warmup |
|---|---|---|
| checkpoint k | `POST /sandboxes/{id}/snapshots` (pause → seal overlaybd upper → diff-memsnap → resume) | 466–546 ms; store 369–564 MB/ckpt (host du of `snapshot-store/` + `snapshot-local-cache/` around the POST) |
| rollback k | **no rollback verb**: `DELETE /sandboxes/{id}` → `POST /sandboxes {templateID: snapshotID}`; memory+disk resume at the snapshot instant | 402–426 ms (delete ~65 + create ~90 + envd-ready ~110) |
| fork N=4 | `POST /sandboxes/{id}/fork {count: 4}` — parent snapshotted in place once, children boot from it; verb blocks to children-completion + probe check (post-fix, §7b e) | f1 3.56 s / f2 20.28 s; child uppers 395 / 39 MB; the fork's in-place snapshot (530/679 MB) recorded separately as `fork_snapshot_bytes` |

Probes: all pass both directions, files and processes — pre-checkpoint ticker resumes with its counter exactly at the checkpoint instant (memory↔fs paired); post-checkpoint ticker never exists after rollback.

## 6. agentvfs-fc (system under test)

Firecracker direct (`machine-config {vcpu_count: 2, mem_size_mib: 2048}`, vendored nydusd + writable CAS layer root, kernel+initrd fixture). In-guest driver over serial/file mailbox.

| verb | mechanism | warmup |
|---|---|---|
| checkpoint k | **post-opt-1/3**: first checkpoint per VM process = FC **Full** snapshot + parentless split; later ones = `snapshot_type: Diff` (track_dirty_pages, fresh mem path each) + `memsnap split --incremental --parent-manifest <mem_base>` — only dirty extents hashed, holes inherit the parent's chunk hash, the emitted manifest is complete; `snap-k.mem` deleted after the split (opt 3) | Full create ~1.4 s + split 3.6–3.8 s; **Diff create 0.26–0.30 s + split 0.70–1.05 s** (26k–54k dirty pages, was create 1.0–1.25 s + split 3.8–4.2 s); CAS store c1 218 MB → +227 MB → +59 MB per checkpoint (dedup on replayed quarters) |
| rollback k | **post-opt-2/4**: agentvfs fs rollback (19–26 ms) → kill FC+daemon+serve → fresh daemon on the shared store + warm-pool FC claim (~0.22–0.43 s) → pre-armed memsnap serve (0 on the verb path; its 0.4–0.5 s store open happens post-checkpoint) → `snapshot/load` **Uffd** backend (0.14–0.27 s) | **0.36–0.72 s** (pre-opt: 0.94–1.19 s) |
| fork N=4 | **post-opt-2**: per child — own store layered on parent_store, own memsnap serve (manifest + parent store, complete manifests regardless of opt-1 production), own daemon+FC, uffd load (0.22–0.26 s/child) | 8.4–74.8 s to children-completion (workload-bound, §7b b); +0.8 MB (f1) / +183 MB (f2); served 190–265 MB/child (lazy working set of the 2 GiB image) |

Probes (post §7a fix): reset 6/6 + fanout 4/4 clean with the detached writer active through every checkpoint, both directions — re-verified on the memserve + incremental-split path 2026-08-08 (rc_validation 0/0 everywhere; the reset cell exercises Full→Diff→uffd-restore→Diff-on-restored-VM across all three checkpoints; fork children verified against Diff-produced complete manifests). **Fallback semantics changed with opt 1**: `AGENTVFS_FC_RESTORE` now selects coherent chains, not per-step mixes — `file` = the whole legacy chain (Full snapshots + full splits + raw mem kept + File restore; a Diff mem file cannot be File-loaded), `uffd` (default) = opts 1–4. Fallback cell re-validated 2026-08-08: 6/6, rollback 0.99–1.02 s. **Pool scope note (opt 4 deviation): the warm pool is FC-only.** A pre-spawned daemon on the live store either recover-truncates the active daemon's unfsynced appends on open (the §7a/f785819 hazard class) or, via a layered `parent_store` open (flat read-only), breaks the commit chain past one restore; the daemon therefore spawns at claim as the store's sole RW owner (its recovery of the dead lineage's unfsynced tail is exactly the rollback's discard).

## 7. Fairness actions — LANDED 2026-08-08

1. ✅ cgroup envelope on all docker arms (`--memory=2g --memory-swap=2g --cpus=2`); all five arms 2 CPU / 2 GiB / no swap / no net.
2. ✅ agentvfs-fc vCPU 1→2 (`adapters_fc.py:167`).
3. ✅ R-a: criu dumps to a host-dir bind (same disk the VM arms write to); latency unchanged (dumps 7–21 MB).
4. ✅ R-b: agentenv checkpoint store = host-side du of `snapshot-store` + `snapshot-local-cache` around the POST.
5. ✅ Docker-arm teardown chowns `/testbed` + `/opt/miniconda3` too — root-owned leftover cells gone.
6. ✅ Warmup sweep 15/15 clean (§7b).
7. ✅ Guest env: guest-init.sh exports conda PATH, `HOME=${HOME:-/root}`, git `safe.directory /testbed`. The composite-step rc 2/1 divergence is **resolved**: sweep-era failures were guest-side output-write EIOs under the old DEVNULL-capture driver (boot-state virtiofs anomaly, §7a family), not semantic. Lineage-aware rc comparator + exec.log capture landed (`harness.py validate_rcs`: per-`orig` first-execution reference, re-executions compared per lineage, cross-arm vs the null linear reference); `ACCEPTED_RC_DIVERGENCE` stays empty. Null adapter cannot service reset/fanout (no rollback semantics); the determinism reference there is the docker-direct path.
8. ✅ Gate chain honors OUT/P0 (`OUT=/mnt/disk/tmp/p9d-gate P0=/mnt/disk/tmp/p0`, no /tmp). gate9d 40/43 — d4 FC/QEMU checks stale on kernel 7.0 (6.17-era pinning assumptions; stamps in the gate9d header), r4 pin 225→292.

## 7a. Bug found and fixed during probe bring-up (2026-08-08)

**agentvfs-fc EIO under a live writer (f785819).** Symptom: with a detached writer in the guest, the first post-checkpoint create/close failed EIO (3/3; clean without). Cause: `store_dump --list` opened the **live** pack store read-write; its open-time `recover()` truncated `data.pack`/`meta.log` to the last fsynced prefix, racing the daemon's appends. Fix: `ObjectStore::new_pack_read_only`. Regression: `tests/pack_store.rs::store_dump_leaves_live_store_bytes_untouched`. Verified: reset 6/6 + fanout 4/4, all probes both directions. Gate note: re-run gate9d before the matrix (`/dev/userfaultfd` perms reset on reboot; gate prints the remedy).

## 7b. Warmup sweep results (2026-08-08, pytest-5631, all fixes in; 15/15 cells, 0 bad rows)

Median per-verb latency (ms) and store delta (MB); raw data in `out/pytest-dev__pytest-5631.<arm>.<shape>/perop.csv`.

| shape | arm | checkpoint ms | rollback ms | fork N=4 | store/ckpt MB |
|---|---|---|---|---|---|
| linear | git-criu | 604 (first cold: 5662) | — | — | 669 |
| linear | branchfs-criu | 922 | — | — | 81 |
| linear | deltabox-sim | 194 | — | — | 81 |
| linear | agentenv-fc | 534 | — | — | 544 |
| linear | agentvfs-fc | 859 | — | — | 529 |
| fanout | git-criu | 3504 | — | 51.6 s, +8.35 GB | 681 |
| fanout | branchfs-criu | 961 | — | 3.2 s, +74 MB | 81 |
| fanout | deltabox-sim | 218 | — | 1.15 s, +75 MB | 81 |
| fanout | agentenv-fc | 546 | — | 3.56 / 20.28 s (children to completion, e), +395 / +39 MB | 564 |
| fanout | agentvfs-fc | post-opt-1: Full c1 1473 / Diff c2 **296** | — | post-opt-1+2: 8.5 / 74.8 s (b), +0.8 / +183 MB (served 190–265 MB/child); pre-opt 7.2–68.9 s, +78 MB | c1 218, c2 +227 (novel dirty pages) |
| reset | git-criu | 1033 | 1778 | — | 669 |
| reset | branchfs-criu | 974 | 1169 | — | 81 |
| reset | deltabox-sim | 199 | 1079 | — | 81 |
| reset | agentenv-fc | 466 | 402 | — | 369 |
| reset | agentvfs-fc | post-opt-1: Full c1 1413 / Diff c2–c3 **258–296** (create) | post-opt-1–4: **358–720** (fs 19–26 + daemon+FC-claim 217–427 + serve 0 pooled + uffd load 138–268); pre-opt 938 | — | c1 218, Diff ckpts +227 / +59 |

Notes feeding the budget freeze:

a. **git-criu cold vs steady state**: first checkpoint ~5.7 s / ~650 MB (cold dump of /testbed + conda); steady state ~0.6–1.0 s. Fanout fork = full worktree per child: 43–60 s and **8.35 GB** — the A4 headline row.
b. **agentvfs-fc fork spread is workload, not noise**: f2's suffix writes ~40 MB/child vs f1's ~0.08 MB; children run concurrently, wall ≈ slowest child. Budgets: per-suffix values or a ≥ 90 s envelope.
c. **Store accounting differs by substrate family**: VM arms count guest pages + fs layer; CRIU arms count fs deltas only (~81 MB) — CRIU images (7–21 MB) ride the host bind. agentvfs's checkpoint number counts memory exactly once since opt 3 (the raw `snap-*.mem` is deleted after the split). Never equate "store" across families in findings.csv.
d. **deltabox-sim is the latency floor** on every verb — semantics reference, not a competitor.
e. **agentenv-fc fork accounting fixed 2026-08-08**: verb blocks until all N children are envd-ready + suffix-complete + probe-verified (agentvfs semantics). Child store = host-side walk of each child's overlaybd upper (`firecracker-work/agentenv-fc-*/overlaybd/upper.*`; sid→dir via the serial-log socket path — runtime dirs are warm-pooled, mtime attribution races). CRIU arms' fork latency covers setup only with `children_done_us` alongside — matrix budgets carry both `fork_setup` and `fork_total`. VM-arm checkpoint/rollback accounting is comparable: agentenv 369–564 MB / 402 ms vs agentvfs 422–529 MB (+raw mem) / 938 ms.
f. **agentvfs-fc opts 2–4 landed 2026-08-08** (pre-opt numbers kept in the table for comparison): rollback rides `memsnap serve --firecracker` (uffd backend; raw `snap-*.mem` deleted after each split — the store metric now counts memory exactly once) + a warm pool. Rollback 938 ms → **376/481/705 ms** (fs 19–26 + claim 217–426 + serve 0-on-path + load 138–267); serve startup (0.3–0.5 s, grows with the store index) is pre-armed in post-checkpoint `post_verb`, and the pool is **FC-only** — a pre-spawned daemon on the live store is a recover-truncate hazard (§7a class) and a layered one breaks the commit chain past one restore (details in §6). Fork children load uffd per-child (224–253 ms vs ~515–540 ms File) and serve only their working set (195–265 MB of 2 GiB). Fallback: `AGENTVFS_FC_RESTORE=file` re-validated (6/6, rollback 1.00–1.07 s). No stray firecracker/nydusd/memsnap after teardown (pgrep-checked). gate9d unaffected (43/43 on 2026-08-08).
g. **opt 1 integrated 2026-08-08** (adapter-side only; sibling landed `split --incremental --parent-manifest`): machine-config `track_dirty_pages` in uffd mode; first checkpoint per VM process Full, later ones Diff into fresh mem paths + incremental split with `mem_base` tracked across rollback claims (post-restore base = the restore-source manifest). Diff checkpoint create **1.0–1.25 s → 258–296 ms**, split **3.8–4.2 s → 0.70–1.05 s** (26k–54k dirty pages); store per checkpoint drops to novel-chunk bytes (c2 +227 MB novel workload, c3 +59 MB on a replayed quarter — dedup visible). Content invariant verified live: all three reset checkpoints + both forks produce complete manifests (children `probe_sha_match` + rc_validation 0/0 on every cell). Fallback now picks coherent chains (`file` = Full+full-split+keep-mem+File-restore; re-validated 6/6 at 0.99–1.02 s rollbacks).
h. **final re-measure 2026-08-09, post index.snap cache** (pack-store opens now O(tail) — serve pre-arm flat ~101 ms, was 301→602 ms growing with store history; crate 302/302, gate9d 41/43 = the two stamped D4 flaps): agentvfs-fc on pytest-5631, all rc=0 — linear ckpt med **289 ms** (c1 Full cold 1406); fanout ckpt med 853, fork 7.2 / 72.0 s (children-completion), +87 MB; reset ckpt med **300 ms**, rollback med **483 ms** (385–517); store/ckpt 435–511 MB. These are the numbers `matrix.json` freezes against (bounds ≈3× medians, frozen 2026-08-09).
i. **ticker-verify failure = a real memory↔fs pairing race on the uffd restore path (2026-08-09 diagnosis, verdict (a))**: the reset cell's `ticker-verify c*-pre alive` checks failed with `2L seq=False`, and probe instrumentation (the probe now prints the actual counter values) shows the file content as `0,0` — the ticker's first in-flight write at the checkpoint instant is applied once into the committed fs AND once again after the restore (a duplicated write, never a gap; a committed blob in the store even shows the compounded `0,0,1,0,0,2` replay texture across rollbacks). Discriminators: the `AGENTVFS_FC_RESTORE=file` legacy chain over the same checkpoints is 6/6 clean, so the fence breaks on the memserve/uffd restore path specifically; c1 fails identically with a Full snapshot + full split, so the opt-1 Diff/inheritance path is exonerated; every other check in the cell (26/26 mutating rcs, A1 + coverage probes) is clean, so it is not indiscriminate page corruption. Mechanism: at `create_snapshot` the vendored FC saves device state (which drives the daemon's drain+commit) and only then copies guest memory, so a completion posted into guest RAM in that window lands in the mem image while the VMM's saved queue state still marks the request in-flight — post-restore the request is re-driven to the new daemon and applied a second time onto an fs that already has it. The fence belongs in the vendored VMM/daemon handshake ordering (src/vendor — out of adapter scope; NOT fixed here). No small correct adapter-side mitigation exists: reading the fs root pre-resume is a no-op (the head only moves at commit), and quiescing the guest writer would defeat the probe's purpose. Left loud: the uffd-mode ticker-verify rows fail until the machinery fence lands.
j. **FIXED 2026-08-09 — root cause was the daemon's O_APPEND write emulation meeting writeback full-content flushes, not a queue re-drive (note i's mechanism corrected by tracing)**: request-shape logging at the daemon write path plus payload logging in the vendored `process_queue` showed: (1) the daemon NEVER re-executes a pre-checkpoint request (every FUSE uniq across daemon generations is new — no re-drive); (2) with writeback cache every ticker write arrives as `delayed=true` at off=0 carrying the file's FULL current content ("0\n", then "0\n1\n", …); (3) the O_APPEND emulation (`start = staged.len`, src/agentvfs/src/vfs.rs write()) appended that full content, compounding the `0,0,1,0,1,2,…` replay texture into COMMITTED content on every tick in EVERY generation (the base included — it was simply never read back); (4) the guest observes the corruption only after its page-cache copy is invalidated (the daemon-reported size diverges from the guest's i_size), which is where restore timing decides visibility: eager (file) restores let the guest keep reading its own clean cache (6/6 green), lazy (uffd) restores expose the daemon-side corruption — the "uffd-specific race" was a visibility race over an always-corrupt daemon-side file, and it went deterministic once restores got faster (index.snap). Two changes landed: (a) vfs.rs write() now honors the FUSE offset for writes within the staged length (positional — writeback re-flushes become idempotent; appends past the staged end still collapse to the end as before) — this is the dup fix; (b) the vendored nydusd SAVE path drains submitted-but-unprocessed vring requests before the fs commit (src/vendor/nydus/nydusd/src/virtiofs.rs `set_device_state_fd`, vring stash in `handle_event`) — this fences the opposite, lost-write window (a kick consumed just before the frontend's vring disable otherwise lets a completion land in the mem image while its content misses the commit; observed once as a WRITE executing ~90 ms into the mem dump). Ruled out by experiment: always-signal (forcing `signal_used_queue` per completion, killing EVENT_IDX suppression) did NOT fix it; the drain alone did NOT fix it. The fence invariant now holds on both legs: completion⊆commit at the save (drain), and post-restore guest re-flushes of image-dirty pages are idempotent (positional writes). Validated 2026-08-09: 3 consecutive uffd reset cells 6/6 ticker (45/45 probes, rc 0/0 each), file-mode reset 6/6, fanout f1+f2 4/4 children, crate 302/302, gate9d 43/43 (p9d-fence2; the first run, p9d-fence, showed 40/43 with the two stamped D4 flaps PLUS d4_fc_unset_hazard_detected — that arm asserts the unregistered-mapper fs-device-death hazard, a guest-vs-daemon race on the uffd-served ring page, and it flaps on identical binaries: the same device-lived outcome appears in the pre-drain, pre-fix p9d-idx2 run of 03:23, and the D4 parent is quiesced at save so the drain is a no-op for that snapshot; re-run passed it).

k. **FIXED 2026-08-10 — guest getcwd() ENOENT for a process parked in a base-backed dir across its first mutation (the v5 mpl ×6 cells' real cause; G's HOME fix cleared only the font-cache half)**. Symptom: mpl orig 1 (`cd /testbed && git log … && python -c "import matplotlib; print(matplotlib.__version__)"`) died inside py3.8 `pkgutil.extend_path` → `_path_isdir('')` → `getcwd()` FileNotFoundError, deterministic on agentvfs-fc, absent on null/docker arms. Minimal in-guest repro (probe initrd, no matplotlib): `chdir(/testbed)` → one create under it (`open("/testbed/lib/f","w")`; the import's `.pyc` writes play this role) → outlast the 1 s entry timeout → any traversal of /testbed → the parked process's `getcwd()` fails ENOENT with `/proc/self/cwd` = `/testbed (deleted)`, while a fresh `stat(/testbed)` shows a NEW st_ino and the old inode still readdirs fine. Mechanism: the first mutation under a base-backed dir makes `ensure_ancestors` synthesize a virtual WorkingTree entry for it (commit chain-completeness); `resolve_node` then keyed the dir `Overlay(path)` instead of `Base(rafs_ino)` and allocated a SECOND nodeid for the live directory; the guest kernel's entry-timeout revalidation of its cached dentry got a different nodeid back and invalidated the dentry — an unhashed cwd is exactly what getcwd reports as ENOENT. Fix (src/agentvfs only, no vendored change): `vfs.rs::child_identity` — a plain virtual ancestor entry (no `base_prefix` anchor) is transparent to identity and resolves to the base `Base(rafs_ino)` identity while the path still resolves in the image, shared by `resolve_node` and `dir_snapshot` (the readdirplus vector), so the nodeid never flips; copy-up/rename materialization already preserved nodeids and are unchanged. Regression: `tests/vfs.rs::mutation_under_base_dir_keeps_lookup_nodeid_stable` (red on the pre-fix vfs.rs, green after; asserts lookup nodeid stability across the synthesis, lookup/readdirplus nodeid agreement, and copy-up stability). Verified: crate 303/303; in-guest probe — cwd survives the import, cwd ino == fresh /testbed ino throughout, `__version__` prints; the mpl linear cell's orig 1 runs rc=0 and prints `3.5.0.dev2476+gd20b78ff64` (was rc=1 at the getcwd).

## 8. First full-matrix run — gate14 v5 (2026-08-09 13:57 UTC → 2026-08-10 03:28 UTC)

Provenance: tree `44d6086` + stamped `matrix.json` amendments of 2026-08-09 — run protocol amended by owner: **2 counted runs, no verification run** (was 3+1); requests pair (`psf__requests-1921/-6028`) excluded via `excluded_instances` (post-mirror-fix their trajectories execute 9 full `test_requests.py` suites each, ~30–60 min/step under no-egress → hours per cell; pending owner decision: overnight side-matrix vs accept the 6-instance matrix). 6 instances × 16 cells × 2 runs = **192 cells: 78 ok / 114 failed → GATE14_FAIL**. Raw: `/mnt/disk/tmp/p14-gate/` (`gate14.log`, `findings.csv` 146 rows, per-cell `perop.csv`).

**All §8 numbers are PRELIMINARY — superseded by §9 (v6, 2026-08-11).** rc-invalid cells still executed their state verbs and contribute timings; dead/timed-out cells contribute nothing (gaps marked —). A full-matrix re-run follows the §8b fix package.

### 8a. Measured verbs (median over 2 counted runs, range across instances; store MB)

| verb | git-criu | branchfs-criu | deltabox-sim | agentenv-fc | agentvfs-fc |
|---|---|---|---|---|---|
| checkpoint (linear) | 606–1100 ms / 669–1127 (5 inst) | 918–986 ms / 9–81 (5) | 185–205 ms / 9–81 (6) | 447–750 ms / 470–780 (6) | **147–476 ms** / 285–658 (6) |
| checkpoint (fanout)¹ | 718–5033 ms / 681–1083 (5) | 942–1147 ms / 9–81 (5) | 187–229 ms / 9–81 (6) | 505–763 ms / 466–718 (6) | 879–1411 ms / 275–553 (6) |
| checkpoint (reset) | 608–1271 ms / 669–1127 (5) | 884–951 ms / 9–81 (5) | 191–217 ms / 12–81 (6) | 429–462 ms / 406–435 (**2 only** — 4 inst timeout) | 343–847 ms / 271–588 (6) |
| rollback (reset) | 1217–1753 ms (5) | 1127–1423 ms (5) | 1120–1646 ms (6) | 352–362 ms (**2 only**) | **381–690 ms** (6) |
| fork N=4 (fanout) | **44.1–49.9 s / 8354–10050 MB** (5; django OOM —) | 4.1–6.4 s / 2.6–74 MB visible² (5; sphinx timeout —) | 1.11–1.20 s / 1.9–75 MB (6) | 2.5–49.9 s³ / 73–272 MB (6) | 4.7–58.9 s³ / **1.0–8.1 MB** (6) |

¹ fanout checkpoint medians mix the cold first checkpoint (agentvfs Full ~1.4 s; git-criu cold ~5.7 s on pytest) with steady-state Diff checkpoints.
² branchfs store is the *visible* delta only — every branch materializes a full base copy (~2.1 GB/branch on the conda store, §3); the real footprint is by-value.
³ VM-arm forks block to children-completion (§7b e) — workload-bound, wall ≈ slowest child.

### 8b. Failure census — all 114 failures triaged to 7 root causes + 1 harness blind spot

| # | root cause | cells | class |
|---|---|---|---|
| A | `agentstate-criu:questing` minimal image lacks curl/dvipng/… (null runs the full SWE image): 42× (127,6) + 16× (127,0) first-mismatch cells | 58 | harness config |
| B | vendored branchfs FUSE fidelity: `rmdir` tombstones non-empty dirs (pip `removedirs` deleted the conda env from the view); `rename` drops open source inodes (pytest `_write_pyc` storms); create/mkdir never clear tombstones (git lockfile class) | pylint ×6, mpl orig144 | **baseline limitation (demonstrated)** |
| C | agentvfs serves `/dev` from the store — initrd devtmpfs mount failed silently (stderr swallowed into the agentvfs `/dev/null` regular file; repack had flattened device nodes); pylint's POSIX-sem `/dev/shm/sem.*` churn then deleted `/dev/null` mid-run | pylint fanout ×2 | **our bug** (fix: initrd `mount --move /dev` + tmpfs `/dev/shm` + loud verify) |
| D1 | git-criu pairing glue exceeds the 2 GiB workload envelope: **45 memcg OOM kills logged in the run window** (all `git` at ~2.0 GB anon RSS over the 1.6 GB conda env; driver killed as bystander) | pytest fanout r1 + reset r2, sympy r2 fanout, django ×2 (A4 store 0) | **baseline limitation (demonstrated)** + envelope decision pending |
| D2 | git-criu `start_driver` uses bare `python3` → conda py3.6 ASCII default → `UnicodeDecodeError` on UTF-8 trajectories (branchfs/deltabox already override to `/usr/bin/python3`) | django ×6 | harness bug |
| E | agentenv-fc reset **times out at 900 s** on the 4 heavier instances, both runs (passes on pytest/pylint) — restore-side scaling | ×8 | **baseline limitation (candidate — under investigation)** |
| F | branchfs-criu on sphinx: all shapes time out, both runs (doc-build file churn at FUSE scale) | ×6 | **baseline limitation (candidate — under investigation)** |
| G | agentvfs-fc guest-env fidelity: `HOME=/` breaks matplotlib `import` at orig 1 (font cache); django orig 74 (rc 1 vs 0) same family | mpl ×6, django ×5 | **our bug** (guest-init env parity, same umbrella as C) |
| H | harness blind spot: a cell whose driver dies mid-run scored rc-validation 0/0 (unexecuted steps unexamined) | masked by A–G | harness bug (fix: assert `ASRUN_DONE` rc + step-count completeness) |

### 8b-B. Fix package — LANDED 2026-08-10 (pre-v6)

Every v5 root cause above has a landed fix, verified as noted; the v6 full-matrix re-run follows. Per the spec's honesty rules, baseline-strengthening patches make the baselines *stronger* — they are recorded here, and the demonstrated limitations (L1–L6) stand.

- **A — image (58 cells).** `agentstate-criu:questing` rebuilt from a now-codified recipe (`benchmarks/agent-state/criu-image/Dockerfile` + README; old image preserved as `agentstate-criu:questing-prev5`). Missing-tool list mined empirically by replaying all six frozen trajectories in the old image against the surviving null references: `curl` (25 steps), conda on `PATH` (2), `/usr/bin/python3.10` (1), texlive+ghostscript for matplotlib usetex (1). Deliberately NOT added (absent from the full SWE images too — installing them would *create* mismatches): `unzip`, `ripgrep`, `dvipng`. Verification: full 6-instance trajectory replay in the new image → **0 rc mismatches**; end-to-end git-criu linear cell green; criu stays pinned 4.1.1-1build1. L6 stands as a findings row: the gap existed precisely because composing stock tools does not reproduce the agent environment.
- **B — branchfs POSIX fidelity (vendored patches; make the baseline stronger).** Working copy `baselines/branchfs` (upstream `531fb41` + uncommitted patches), release binary rebuilt at the path `adapters_branchfs.py` copies in. Three fixes, all reproduced-as-described before patching: (1) `rmdir` now checks the merged view and returns `ENOTEMPTY` for non-empty dirs (`fs_helpers::rmdir_checked` + `dir_is_empty_in_branch`) instead of tombstoning whole subtrees (the pip `removedirs`→conda-env-vanish class); (2) `rename` migrates the source inode entry to the destination (`InodeManager::rename_path`) so open handles stay valid (the pytest `_write_pyc` traceback storms), plus a self-rename no-op guard; (3) create/mkdir/symlink clear tombstones (the git lockfile class) — plus a companion bug found while testing: `unlink` now uses `symlink_metadata` so dangling delta symlinks can be deleted/recreated. Regression: 6 new FUSE-mount tests; **28/28 integration + 7/7 ioctl + 13/13 release-binary suites pass**. Post-sweep addendum: a **4th patch** closed the residual sphinx orig-271 divergence — `unlink`/`rename`-overwrite orphaned still-open fds (pytest's `TemporaryFile` = create + immediate unlink on FUSE, which lacks `O_TMPFILE`; overlayfs is structurally immune). Backing now moves to a per-branch `orphans/` slot (`preserve_open_backing`), keeping open handles valid; +3 regression tests; suites re-run inside the criu image against the .so.4 release binary: **31/31 + 7/7 + 11/11**. (Binary ABI note: the release binary is built inside `branchfs-builder:questing` — the rebuilt criu image dropped the legacy `libfuse3.so.3` the host-built binary linked.)
- **C — agentvfs serves `/dev`.** initrd now `mount -o move /dev` into the real root before `switch_root`, with `ASRUN_FATAL` lines to the serial console on any mount failure (PID 1 stdio is `/dev/console` even without devtmpfs); guest-init verifies `[ -c /dev/null ]` loudly and mounts tmpfs `/dev/shm` (POSIX-sem traffic off the store). Fixture builder re-packs when guest-init/fc_fixture change (the v5 staleness hole). Fixtures re-packed for all 8 instances.
- **D1 — git-criu OOM at 2 GiB.** Owner decision 2026-08-10: envelope raised to **4 GiB on all five arms** (matrix.json `envelope` amendment; §1). The 2 GiB OOM evidence stays in the v5 record; v6 measures the glue at 4 GiB.
- **D2 — conda py3.6 ASCII.** git-criu's driver now runs `/usr/bin/python3` (rootfs interpreter), matching branchfs/deltabox.
- **E — agentenv-fc reset timeouts (8 cells).** Root cause was NOT restore scaling (rollback server-side 0.03–0.5 s on heavy instances): post-restore, sandbox egress flips from fast-fail REJECT to blackhole DROP, so replayed `curl` steps burned full timeouts (up to ~300 s each; django q3 has 8 unwrapped curls). Fix (adapter-side shim, server-side fix remains the proper remedy): `_restore_egress_fastfail` after every rollback/fork-child resume — one in-guest rtnetlink pass keeping envd/DNS routes and deleting the default route, self-verified by a fast-fail probe; failure marks the verb row failed (loud). Validated live: **sympy reset PASS 685.9 s** (v5: timed out at 900 s), rc 0/0, completeness 81/81, rollbacks ~0.5 s; django reset re-checked in the v6 spot checks. Reset cell budget 900→1200 s (matrix.json amendment — sympy is legitimately slow, not stuck). Also fixed a `wait_done` sid=None race the validation exposed.
- **F — branchfs at sphinx scale (6 cells).** OUTCOME: **withdrawn as a limitation — it was bug-driven, not scale-driven.** With the B-series patches, sphinx linear completes (115 s, 139/139 steps; 283 s after the 4th patch with full rc parity). The v5 "FUSE branching does not survive doc-build file churn" reading is corrected: what doc-build churn exercised were the tombstone/rename/unlink-handle fidelity bugs, and fixing them removed the failure entirely.
- **G — guest-env fidelity.** guest-init now forces `HOME=/root` (PID 1 inherits `HOME=/` from the kernel, so `${HOME:-/root}` never fired) — matplotlib font-cache import and django orig 74 family.
- **H — completeness blind spot.** harness asserts per-cell step-count completeness (executed vs annotated origs across all lineages) + the driver's clean-exit marker (`steps-log.csv` on docker arms; `ASRUN_DONE rc=0` on agentvfs-fc — `wait_done` previously returned on the marker's *presence* alone); an incomplete cell now fails loudly, and gate14 phase 2 asserts the field exists and is ok.

### 8c. Headline readings (preliminary)

- **A4 fork economics holds and widens**: git-criu 44–49 s + **8.4–10.1 GB** by-value per 4-child fork (matplotlib peak 10.05 GB), and the glue needs > 2 GiB RSS (D1). agentvfs store per fork is **1.0–8.1 MB** (CAS by-reference + lazy serve) — 3 orders below git-criu, ~30–100× below agentenv (73–272 MB block-level child uppers).
- **Checkpoint steady state**: agentvfs 147–658 ms (Diff + incremental split) vs agentenv 429–780 ms vs branchfs 884–1147 ms vs git-criu 503–5033 ms (conda `git add` scan dominates) vs deltabox-sim 185–229 ms (latency floor, semantics reference).
- **Rollback**: agentvfs 381–690 ms on all 6 instances; agentenv 352–362 ms but only where its reset survives (2/6).
- **Store per checkpoint**: agentvfs 271–658 MB vs agentenv 406–780 MB vs git-criu 669–1127 MB vs branchfs/deltabox 9–81 MB (fs-delta only — §7b note c: never equate store across substrate families).
- **Environment reproduction is the process-arms' quiet gap**: 58 cells failed rc-validation on tool/egress grounds (A), zero state-semantics divergences on VM arms beyond C/G — composing stock tools does not reproduce the agent *environment*; VM arms do.
- agentvfs-fc arm record: 28/36 cells clean; its 8 failures are all C/G (guest-env fidelity), none are state-op correctness.

## 9. Second full-matrix run — gate14 v6 (2026-08-11) + v6.1 targeted re-run

Provenance: tree `1528e33` (the §8b-B fix package) + baseline-strengthening patches landed in the run window (§9b; committed after the fact as `5e16e06` fork repair, `bde760a` deadlines). Envelope: **4 GiB all arms** (matrix.json amendment 2026-08-10). 6 instances × 16 cells × 2 counted runs = 192 cells. Raw: `/mnt/disk/tmp/p14-gate-v6/` (`gate14.log`, `findings.csv` 164 rows, per-cell `perop.csv`).

Sequence (stamped, not retconned): v6 raw result **170 ok / 22 failed → GATE14_FAIL** — every failure reproduced identically in run2 (no flakes in 384 cell executions). The 22 triaged to two fixable causes (§9b) + one structural family (§9c). Fixes landed, then v6.1 re-ran the affected cells into the same tree (git-criu fanout ×3 instances; the **whole branchfs arm** so the record rides one baseline binary): 42 cells, both counted runs, all ok. Final merged tree: **182 ok / 10 failed → GATE14_FAIL — and the 10 are all structural (§9c), kept red by owner decision.**

### 9a. Measured verbs (median of per-instance medians over 2 counted runs; range across instances; store MB)

| verb | git-criu | branchfs-criu | deltabox-sim | agentenv-fc | agentvfs-fc |
|---|---|---|---|---|---|
| checkpoint (linear) | 562–1138 ms / 744–1241 | 869–1034 / 10–102 | 170–198 / 10–102 | 557–854 / 654–5876 ¹ | 263–501 / 499–1008 |
| checkpoint (fanout) | 705–3346 / 669–1129 | 913–1327 / 10–93 | 174–206 / 9–92 | 632–1880 / 671–933 | 1593–2294 / 377–661 |
| checkpoint (reset) | 559–1178 / 719–1187 | 850–2135 / 10–94 | 165–198 / 10–94 | 466–714 / 508–736 | 391–1251 / 516–773 |
| rollback (reset) | 1084–1714 | 1148–2015 | 1081–1630 | 447–619 | 419–631 |
| fork N=4 (fanout) | **28.9–51.8 s / 8354–10377** | 4.2–9.0 s / 2–95 visible ² | 1.1–1.3 s / 1–94 | 2.9–52.2 s ³ / 0–581 | 4.9–61.3 s ³ / **1–16** |

¹ agentenv store is thermal: run1 (cold content-addressed store) 2.3–5.9 GB/checkpoint (4 GiB guest memory + sealed overlaybd upper, first population); run2 (dedup-warm) 0.65–0.93 GB. Both recorded; never equate cold and warm rows, and never equate store across substrate families (§7b note c).
² branchfs store is the *visible* delta — by-value base copies behind it (§3).
³ VM-arm forks block to children-completion — workload-bound, wall ≈ slowest child.

### 9b. v6 failure census → fixes landed (v6 → v6.1)

| cluster | cells | root cause | disposition |
|---|---|---|---|
| branchfs-criu × matplotlib timeouts | 6 | latent upstream deadlock: `apply_setattr` followed symlinks — teardown `chown -R` hit a matplotlib `result_images` absolute symlink pointing into the daemon's own mount → single-threaded FUSE self-deadlock. Pre-existing (A/B-proven vs the pre-patch binary); exposed because the fixed image lets the workload *reach* its symlink-creating suite (v5 fast-failed at 127 first) | branchfs patch #5: `AT_SYMLINK_NOFOLLOW` on all setattr paths + regression test. mpl linear **159 s** post-fix (was 900 s timeout); arm now 36/36 |
| git-criu fanout children rc 128 | 6 (38 mismatches) | our pairing glue: worktree `.git` pointer dangles in the child's private mount ns (`fatal: not a git repository`); second defect: worktrees carry only tracked bytes — gitignored built `.so`s never reached children (ImportError) | `adapters_git`/`replay_driver`: `child_main_binds` re-export + pointer repair; `_overlay_ignored` copies the git-ignored set per child (by value, inside the timed window — +326 MB worst fork ≈ 3% of the by-value materialization; the A4 finding stands). Fanout now 6/6 clean; ref-sharing caveat documented (children share the main repo's ref namespace) |
| structural git-criu divergences | 10 | §9c | kept red — owner decision; documented below |

### 9c. The structural residual — 10 cells, all git-criu (owner decision 2026-08-12: gate stays red; no stamps for behavior-class divergences)

Both families are structural to git-as-checkpointer — unfixable without turning the baseline into a different tool:

1. **Gitignored-file state is uncapturable** (matplotlib reset: 5 within-arm entries origs 51/61/65/71/73 first 0→rerun 1, 5 cross entries origs 76/80/117/129/144 arm 1 vs null 0). The checkpoint versions only git-tracked content; rollback's `git clean -fdxq` then deletes the gitignored in-place-built C extensions the workload imports — post-rollback imports fail. The A2 coverage finding demonstrated end-to-end: untracked/ignored artifacts do not survive checkpoint → rollback.
2. **The checkpointer's commits are workload-visible** (sphinx 267/273, matplotlib 144: `git stash && pytest …; git stash pop` — after the checkpointer's commit the stash finds nothing, pop rc 1 vs null 0. sympy 85 inverted, arm 0 vs null 1: the arm restores /tmp from the commit — *more* faithful than the null's accumulating /tmp).

Contrast rule with the one stamped family: agentenv-fc curl rc 7 vs null 6 (in `ACCEPTED_RC_DIVERGENCE`) is an *expression* difference with identical fs-visible effect; the git-criu families are *behavior* divergences (imports/stash genuinely fail vs succeed) — behavior-class divergence is exactly what the gate must keep red to demonstrate. The 10 cells are the A1/A2/A3 evidence base, at full completeness with every state verb `ok`.

### 9d. Headline readings (v6, 4 GiB era — final)

- **Arm records: agentvfs-fc 36/36, agentenv-fc 36/36, deltabox-sim 36/36, branchfs-criu 36/36, git-criu 26/36, null 12/12.** Both VM arms clean on every instance, every shape, both runs.
- **A4 fork economics holds at 4 GiB**: agentvfs store per 4-child fork **1–16 MB** (CAS by-reference + lazy serve) vs agentenv 0–581 MB (dedup-thermal) vs branchfs 2–95 MB visible (by-value behind) vs deltabox 1–94 MB vs git-criu **8.35–10.38 GB** — three orders of magnitude agentvfs↔git-criu, sustained after the baseline's fork children were repaired to full fidelity.
- **Checkpoint steady state**: agentvfs 263–501 ms linear (Diff + incremental split; Full c1 ~2.4 s at 4 GiB) vs agentenv 557–854 vs git-criu 562–1138 vs branchfs 869–1034 vs deltabox 170–198 (latency floor, semantics reference).
- **Rollback**: agentvfs 419–631 ms and agentenv 447–619 ms — both VM arms sub-second **on all 6 instances** (v5: agentenv reached only 2/6 before its egress blackhole; the shim closed that).
- **Environment reproduction is still the process arms' quiet gap — now priced**: getting git-criu/branchfs to reproduce the reference environment cost a codified image rebuild, 5 branchfs patches, and worktree-glue repair; the VM arms needed none of it (L6).
- agentvfs-fc's v5-era bugs (C/G) stayed closed; one NEW SUT bug was found by the v6 spot checks and fixed pre-matrix (nodeid-switch getcwd ENOENT, commit `96b1e6a`).
- Requests side-matrix (`psf__requests-1921/-6028`): **abandoned 2026-08-12 (owner decision)** — two start attempts proved the multi-hour cell walls (a 32-cell pass is days, not "overnight"); cost ≫ marginal evidence. The requests pair stays excluded; the 6-instance matrix is the counted matrix. The attempt did surface one harness fix (`bde760a`: internal wait_done/deadline caps now follow the cell budget).
