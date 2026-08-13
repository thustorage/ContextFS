# Agent-state baselines — per-baseline & per-operation configuration (REVIEW)

Status: **gate14 v7 2026-08-12 — agentvfs-fc arm re-run with the fix package, 48/48 PASS — §11 is the current agentvfs-fc record.** Evening follow-ups in §12: hugetlbfs whole-granule memserve landed (opt-in, `AGENTVFS_FC_HUGEPAGES=1`), the §11a release-nydusd divergence does not reproduce, the §10 residual is narrowed to the per-op FUSE serving path (timeouts + memory-backing ruled out; NPF-collapse stamped by the kvm-exit trace — 1.59M → 50.6k). Morning follow-ups in §13: release repro attempt #2 clean under morning-fast idle (release −11% wall). **§14: gate14 v8rel 2026-08-13 — release-default flip attempt FAILS 43/48 (all 5 failures sphinx agentvfs-fc, release-only orig-267 stash/pop divergence; release diverges 7/8 cells vs debug 0/8+ across days). Debug stays the record default; §11 remains the agentvfs-fc record.** Blobcache prefetch knob `AGENTVFS_FC_PREFETCH=1` landed as a marginal (~7% fs-step) reducer, opt-in. gate14 v6 complete 2026-08-11 — see §9 for the other arms' record: 182 ok / 10 structural-failed of 192 cells × 2 counted runs at the 4 GiB envelope; arm records agentvfs-fc 36/36 (v6 era), agentenv-fc 36/36, deltabox-sim 36/36, branchfs-criu 36/36, git-criu 26/36 (§9c structural), null 12/12. Requests side-matrix abandoned 2026-08-12 (owner decision — cost ≫ marginal evidence). Sources: `benchmarks/agent-state/adapters_{git,branchfs,deltabox,agentenv,fc}.py`; warmup cells in `out/`; matrix raw trees `/mnt/disk/tmp/p14-gate-v6/` (v6) and `/mnt/disk/tmp/p14-gate-v7/` (v7).

Condensed 2026-08-12: warmup-era tables (2 GiB) and the v5 full-matrix detail were removed; full text of every removed section: `git show 0889a1f:benchmarks/agent-state/baselines-config.md`.

## 0. Shared workload environment (identical across all five)

| item | value |
|---|---|
| workload | frozen replay of `benchmarks/trajectory-gen/frozen/<iid>.steps.jsonl` (same `replay_driver.py`, same steps, think-cap 0) |
| instance env | canonical SWE-bench image content (`/testbed` + `/opt/miniconda3`); identical bytes on all arms |
| network | off; installs replay against the offline mirror |
| state verbs | `checkpoint k`, `rollback k`, `fork N=4` at annotated points; checkpoints fire at quiescent go-waits |
| measurement | perop.csv: latency_us, store_bytes_delta, rss_bytes_delta per verb |

## 1. Resource envelope (aligned)

All five arms: **2 CPU / 4 GiB / no swap / no net** (docker arms: `--memory=4g --memory-swap=4g --cpus=2`; agentvfs-fc: `mem_size_mib: 4096`; agentenv-fc: `memoryMB: 4096`).

**Amended 2026-08-10 (owner decision, post-v5 triage): 2 GiB → 4 GiB on ALL arms.** v5 cause D1's 45 memcg OOM kills were the git-as-checkpointer glue exceeding the 2 GiB envelope (`git` at ~2.0 GiB anon RSS over the 1.6 GB conda env); because the aligned envelope is the fairness contract, every arm rises together rather than relieving git-criu alone. The 4 GiB re-measure on the calibration instance confirmed every frozen latency bound holds (≥2.7× headroom) — **no re-budget required** (matrix.json amendment carries the numbers).

Captured-state asymmetry is architectural, not a config bug: the driver process tree is ~7–21 MB RSS (CRIU dump sizes), while a VM snapshot covers the whole 4 GiB guest (agentenv diff snapshot ~0.5–0.8 GB dedup-warm / 2.3–5.9 GB cold-store; agentvfs Diff memsnap + CAS 0.5–1.0 GB — §9a). This **is** a finding (perop `store_bytes_delta` records it); the process tree is not inflated artificially.

## 1a. Coverage boundary & probe suite (2026-08-08)

**Covered mutable scope**: `/testbed`, `/opt/miniconda3`, `/tmp`, `/root` — identical on the process-level arms, content-equivalent on the VM arms (whole guest). `/var` excluded as infra noise; the boundary is itself a findings row.

**Probes** (`annotate.py` + `replay_driver.py`; verdicts in `run/coverage-probes.json`): around every checkpoint, deterministic files at `/tmp` + conda env + `/root` and a detached orphaned ticker are written pre- and post-checkpoint; after each rollback both directions are asserted — pre material survives (files byte-exact, ticker alive at the checkpoint instant), post material is gone (files absent, ticker dead).

- **fs coverage**: all five arms pass both directions.
- **runtime coverage = VM-arms-only (measured)**: on CRIU arms the detached ticker is neither in the dump tree nor killed at rollback (counter skew / log recreation within one tick). Expected per arm; flips only with full-machine restore.

## 2. git-criu

`docker run -d --init --privileged --network none --memory=4g --memory-swap=4g --cpus=2 -v cell/criu-images:/criu-images -v cell/testbed:/testbed -v cell/opt/miniconda3:/opt/miniconda3 agentstate-criu:questing` (criu 4.1.1; tini reaps zombies; teardown chowns binds so cells self-clean). Image recipe: `criu-image/Dockerfile` (v6 rebuild adding curl / conda PATH / python3.10 / texlive+gs — the v5 58-cell tool-gap class; old image kept as `agentstate-criu:questing-prev5`).

**Coverage**: two repos — the testbed's own SWE-bench repo (kept separate; an embedded repo added from a parent becomes a gitlink) + a repo at `/` whose `.git/info/exclude` is `/*` + negations for the covered paths (`clean` on it is `-fd` without `-x` — ignored == protected; the /testbed repo cleans `-fdx`). One-time /-repo add at prepare: ~15 s, off the verb path.

| verb | mechanism |
|---|---|
| checkpoint k | `criu dump --track-mem --leave-running --shell-job` → `git add -A && git commit` in both repos (the conda add scan dominates — the pairing-glue cost) |
| rollback k | SIGKILL → truncate driver.log → `git reset --hard` + `git clean` in both repos → eager `criu restore` → `go {resume_step}` |
| fork N=4 | per child one worktree per repo + `child_main_binds` re-export + worktree-pointer repair (v6.1 fix: the pointer dangles in the child's private mount ns — every child git command rc 128) + `_overlay_ignored` (worktrees carry only tracked bytes; gitignored built artifacts are copied in by value, inside the timed setup); driver self-forks onto binds (private mount ns). Ref-sharing caveat: children resolve refs through the main repo's shared namespace |

Measured: §9a. Structural limitations demonstrated (kept red in the gate): §9c.

## 3. branchfs-criu

Same container/CRIU half as git-criu; fs half is BranchFS (FUSE). One store per covered path (a branchfs store keys to ONE base tree) → 4 stores with group verbs; bases re-bound ro at `/base-ro/<key>`, mounts at the real paths. `--passthrough` NOT used (criu cannot re-open dumped passthrough-FUSE fds — measured). Driver runs rootfs python3: interpreter pages must not be mmap'd from a mount whose branch switches under it (measured).

**Baseline definition (v6): upstream `531fb41` + 5 conservative POSIX-fidelity patches** (working copy `baselines/branchfs`, exported as `benchmarks/agent-state/branchfs-patches.patch`; release binary built inside `branchfs-builder:questing` so it links the image's libfuse3.so.4): (1) `rmdir` ENOTEMPTY on non-empty dirs; (2) `rename` keeps open inodes valid; (3) create/mkdir/symlink clear tombstones; (4) unlink/rename-overwrite preserve open-fd backing via a per-branch orphan slot; (5) setattr always `AT_SYMLINK_NOFOLLOW` (the absolute-symlink self-deadlock fix); plus a dangling-symlink `unlink` companion. Suites: 32/32 integration + 7/7 ioctl + 11/11 release-binary, all green inside the criu image.

| verb | mechanism |
|---|---|
| checkpoint k | same dump → per mount `create <k> -p <current>` + `create work-<k> -p <k>` (`-p <current>` is load-bearing — bare `create` forks **main** and silently drops everything since the last checkpoint) |
| rollback k | kill driver → per mount `abort` (falls back to frozen `<k>`) → same eager restore |
| fork N=4 | per child per path: staging mount + child branch off the checkpoint branch — every branch materializes a full base copy (**by-value across branches**: ~2.1 GB/branch on the conda store; perop records the *visible* delta only) |

Also measured: FUSE roots expose `@<branch>` selector dirs — fork children can read sibling/parent branch state (isolation by convention). Measured: §9a.

## 4. deltabox-sim

Same container; one DeltaFS-sim stack per covered path (`/deltafs/<key>`, real paths symlinked). Driver on rootfs python3 (same mmap constraint — D7 family). Deviations D1–D11 stamped (D9/D10 real-driver mappings; D11 = detached background writers).

| verb | mechanism |
|---|---|
| checkpoint k | `criu dump` (full; D6) → SIGSTOP → per-stack layer switch (4× rename/fresh/mount-move) → SIGCONT |
| rollback k | SIGKILL → per-stack reassembly → eager `criu restore` (D8) |
| fork N=4 | Topology A per stack: per-child private upper over each shared frozen stack (D10) |

Probes: fs pass both directions; runtime tickers fail as designed. Latency floor on every verb — simulation of the DeltaBox API cost: a semantics reference, not a performance competitor. Measured: §9a.

## 5. agentenv-fc

AgentENV `07933a6` server (root, host kernel 7.0.0-28 — 6.17.0-35 oopses in `ublk_init_queues`), Firecracker + overlaybd/ublk, **Diff** snapshots with KVM dirty tracking. `POST /sandboxes-cold {image: swebench/sweb.eval.x86_64.<iid>, memoryMB: 4096, timeout: 3600, autoPause: false, allowInternetAccess: false}`.

| verb | mechanism |
|---|---|
| checkpoint k | `POST /sandboxes/{id}/snapshots` (pause → seal overlaybd upper → diff-memsnap → resume); store = host du of `snapshot-store/` + `snapshot-local-cache/` around the POST — **thermal**: first population of the content-addressed store costs GBs at 4 GiB, dedup-warm re-runs 0.65–0.93 GB (§9a ¹) |
| rollback k | **no rollback verb**: `DELETE /sandboxes/{id}` → `POST /sandboxes {templateID: snapshotID}`; memory+disk resume at the snapshot instant; then `_restore_egress_fastfail` (v6 fix — post-restore egress flips REJECT→blackhole in AgentENV; the in-guest rtnetlink shim re-applies fast-fail, keeping envd/DNS routes; without it replayed curls burn full timeouts — the v5 "reset scaling" timeouts were exactly this) |
| fork N=4 | `POST /sandboxes/{id}/fork {count: 4}` — parent snapshotted in place once (recorded separately as `fork_snapshot_bytes`), children boot from it; verb blocks to children-completion + probe check; child store = host walk of each child's overlaybd upper |

Probes: all pass both directions, files and processes — pre-checkpoint ticker resumes with its counter exactly at the checkpoint instant (memory↔fs paired); post-checkpoint ticker never exists after rollback. Measured: §9a.

## 6. agentvfs-fc (system under test)

Firecracker direct (`machine-config {vcpu_count: 2, mem_size_mib: 4096}`; `track_dirty_pages` OFF since 2026-08-12 — §10 root cause; Diffs fall back to mincore-resident, the agentenv design point; guest RAM pre-faulted in `guest-init.sh`; release nydusd preferred when built), vendored nydusd + writable CAS layer root, kernel+initrd fixture. In-guest driver over serial/file mailbox. Measured: §9a.

| verb | mechanism |
|---|---|
| checkpoint k | every verb-path checkpoint = `snapshot_type: Diff` (fresh mem path each) + `memsnap split --incremental --parent-manifest <mem_base>` — only dirty extents hashed, holes inherit the parent's chunk hash, the emitted manifest is complete; `snap-k.mem` deleted after the split (memory counted exactly once). The Diff chain's one-time Full root is taken at **prepare, off the verb path** (amendment below); the file fallback keeps Full-on-verb-path |
| rollback k | agentvfs fs rollback (~20 ms) → kill FC+daemon+serve → fresh daemon on the shared store + warm-pool FC claim → pre-armed memsnap serve (0 on the verb path; its store open happens post-checkpoint) → `snapshot/load` **Uffd** backend |
| fork N=4 | per child — own store layered on parent_store, own memsnap serve (manifest + parent store, complete manifests), own daemon+FC, per-child uffd load; by-reference children, lazy serve of the working set. **Amended 2026-08-12: children spawn+load in parallel threads** (serialized daemon/FC/socket waits were ~1.5–2 s of the fork wall; GOs still go out only after ALL loads — resume-order semantics unchanged; §10) |

Fallback semantics: `AGENTVFS_FC_RESTORE` selects coherent chains — `file` = the legacy chain (Full snapshots + full splits + raw mem kept + File restore; a Diff mem file cannot be File-loaded), `uffd` (default) = the optimized chain. **Pool scope note: the warm pool is FC-only** — a pre-spawned daemon on the live store either recover-truncates the active daemon's unfsynced appends on open (the `f785819` hazard class) or, via a layered `parent_store` open (flat read-only), breaks the commit chain past one restore; the daemon therefore spawns at claim as the store's sole RW owner (its recovery of the dead lineage's unfsynced tail is exactly the rollback's discard). The baseline Full deliberately does NOT live in the pool — it runs on the cell's initial daemon, already the sole RW owner.

**Amended 2026-08-12 (post-v6 SUT improvement; owner-approved target: match agentenv-fc's flat fanout row): the one-time Full moved to `prepare()` (`_baseline_full`), off the verb path.** Agentenv's own diff baseline is sandbox creation (`POST /sandboxes-cold`), so this aligns the accounting boundary rather than moving it — the v6 "checkpoint (fanout)" row (1593–2294 ms) was the 2-checkpoint median keeping Full c1 visible (raw perop: c1 Full 2.4–3.5 s vs c2 Diff 0.35–1.1 s on every instance × run; the linear/reset medians hid the same Full). The baseline is side-recorded to `run/prepare-baseline.json` (snap/split µs + store bytes — the §5 `fork_snapshot_bytes` precedent); its chunks stay in the store, so c1's cumulative-du store reading still accounts for them. Pool-scope constraint respected per the paragraph above. Validated same-day on django__django-11532 (reset + fanout + linear cells): every verb-path checkpoint Diff (snap 177–387 ms), rollbacks 431–542 ms and forks ~5.2 s unchanged vs the v6 cells, rc-validation 0 unexpected, completeness 79/79, coverage probes pass both directions; the django fanout cell record becomes mean(306, 387) ≈ 347 ms vs 2052 ms in v6 — under agentenv's 632–1880. §9a/§9d remain the v6 record; those rows refresh on the next agentvfs-fc arm re-run (36 cells × 2, v6.1-style).

## 7. Warmup & fairness history (condensed 2026-08-12)

Fairness actions landed 2026-08-08 (cgroup envelope alignment, vCPU parity, host-bind dump targets, store accounting, teardown chown, lineage-aware rc comparator, OUT/P0 overrides). Warmup sweeps: 2 GiB era 15/15 clean (2026-08-08); 4 GiB re-measure 15/15 clean (2026-08-10, post fix package — every frozen calibration bound holds with ≥2.7× headroom, no re-budget). Full tables and notes a–k: pre-condensation revision (`git show 0889a1f:benchmarks/agent-state/baselines-config.md` §7).

SUT bugs found via this harness (each with its own fix commit + regression test): `f785819` store_dump recover-truncate raced daemon appends; `baba847` O_APPEND write emulation vs writeback full-content flushes (+ nydusd SAVE vring drain); `96b1e6a` nodeid switch on first mutation of a base-backed dir (guest getcwd ENOENT — the matplotlib orig-1 class).

## 8. First full-matrix run — gate14 v5 (2026-08-09/10; condensed out 2026-08-12)

v5 (2 GiB era): 6 instances × 16 cells × 2 counted runs = 192 cells, **78 ok / 114 failed**, every failure triaged to 7 root causes + 1 harness blind spot. Demonstrated-limitation classes L1–L6: git-as-checkpointer pairing-glue cost (latency/disk/memory, incl. 45 memcg OOM kills at 2 GiB); branchfs FUSE POSIX fidelity; branchfs at doc-build scale (later **withdrawn** — bug-driven, cured by the patches); agentenv restore "scaling" (later root-caused to the post-restore egress blackhole); fork store asymmetry; environment reproduction as the process arms' quiet gap. Full v5 text: pre-condensation revision (`0889a1f` §8/§8a/§8b/§8b-B/§8c) and the spec's "Issues recorded — matrix run v5". The fix package it produced is folded into the per-arm config above (§2/§3/§5) and the spec's fix-package section.

## 9. Second full-matrix run — gate14 v6 (2026-08-11) + v6.1 targeted re-run

Provenance: tree `1528e33` (the v5 fix package) + baseline-strengthening patches landed in the run window (§9b; committed after the fact as `5e16e06` fork repair, `bde760a` deadlines). Envelope: **4 GiB all arms** (matrix.json amendment 2026-08-10). 6 instances × 16 cells × 2 counted runs = 192 cells. Raw: `/mnt/disk/tmp/p14-gate-v6/` (`gate14.log`, `findings.csv` 164 rows, per-cell `perop.csv`).

Sequence (stamped, not retconned): v6 raw result **170 ok / 22 failed → GATE14_FAIL** — every failure reproduced identically in run2 (no flakes in 384 cell executions). The 22 triaged to two fixable causes (§9b) + one structural family (§9c). Fixes landed, then v6.1 re-ran the affected cells into the same tree (git-criu fanout ×3 instances; the **whole branchfs arm** so the record rides one baseline binary): 42 cells, both counted runs, all ok. Final merged tree: **182 ok / 10 failed → GATE14_FAIL — and the 10 are all structural (§9c), kept red by owner decision.**

### 9a. Measured verbs (every range below is min–max over the 12 per-run cell medians — 6 instances × 2 counted runs; per-instance values in §9a-i)

**Verb latency** (milliseconds unless marked s):

| verb | git-criu | branchfs-criu | deltabox-sim | agentenv-fc | agentvfs-fc |
|---|---|---|---|---|---|
| checkpoint (linear) | 562–1138 | 869–1034 | 170–198 | 557–854 | 263–501 |
| checkpoint (fanout) | 705–3346 | 913–1327 | 174–206 | 632–1880 | 1593–2294 |
| checkpoint (reset) | 559–1178 | 850–2135 | 165–198 | 466–714 | 391–1251 |
| rollback (reset) | 1084–1714 | 1148–2015 | 1081–1630 | 447–619 | 419–631 |
| fork N=4 (fanout) | 28.9–51.8 s | 4.2–9.0 s | 1.1–1.3 s | 2.9–52.2 s ¹ | 4.9–61.3 s ¹ |

**Store growth per verb** (MB; **not comparable across substrate families** — §1 captured-state asymmetry):

| verb | git-criu | branchfs-criu | deltabox-sim | agentenv-fc | agentvfs-fc |
|---|---|---|---|---|---|
| checkpoint (linear) | 744–1241 | 10–102 | 10–102 | 654–5876 ² | 499–1008 |
| checkpoint (fanout) | 669–1129 | 10–93 | 9–92 | 671–933 | 377–661 |
| checkpoint (reset) | 719–1187 | 10–94 | 10–94 | 508–736 | 516–773 |
| fork N=4 (fanout) | **8354–10377** | 2–95 visible ³ | 1–94 | 0–581 | **1–16** |

¹ VM-arm forks block to children-completion — workload-bound, wall ≈ slowest child; the CRIU arms' fork rows are setup-only (children run their suffixes off the verb path, recorded separately as `children_done_us`).
² agentenv store is thermal: run1 (cold content-addressed store) 2.3–5.9 GB/checkpoint (4 GiB guest memory + sealed overlaybd upper, first population); run2 (dedup-warm) 0.65–0.93 GB. Both recorded; never equate cold and warm rows.
³ branchfs store is the *visible* delta — by-value base copies behind it (§3).

### 9a-i. Per-instance record (the six counted SWE-bench instances)

Each value is the per-instance cell record from `findings.csv` — the mean of the two per-run cell medians. The §9a summary ranges are instead min–max over the 12 per-run cell medians (6 instances × 2 counted runs), so the per-instance extrema below do not coincide exactly with the summary endpoints. Footnotes ¹–³ apply; the null arm (0/0 rc reference) is not listed.

**Verb latency per instance** (ms unless marked s):

| verb | instance | git-criu | branchfs-criu | deltabox-sim | agentenv-fc | agentvfs-fc |
|---|---|---|---|---|---|---|
| checkpoint (linear) | django | 586 | 927 | 180 | 714 | 267 |
| checkpoint (linear) | matplotlib | 709 | 952 | 188 | 849 | 495 |
| checkpoint (linear) | pylint | 1112 | 902 | 195 | 585 | 346 |
| checkpoint (linear) | pytest | 616 | 954 | 181 | 697 | 447 |
| checkpoint (linear) | sphinx | 622 | 960 | 185 | 719 | 453 |
| checkpoint (linear) | sympy | 678 | 932 | 185 | 691 | 445 |
| checkpoint (fanout) | django | 1080 | 1131 | 187 | 1209 | 2052 |
| checkpoint (fanout) | matplotlib | 1180 | 974 | 189 | 798 | 1736 |
| checkpoint (fanout) | pylint | 870 | 945 | 190 | 1259 | 1602 |
| checkpoint (fanout) | pytest | 3216 | 940 | 198 | 779 | 1704 |
| checkpoint (fanout) | sphinx | 707 | 1011 | 183 | 769 | 1706 |
| checkpoint (fanout) | sympy | 1888 | 937 | 186 | 654 | 1795 |
| checkpoint (reset) | django | 583 | 936 | 189 | 589 | 846 |
| checkpoint (reset) | matplotlib | 802 | 1532 | 194 | 696 | 994 |
| checkpoint (reset) | pylint | 652 | 856 | 179 | 472 | 436 |
| checkpoint (reset) | pytest | 1141 | 901 | 174 | 588 | 453 |
| checkpoint (reset) | sphinx | 603 | 922 | 187 | 551 | 577 |
| checkpoint (reset) | sympy | 923 | 966 | 183 | 545 | 681 |
| rollback (reset) | django | 1400 | 1177 | 1353 | 482 | 506 |
| rollback (reset) | matplotlib | 1442 | 1611 | 1114 | 486 | 532 |
| rollback (reset) | pylint | 1125 | 1450 | 1090 | 490 | 452 |
| rollback (reset) | pytest | 1086 | 1201 | 1612 | 529 | 542 |
| rollback (reset) | sphinx | 1142 | 1194 | 1363 | 557 | 603 |
| rollback (reset) | sympy | 1132 | 1203 | 1294 | 451 | 465 |
| fork N=4 (fanout) | django | 34.1 s | 7.2 s | 1.1 s | 3.0 s | 5.0 s |
| fork N=4 (fanout) | matplotlib | 50.9 s | 4.3 s | 1.1 s | 3.0 s | 5.7 s |
| fork N=4 (fanout) | pylint | 35.3 s | 5.3 s | 1.2 s | 10.3 s | 23.5 s |
| fork N=4 (fanout) | pytest | 31.5 s | 5.8 s | 1.2 s | 12.4 s | 40.7 s |
| fork N=4 (fanout) | sphinx | 30.4 s | 5.8 s | 1.1 s | 3.0 s | 6.3 s |
| fork N=4 (fanout) | sympy | 30.1 s | 6.6 s | 1.1 s | 52.1 s | 60.7 s |

**Store growth per instance** (MB unless marked KB; rollback omitted — 0 on every arm and instance):

| verb | instance | git-criu | branchfs-criu | deltabox-sim | agentenv-fc | agentvfs-fc |
|---|---|---|---|---|---|---|
| checkpoint (linear) | django | 745 | 12 | 12 | 572 | 460 |
| checkpoint (linear) | matplotlib | 1129 | 9.9 | 9.3 | 892 | 660 |
| checkpoint (linear) | pylint | 678 | 8.9 | 8.8 | 646 | 349 |
| checkpoint (linear) | pytest | 670 | 82 | 81 | 681 | 652 |
| checkpoint (linear) | sphinx | 804 | 27 | 27 | 670 | 725 |
| checkpoint (linear) | sympy | 697 | 47 | 47 | 792 | 562 |
| checkpoint (fanout) | django | 708 | 12 | 11 | 601 | 350 |
| checkpoint (fanout) | matplotlib | 1084 | 9.9 | 9.2 | 820 | 500 |
| checkpoint (fanout) | pylint | 637 | 9.4 | 9.1 | 567 | 324 |
| checkpoint (fanout) | pytest | 629 | 82 | 81 | 711 | 564 |
| checkpoint (fanout) | sphinx | 662 | 27 | 27 | 741 | 620 |
| checkpoint (fanout) | sympy | 662 | 54 | 54 | 683 | 445 |
| checkpoint (reset) | django | 830 | 12 | 12 | 491 | 434 |
| checkpoint (reset) | matplotlib | 1129 | 10 | 9.4 | 713 | 600 |
| checkpoint (reset) | pylint | 678 | 8.7 | 8.6 | 467 | 335 |
| checkpoint (reset) | pytest | 674 | 82 | 81 | 481 | 598 |
| checkpoint (reset) | sphinx | 958 | 27 | 27 | 549 | 683 |
| checkpoint (reset) | sympy | 697 | 16 | 16 | 568 | 396 |
| fork N=4 (fanout) | django | 8517 | 4.0 | 3.4 | 435 KB | 1.0 |
| fork N=4 (fanout) | matplotlib | 10376 | 1.5 | 997 KB | 286 | 959 KB |
| fork N=4 (fanout) | pylint | 8529 | 2.4 | 1.9 | 208 | 1.5 |
| fork N=4 (fanout) | pytest | 8354 | 79 | 75 | 220 | 8.1 |
| fork N=4 (fanout) | sphinx | 8485 | 19 | 19 | 33 KB | 1.5 |
| fork N=4 (fanout) | sympy | 8391 | 67 | 70 | 473 | 6.0 |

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
- **Environment reproduction is still the process arms' quiet gap — now priced**: getting git-criu/branchfs to reproduce the reference environment cost a codified image rebuild, 5 branchfs patches, and worktree-glue repair; the VM arms needed none of it.
- agentvfs-fc's v5-era bugs (C/G) stayed closed; one NEW SUT bug was found by the v6 spot checks and fixed pre-matrix (nodeid-switch getcwd ENOENT, commit `96b1e6a`).
- Requests side-matrix (`psf__requests-1921/-6028`): **abandoned 2026-08-12 (owner decision)** — two start attempts proved the multi-hour cell walls (a 32-cell pass is days, not "overnight"); cost ≫ marginal evidence. The requests pair stays excluded; the 6-instance matrix is the counted matrix. The attempt did surface one harness fix (`bde760a`: internal wait_done/deadline caps now follow the cell budget).

## 10. In-guest exec-speed gap — dig of 2026-08-12 (root cause found; fix package landed)

Sparked by the fork N=4 row (§9a: agentvfs 4.9–61.3 s vs agentenv 2.9–52.2 s; footnote ¹ makes the verb wall ≈ the slowest child's suffix replay, so any in-guest speed gap lands in this row). Method: synthetic op-class probes (`benchmarks/trajectory-gen/frozen/fsdig{,2..6}__pytest-5631.steps.jsonl` via `harness.py --adapter null|agentvfs-fc`), an initrd-packed python probe booted directly under qemu/FC binaries (no fs device — `/tmp/vmm-matrix/`), and `bpftrace` exit histograms. Fixtures/slim kernel/traces under `/mnt/disk/agentstate/` and `/tmp/vmm-matrix/`.

**Root cause: NPF-exit storms on the FC guest's demand-mapped RAM** (this AMD host has no hardware dirty logging). Two independent sources, both confirmed by `tracepoint:kvm:kvm_exit` histograms (initrd probe, identical kernel+workload: **797k NPFs under FC vs 1.3k under qemu** in one 18 s window; fixture cell: **1.59M NPFs**):
1. **First-touch population**: FC has no BIOS, so guest RAM starts unmapped and every first touch of a guest-physical page is an NPF exit (~2–4 µs × 4 KiB). Qemu is immune because SeaBIOS pre-touches all RAM during POST. ≈1 s per fresh guest GiB, paid mid-run wherever the footprint grows.
2. **Dirty-tracking write-protects**: with `track_dirty_pages` on, KVM write-protects guest pages and re-arms them at every snapshot's bitmap clear — every first write per page per epoch is another NPF exit. This is why the fixture stack stayed slow even after pre-faulting (a checkpoint re-protects everything the pre-fault warmed). **agentenv's design is immune to both**: `track_dirty_pages=false` (their Diff = mincore-resident — their code comment says exactly this) and snapshot-image-based sandbox creation.
FC-generic: identical penalty on our FC debug/release AND agentenv's pinned FC 1.15.1-patch-v1; kernel-independent (Ubuntu 6.17-generic ≈ purpose-built 6.1.175 slim ≈ agentenv's exact 6.1.175 vmlinux, all under FC).

**Fix package (landed in this tree; every cell rc-validation 0 / completeness green / probes both directions):**
- `track_dirty_pages` now OFF by default in uffd mode (`AGENTVFS_FC_TRACK=1` re-enables) — Diffs fall back to mincore-resident (fatter snaps: django fanout c1/c2 ≈ 1.2 s vs 0.3 s tracked-Diff, still ≤ agentenv's band; store dedup absorbs the content).
- Guest-RAM **pre-fault in `guest-init.sh`** (touch ~2.8 GiB once at boot, ~3 s, off the verb path — the SeaBIOS equivalence). Fixture repack per iid picks it up via the existing mtime check.
- **Release `nydusd` preferred when `target/release/nydusd` exists** (`AGENTVFS_NYDUSD_BIN` overrides) — the debug daemon was a real per-request tax on fs-heavy steps.
- Plus the two earlier fixes from the same dig: prepare-time baseline Full (§6 amendment) and threaded fork spawn (§6 fork row).

**Dead ends, all measured**: 2M hugetlbfs backing **eliminates** the penalty in the bare initrd probe (listcomp80M 5.04→1.85 s = qemu parity) but the memsnap serve's 4 KiB-granule `UFFDIO_ZEROPAGE`/`COPY` EINVALs on hugetlbfs regions — the uffd restore hangs (reset cell's first rollback); unblocking it needs 2 MiB-granule serve ops (SUT-side change, not landed). `huge_pages=Transparent` (host THP) never engaged (AnonHugePages stayed 0). `mitigations=off`, KSM (host counters all zero), guest kernel class, CPUID exposure (all perf flags present), debug-vs-release FC: all no-ops. Guest RAM bandwidth and ALU speed were at parity throughout (memset ladder 0.85–1.2×, bash loop 1.0×).

**Results (pytest fanout, heaviest instance):** fork f2 72.0 s (v6) → 50.4 s; parent f2-suffix execution 58.9 → 46.0 s; orig-38 pytest step 30.8 → 26.3 s vs null 8.05 / agentenv 7.41. Synthetic op-classes improved most: tmpfs write+read 0.36→0.09, warm store-read 0.23→0.12, python40M 5.57→4.57 (null 1.93).

**Residual — OPEN.** A ~3.3× gap on fs+mm-mixed suite steps survives every knob above; agentenv's production stack (ublk block rootfs + balloon/DAMON + their kernel build) runs the same bytes at null parity, so ~1× is achievable. Remaining suspect territory: the virtiofs vhost-user serving path itself (per-request guest→nydusd round trips vs their kernel-cached block reads) and any FC fork device-layer overhead. Next tools: in-guest `perf record` (add perf to the fixture) to split the residual between exits and guest-mm cycles; a block-rootfs fixture variant; the 2 MiB-granule serve change.


## 11. gate14 v7 — agentvfs-fc arm re-run with the fix package (2026-08-12, current agentvfs-fc record)

Driver: the three same-day fix commits (`36ba58a` baseline Full at prepare, `fc03de5` parallel fork spawn, `b7d158e` NPF-storm package: track_dirty_pages OFF + guest-RAM pre-fault) needed a record refresh. Run: `GATE14_ARMS="null,agentvfs-fc"`, 6 instances × 3 shapes (+null linear) × 2 counted runs = 48 cells, `OUT=/mnt/disk/tmp/p14-gate-v7/`, phase-0 skipped (Python-adapter-only changes; gate9d's stamped kernel-7.0 D4 flaps). Sequence (stamped, not retconned): initial run **42 ok / 6 failed → GATE14_FAIL** — all 6 sphinx agentvfs-fc (orig 227/267 `git stash && pytest; git stash pop` divergences, deterministic in both runs; §11a). Root-caused to the release nydusd the same day, default reverted to debug, and v7.1 re-ran the 6 cells into the same tree (v6.1 pattern): all green. **Final merged tree: 48/48 ok → GATE14_PASS.** Other arms not re-run; their rows remain the v6 record (§9).

### 11a. The v7 failure cluster → release-nydusd regression

sphinx orig 227/267 (`git stash && pytest …; git stash pop`) diverged 2/2 runs with the release nydusd and pass 6/6 with debug (everything else of the package present in both). Failure mode: with release, the pytest modifies `tests/roots/test-ext-autodoc/target/classes.py` while the stash is held, so `git stash pop` merge-conflicts (rc 1 vs null 0); in the reset cell the behavior flips across restore lineages. No debug-assert gate in the serving path — the difference is timing-level write visibility (release is faster); root untraced, flagged for SUT investigation before release can be the default. The adapter comment at `NYDUSD` carries the pointer.

### 11b. Measured verbs — v7 agentvfs-fc (min–max over the 12 per-run cell medians; per-instance in parentheses)

| verb | latency v7 (per-instance) | store v7 | v6 for contrast |
|---|---|---|---|
| checkpoint (linear) | 1144–1423 ms (django 1172, matplotlib 1212, pylint 1144, pytest 1225, sphinx 1423, sympy 1235) | 481–852 MB | 263–501 ms / 499–1008 MB |
| checkpoint (fanout) | 1134–1362 ms (django 1171, matplotlib 1246, pylint 1134, pytest 1174, sphinx 1362, sympy 1144) | 432–704 MB | 1593–2294 ms / 377–661 MB |
| checkpoint (reset) | 338–781 ms (django 756, matplotlib 781, pylint 345, pytest 356, sphinx 714, sympy 338) | 421–751 MB | 391–1251 ms / 516–773 MB |
| rollback (reset) | 348–702 ms (django 364, matplotlib 407, pylint 348, pytest 416, sphinx 702, sympy 354) | 0 | 419–631 ms |
| fork N=4 (fanout) | 2.4–54.3 s (django 2.6, matplotlib 2.9, pylint 19.4, pytest 27.4, sphinx 3.9, sympy 54.2) | **1.0–7.9 MB** | 4.9–61.3 s / 1–16 MB |

### 11c. Headline readings (v7)

- **The checkpoint (fanout) anomaly is closed**: 1593–2294 ms (v6) → **1134–1362 ms** — every verb-path checkpoint is now a Diff against the prepare-time baseline root (§6 amendment), matching agentenv's flat row shape (their v6: 632–1880 ms).
- **The track-off trade is explicit**: Diffs are mincore-resident (no KVM write-protect NPFs), so checkpoints are fatter (linear 1144–1423 vs v6's tracked-Diff 263–501) and linear cell walls pay +17–27 s — while fanout/reset walls improve up to −70 s (pytest reset 189→120, sphinx fanout 309→260) and the NPF-storm workload tax is gone. `AGENTVFS_FC_TRACK=1` restores the v6 checkpoint profile at the price of the storms.
- **A4 fork economics strengthen**: 1.0–7.9 MB per 4-child fork (v6: 1–16 MB) with fork latency 2.4–54.3 s (v6: 4.9–61.3) — the light forks now run ~2.5–3.9 s (parallel spawn + warmer execution); the heavy suffixes (sympy 54.2, pytest 27.4, pylint 19.4) remain workload-bound (§10 residual).
- **Rollback holds sub-second everywhere**: 348–702 ms, all 6 instances, both runs.
- v6 (§9) stays the historical full-matrix record; §11 supersedes it for the agentvfs-fc arm only.

## 12. Follow-up digs of 2026-08-12 (evening): hugetlbfs whole-granule memserve, release-nydusd repro, residual attribution

Three follow-ups from §10/§11, landed or closed the same day.

### 12a. hugetlbfs (2 MiB) guest RAM: the memserve granule path (code landed, opt-in)

The §10 close-out left 2M hugetlbfs backing as "qemu parity in bare probes, but the serve's 4K-granule uffd ops EINVAL on it". The serve now fills whole granules:

- **Mechanics** (`src/agentvfs/src/memserve_fc.rs`): the handshake's `page_size` becomes each region's fill granule (Firecracker reports the machine's `huge_pages`; the vendored nydusd now `fstatfs`s the mem-table fd and reports `f_bsize`). A fault on a granule>4K region resolves to its WHOLE granule: all 512 slots assembled (zero slots as zeros — hugetlbfs offers no `UFFDIO_ZEROPAGE` at all), ONE `UFFDIO_COPY`, then a **mandatory `UFFDIO_WAKE`** — pinned empirically on the 7.0 host: hugetlbfs COPYs must be 2 MiB-aligned (smaller EINVAL), fault events report the granule base, and **COPY does NOT wake the parked faulting thread** (the anon/shmem auto-wake does not transfer; without the explicit wake the restored vCPU parks forever). The cross-uffd EEXIST+wake (the Gate-12 flake class) was re-pinned at 2 MiB: the other mapper's granule COPY EEXISTs, the wake un-parks this ctx's waiter with the shared-cache content. Kernel-backed tests (hugetlbfs two-uffd topology, skip-clean with no hugepages reserved) + pure parse/resolve tests; full agentvfs suite green.
- **Plumbing**: `AGENTVFS_FC_HUGEPAGES=1` (opt-in) sets `huge_pages:"2M"` at prepare; restores/fork children inherit it from the vmstate (one flag covers the chain); `AGENTVFS_FC_RESTORE=file` refuses the combination (FC cannot File-load hugetlbfs snapshots). Diff snapshots ride FC's mincore fallback, which is hugetlbfs-aware (a resident hugepage reports as 512 4K markers — fatter Diffs, correct). `AGENTVFS_FC_PREFAULT=0` passes `asprefault=0` to skip the guest-RAM pre-fault (its NPF purpose is moot at 2M — ~1.4k faults per GiB — and it only fattens mincore Diffs). `AGENTVFS_FC_FUSE_TIMEOUT` tunes entry/attr cache seconds (the §12e A/B).
- **Validation cells** (all green, `AGENTVFS_FC_HUGEPAGES=1`): django reset (uffd restore chain + Diff snapshots + backend stream), django fanout + pylint fanout (fork children), pytest linear. Direct granule proof in fork-child serve logs: `57344 pages / 112 faults` = exactly 512 pages/fault — restore-side fault count collapses ~512× (112 faults to restore a django child), and the backend stream's one fault EEXIST-skipped (`pages=0`) without stalling the guest (the cross-uffd wake in production).

### 12b. Perf reading + the single-run noise lesson

On this matrix the hugepage config lands **neutral within noise**: django reset 76.1 s wall vs v7's 73.3–73.9, fanout 55.9 vs 53.9–54.6; pylint fork2 34.5 vs 37.8 s (v7r1); pytest linear 118.7–126.7 vs 104.4–107.3 (see the drift caveat). With `AGENTVFS_FC_PREFAULT=0` the checkpoint stores thin out (django fanout c1/c2 277/412 MB vs 376/551 MB prefault-on) at flat latency. **Decision: hugepages stay OPT-IN** — correctness proven, but no gate-level perf claim: that needs a full gate run on a quieter machine. 4K+prefault stays the default record config (§11).

**The noise lesson (methodological — applies to every future step-level A/B):** single-run cells on this host are unreliable for <30% effects. pytest linear orig-38 across six runs same-day: 4K = 25.5 / 27.3 s (v7, 12:36/13:49) and 33.7 s (17:10); 2M = 40.1 / 35.3 s (16:45) and 32.2 s (17:15). orig-40: 11.4/11.5 s morning, 16.4–20.8 s afternoon. Both configs drift ~1.5–2× slower morning→afternoon (machine-state drift; idle freq/load readings clear nothing — root unclaimed). A single-run "hugepages slow fs steps +40%" alarm was a sample of that drift and died to the repeat (2M 32.2 ≈ 4K 33.7) and to the controlled probe (fresh-boot fsdig7, same code, one variable: pytest step 36.2 s on 4K vs **30.1 s on 2M**; MM listcomp 2.37 vs 2.31).

### 12c. §11a follow-up: the release-nydusd sphinx divergence DOES NOT REPRODUCE

- Minimal probe (new `sphinxdig__sphinx-9229` fixture: pristine repo + the orig-210 edit + the orig-227 `git stash && pytest; git stash pop` + stat/find instrumentation): **clean in BOTH builds** — pytest never writes `classes.py` (size constant 558, no files newer than the marker under `tests/roots`, `POP_RC=0`). The naive "pytest rewrites the file" mechanism is not it.
- Full-trajectory sphinx linear with the release nydusd (same binary as the v7 failures): **1/1 clean** — orig-227 rc=0 (the v7 failure signature absent); orig-267 rc=1 is the accepted checkpointer-commit class (§9 note 2) that the debug build also exhibits.
- Reading: §11a's "deterministic 2/2" was a timing-window race sample, not a deterministic release defect — both builds live near the same stash/pop race window (the morning-fast machine state likely widened it). **Default stays debug** (the conservative record choice); release stays opt-in via `AGENTVFS_NYDUSD_BIN`. To cash release's ~20% fs-heavy win, the next step is a repro under morning-fast conditions or a dedicated race-hunt on the stash/pop sequence (fixture + steps committed: `benchmarks/trajectory-gen/frozen/sphinxdig__sphinx-9229.steps.jsonl`).

### 12d. §10 residual (~3.3× fs+mm steps): two hypotheses killed, attribution narrowed

- **FUSE entry/attr timeouts — NOT it**: `AGENTVFS_FC_FUSE_TIMEOUT=60` vs 1.0 on pytest linear: orig-38 35.3 vs 40.1 s (inside the drift band), walls 126.1 vs 126.7 s. Re-validation storms are not the residual.
- **Memory backing/NPF — NOT it**: the hugepage A/B (§12b) moves nothing on fs-heavy steps either (the fsdig7 collect-only probe: 0.79 vs 0.91 s, noise).
- **What it is**: the per-op FUSE serving path itself — vhost-user round-trips through nydusd + RAFS + the agentvfs store. agentenv-fc rides overlaybd (block backing, in-guest ext4 cache) and runs the same step at null parity (7.41 vs 8.05 s), so the VM layer is free; file-granular serving is the entire gap. Reducers on the table, none landed: release nydusd (~20% on fs-heavy in the v7 warmups; gated on §12c's repro), blobcache warmup, or a block-backing variant for hot paths.
- **NPF-collapse stamped** (kvm-exit trace, fsdig2 pytest linear cell, `tracepoint:kvm:kvm_exit` counted by reason over the cell window): 4K run 1,588,930 NPFs (reason 1024 = SVM_EXIT_NPF) of 1,768,046 total vmexits; the `AGENTVFS_FC_HUGEPAGES=1` twin run **50,600 NPFs** of 243,406 total — a **31× NPF collapse** (7.3× total-vmexit collapse), the whole-granule serve mechanism confirmed at the hypervisor level (residual NPFs are ordinary guest boot/anon population, not the memsnap stream). Both cells complete/clean; walls 40.0 (4K) vs 50.9 s (2M) — inside the §12b drift band, no perf claim. Raw: `/tmp/vmm-matrix/trace-cell-bpf.txt` vs `trace-cell-huge-bpf.txt`; harness trees `/mnt/disk/tmp/npf-trace{,-huge}/`.
- Follow-ups still open: a gate14 re-run on a quieter machine for any hugepage perf claim. The 2M line is parked: hugepage reservation released 2026-08-12 evening (`vm.nr_hugepages=0`).

## 13. Follow-up digs of 2026-08-13 (morning-fast machine): release repro attempt #2 + blobcache-prefetch A/B

### 13a. Release-nydusd sphinx repro under morning-fast idle conditions — DOES NOT REPRODUCE either

Interleaved 2+2 (`AGENTVFS_NYDUSD_BIN=target/release/nydusd` vs default debug, sphinx-doc linear, host idle load 0.07): **release 2/2 clean on the §11a orig-227 stash/pop signature** (rc=0 both runs), debug 2/2 clean. orig-267 flipped per-build this time (release 1/1 rc=1, debug 0/0 rc=0) — the accepted checkpointer-commit class, rc-validation green on all 4 cells. Combined with §12c, the release build is **3/3 cells clean** on the v7 failure signature across afternoon and morning-fast machine states; §11a's "deterministic 2/2" was a narrow timing window neither state reopens. Walls under identical interleaved conditions: release 278.9/284.5 vs debug 314.1/316.8 s — release −11% on the sphinx linear wall. **Default still stays debug** (a default flip needs a full gate run, not 2 cells), release stays opt-in; the §12c race-hunt option is downgraded to standby since no repro has survived contact. Raw: `/mnt/disk/tmp/spx-morning/`.

### 13b. Blobcache warmup (RAFS prefetch_all) — marginal reducer, NOT the §12d answer

New opt-in knob `AGENTVFS_FC_PREFETCH=1` → `rafs.prefetch = {enable, prefetch_all, threads:8, batch_size:1MiB}` in both adapter cfg writers (bulk-copies the localfs blobs into blobcache at mount, off the verb path). fsdig7 linear, 3+3 interleaved, all green: fs-heavy pytest step 31.3–33.3 (prefetch) vs 33.7–34.4 s (control) — non-overlapping, ~7%; walls 65.7–68.4 vs 67.6–68.7 (~3%). Tax: the boot-time MM compute step runs slower (2.35–2.49 vs 2.27–2.34 s, non-overlapping the other way) — the 8 prefetch threads steal CPU during early steps. Reading: with a **localfs** backend a blobcache hit and a backend miss are both local file reads, so warmup can only skim the difference; the §12d residual is the per-op FUSE/vhost-user round-trip *count* (guest page-cache miss → daemon call per file/page), which warmup does not reduce. Knob stays available but opt-in; the residual's remaining reducers are release nydusd (§13a, ~11% wall) or a block-backing variant. Raw: `/mnt/disk/tmp/pf-ab/`.

## 14. gate14 v8rel 2026-08-13 — release-nydusd default-flip attempt FAILS at gate level (43/48)

Run: `GATE14_ARMS="null,agentvfs-fc"` with `AGENTVFS_NYDUSD_BIN=target/release/nydusd`, morning-fast idle host, `OUT=/mnt/disk/tmp/p14-gate-v8rel/` (attempt 1 died in phase 0 on the stale r4 test-count pin — 303 → 308 for the 5 §12a tests, stamped re-pin in gate9d; attempt 2 phase-0 clean PASS). Result: **43 ok / 5 failed → GATE14_FAIL**. All 5 failures are sphinx agentvfs-fc (run1 linear/fanout/reset, run2 fanout/reset; run2 linear passed), all one divergence: **orig-267** (`git stash && pytest test_ext_imgconverter; git stash pop`) arm rc=1 vs null rc=0. **orig-227 — the v7 signature — was clean in all 6 cells**; a sibling stash/pop step tripped instead.

- **Release-vs-debug tally on the sphinx stash/pop steps**: release diverges 7/8 cells (§13a orig-267 rc=1 2/2 + v8 5/6); debug 0/8+ clean (v7.1 6/6 + §13a 0/2). The correlation is with the BINARY (interleaved same-host A/Bs on both days); host state only modulates WHICH stash/pop step trips (orig-227 in v7's afternoon, orig-267 in v8's morning).
- **§13a correction (stamped, not retconned)**: its "release 3/3 clean cells; race-hunt downgraded to standby" was under-sampled — probe cadence (2–3 cells) misses what gate cadence (6 cells, ~2.5 h of prior cells' host state) catches. The race-hunt is back on as the gate for any release default.
- **Decision**: debug stays the record default; release stays opt-in via `AGENTVFS_NYDUSD_BIN`. The flip now requires tracing/fixing the write-visibility race itself (a failing ~85%-repro exists: any sphinx agentvfs-fc cell on release), not more clean probes.
- Drift control: null-arm v8/v7 wall ratios 0.92–1.13 (host comparable-to-slightly-faster). Verb medians (release vs v7 debug, ±drift): forks flat (0.88–1.01×); fanout checkpoints 1.09–1.25× slower; reset checkpoints mixed (0.30–1.47×) — no gate-level verb win to lose from staying on debug.
