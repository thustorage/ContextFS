# Agent-state baselines — per-baseline & per-operation configuration (REVIEW)

Status: **current record = gate14 v7 (2026-08-12) for the agentvfs-fc arm — 48/48 PASS — and gate14 v6.1 (2026-08-11) for the other arms — 182 ok / 10 structural-failed (kept red by owner decision) of 192 cells × 2 counted runs, 4 GiB envelope.** Perf line parked 2026-08-13 (owner decision): the §10 residual (~3.3× on fs+mm suite steps vs agentenv) is attributed to the per-op FUSE/vhost-user serving path; every reducer probed is left opt-in (§4). gate14 v8rel (release-nydusd flip attempt) FAILED 43/48 → race ROOTED + FIXED 2026-08-13 (§4d: st_ino eviction + guest-mtime clobber, not write visibility); **release is the record default since the fix** (gate14 v13final sphinx subset 8/8 PASS on the trace-free fixed release binary; a full-matrix refresh is the residual validation). Raw trees: `/mnt/disk/tmp/p14-gate-v6/` (v6), `/mnt/disk/tmp/p14-gate-v7/` (v7), `/mnt/disk/tmp/p14-gate-v8rel/` (v8rel FAIL), `/mnt/disk/tmp/p14-gate-v13final/` (v13fix PASS). Requests side-matrix abandoned 2026-08-12 (owner decision — cost ≫ marginal evidence).

Condensed 2026-08-13 (second condensation): run-by-run narrative removed (v5 triage, warmup sweeps, v7 failure sequence, v6 failure census, the §12–§14 follow-up dig logs). Full text: `git show 10e3f51:benchmarks/agent-state/baselines-config.md`; first condensation (2 GiB era + v5 detail): `git show 0889a1f:benchmarks/agent-state/baselines-config.md`. Section-number map for code comments citing this file: §6 = agentvfs-fc config (now §2), §9/§9a/§9c = v6 record (now §3b), §10 = exec-speed dig (now §4a), §11/§11b = v7 record (now §3a), §11a/§12c/§13a/§14 = release-nydusd race saga (now §4d), §12a = hugetlbfs granule serve (now §4c), §12d = residual attribution (now §4b).

## 0. Shared workload environment (identical across all arms)

| item | value |
|---|---|
| workload | frozen replay of `benchmarks/trajectory-gen/frozen/<iid>.steps.jsonl` (same `replay_driver.py`, same steps, think-cap 0) |
| instance env | canonical SWE-bench image content (`/testbed` + `/opt/miniconda3`); identical bytes on all arms |
| network | off; installs replay against the offline mirror |
| state verbs | `checkpoint k`, `rollback k`, `fork N=4` at annotated points; checkpoints fire at quiescent go-waits |
| measurement | perop.csv: latency_us, store_bytes_delta, rss_bytes_delta per verb |

Envelope: **2 CPU / 4 GiB / no swap / no net** on all arms (amended 2 → 4 GiB 2026-08-10: git-as-checkpointer glue OOM-killed at 2 GiB; the aligned envelope is the fairness contract, so every arm rose together; frozen latency bounds re-verified with ≥2.7× headroom). Covered mutable scope: `/testbed`, `/opt/miniconda3`, `/tmp`, `/root` (VM arms: whole guest). Probes around every checkpoint/rollback assert both directions (fs coverage: all arms pass; runtime-ticker coverage: VM arms only — expected, CRIU dumps don't include the detached ticker). Captured-state asymmetry is architectural (driver process tree ~7–21 MB vs whole-4 GiB-guest snapshot) — recorded in `store_bytes_delta`, never equate across substrate families.

## 1. The baselines (current configs)

- **git-criu**: `docker run -d --init --privileged --network none --memory=4g --memory-swap=4g --cpus=2 -v cell/criu-images:/criu-images -v cell/testbed:/testbed -v cell/opt/miniconda3:/opt/miniconda3 agentstate-criu:questing` (criu 4.1.1). Checkpoint = `criu dump --track-mem --leave-running --shell-job` + `git add -A && git commit` in two repos (testbed + `/` with `.git/info/exclude` negations). Rollback = SIGKILL → `git reset --hard` + `git clean` → eager restore. Fork = per-child worktrees + pointer repair + `_overlay_ignored` by-value copy of gitignored built artifacts. Structural residual kept red: §3b note.
- **branchfs-criu**: same CRIU half; fs half is BranchFS (FUSE), one store per covered path (4 stores, group verbs), bases re-bound ro. Baseline = upstream `531fb41` + 5 POSIX-fidelity patches (`benchmarks/agent-state/branchfs-patches.patch`; built in `branchfs-builder:questing`; `--passthrough` unusable under CRIU — measured). Checkpoint = per-mount `create <k> -p <current>` + work branch (the `-p <current>` is load-bearing); rollback = per-mount `abort` + eager restore; fork = staging mount + child branch per path (**by-value across branches**: ~2.1 GB/branch on the conda store; perop records the visible delta only).
- **deltabox-sim**: same container; one DeltaFS-sim stack per covered path. Checkpoint = full dump → SIGSTOP → per-stack layer switch → SIGCONT; rollback = kill → reassembly → eager restore; fork = Topology A (per-child private upper over the shared frozen stack). Latency floor by design — a semantics reference, not a performance competitor.
- **agentenv-fc**: AgentENV `07933a6` server (Firecracker + overlaybd/ublk, host kernel 7.0.0-28 — 6.17.0-35 oopses in `ublk_init_queues`), Diff snapshots with KVM dirty tracking. Checkpoint = `POST /sandboxes/{id}/snapshots`; store reading is **thermal** (cold 2.3–5.9 GB, dedup-warm 0.65–0.93 GB). Rollback = DELETE + `POST /sandboxes {templateID: snapshotID}` + `_restore_egress_fastfail` (without it replayed curls burn full timeouts). Fork = `POST /sandboxes/{id}/fork {count:4}` — parent snapshotted in place once (`fork_snapshot_bytes`), verb blocks to children-completion.

## 2. agentvfs-fc (system under test) — current config

Firecracker direct (`machine-config {vcpu_count: 2, mem_size_mib: 4096}`, `track_dirty_pages` **OFF** — §4a), vendored nydusd (release build since the §4d fix, 2026-08-13) + writable CAS layer root, kernel+initrd fixture, guest RAM pre-faulted in `guest-init.sh`. In-guest driver over serial/file mailbox. Verbs:

| verb | mechanism |
|---|---|
| checkpoint k | every verb-path checkpoint = `snapshot_type: Diff` + `memsnap split --incremental --parent-manifest <mem_base>` (only dirty extents hashed; holes inherit; manifest complete; `snap-k.mem` deleted after the split). The Diff chain's one-time Full root is taken at **prepare, off the verb path** (`_baseline_full`, side-recorded to `run/prepare-baseline.json`) — aligns the accounting boundary with agentenv, whose diff baseline is sandbox creation |
| rollback k | agentvfs fs rollback (~20 ms) → kill FC+daemon+serve → fresh daemon on the shared store + warm-pool FC claim → pre-armed memsnap serve → `snapshot/load` **Uffd** backend |
| fork N=4 | per child: own store layered on `parent_store`, own memsnap serve + daemon + FC, per-child uffd load; by-reference children, lazy serve. Children **spawn+load in parallel threads**; GOs go out only after ALL loads (resume-order semantics unchanged) |

Pool scope: the warm pool is **FC-only** — a pre-spawned daemon on the live store either recover-truncates the active daemon's unfsynced appends (the `f785819` hazard class) or breaks the commit chain via a flat read-only `parent_store` open; the daemon spawns at claim as the store's sole RW owner. The baseline Full deliberately does NOT live in the pool.

Knobs (all in `adapters_fc.py`; defaults = the record config):

| env | default | effect |
|---|---|---|
| `AGENTVFS_FC_RESTORE` | `uffd` | `file` = legacy chain (Full snapshots + File restore; a Diff mem file cannot be File-loaded) |
| `AGENTVFS_FC_POOL` | 1 | warm-pool size |
| `AGENTVFS_FC_TRACK` | off | `1` re-enables KVM dirty tracking (v6 checkpoint profile at the price of NPF storms) |
| `AGENTVFS_FC_PREFAULT` | on | `0` passes `asprefault=0`, skipping the guest-RAM pre-fault |
| `AGENTVFS_FC_HUGEPAGES` | off | `1` = 2 MiB hugetlbfs guest RAM (§4c); needs uffd mode; refused with `RESTORE=file` |
| `AGENTVFS_FC_PREFETCH` | off | `1` = RAFS prefetch_all blobcache warmup (§4e) |
| `AGENTVFS_FC_DAX` | off | `1` = virtio-fs DAX window (§4g): per-inode DAX on marked base trees; DAX runs default to `vmlinuz-dax` (the async-removemapping patched kernel — stock deadlocks, `kernel-dax/`) |
| `AGENTVFS_FC_DAX_WINDOW` | 512 | DAX window MiB |
| `AGENTVFS_FC_DAX_PREFIXES` | `["/opt/miniconda3", "/usr"]` | JSON list — per-inode DAX mark scope (read-hot trees); `[]` = mark all base files |
| `AGENTVFS_FC_DAX_EXCLUDES` | `["/opt/miniconda3/conda-meta"]` | JSON list — deny-wins exclusions inside marked trees (runtime-mutated dirs) |
| `AGENTVFS_FC_FUSE_TIMEOUT` | 1.0 | FUSE entry/attr cache seconds (ruled out as the residual — §4b) |
| `AGENTVFS_FC_CENSUS` | off | `1` = Phase 16 attribution census (daemon+memserve JSONL census + in-guest step markers; §4i dig) |
| `AGENTVFS_NYDUSD_BIN` | `target/release/nydusd` | record default since 2026-08-13 — the release race was rooted + fixed (§4d); debug via override |
| `AGENTVFS_FC_BIN` / `AGENTVFS_FC_KERNEL` / `AGENTVFS_FC_INITRD` / `AGENTVFS_FC_KEEP` | — | binary/kernel/initrd overrides; keep sandboxes |

## 3. Current record

### 3a. agentvfs-fc — gate14 v7 (2026-08-12), 48/48 PASS

`GATE14_ARMS="null,agentvfs-fc"`, 6 instances × 3 shapes (+null linear) × 2 counted runs, debug nydusd. Measured verbs (min–max over the 12 per-run cell medians; per-instance in parentheses):

| verb | latency v7 (per-instance) | store v7 | v6 for contrast |
|---|---|---|---|
| checkpoint (linear) | 1144–1423 ms (django 1172, matplotlib 1212, pylint 1144, pytest 1225, sphinx 1423, sympy 1235) | 481–852 MB | 263–501 ms / 499–1008 MB |
| checkpoint (fanout) | 1134–1362 ms (django 1171, matplotlib 1246, pylint 1134, pytest 1174, sphinx 1362, sympy 1144) | 432–704 MB | 1593–2294 ms / 377–661 MB |
| checkpoint (reset) | 338–781 ms (django 756, matplotlib 781, pylint 345, pytest 356, sphinx 714, sympy 338) | 421–751 MB | 391–1251 ms / 516–773 MB |
| rollback (reset) | 348–702 ms (django 364, matplotlib 407, pylint 348, pytest 416, sphinx 702, sympy 354) | 0 | 419–631 ms |
| fork N=4 (fanout) | 2.4–54.3 s (django 2.6, matplotlib 2.9, pylint 19.4, pytest 27.4, sphinx 3.9, sympy 54.2) | **1.0–7.9 MB** | 4.9–61.3 s / 1–16 MB |

Readings: the checkpoint-fanout anomaly is closed (every verb-path checkpoint is a Diff against the prepare-time baseline root, matching agentenv's flat row shape). The track-off trade is explicit: Diffs are mincore-resident, so checkpoints are fatter than v6's tracked-Diff and linear walls pay +17–27 s, while fanout/reset walls improve up to −70 s and the NPF-storm workload tax is gone. Rollback sub-second everywhere.

### 3b. All arms — gate14 v6.1 (2026-08-11), 182 ok / 10 structural-failed

6 instances × 16 cells × 2 counted runs; the 10 failures are all git-criu structural (below), kept red by owner decision. **Arm records: agentvfs-fc 36/36 (superseded by §3a), agentenv-fc 36/36, deltabox-sim 36/36, branchfs-criu 36/36, git-criu 26/36, null 12/12.** The agentvfs-fc column below is the v6 value; current agentvfs-fc numbers are §3a.

**Verb latency** (min–max over the 12 per-run cell medians; ms unless marked s):

| verb | git-criu | branchfs-criu | deltabox-sim | agentenv-fc | agentvfs-fc (v6) |
|---|---|---|---|---|---|
| checkpoint (linear) | 562–1138 | 869–1034 | 170–198 | 557–854 | 263–501 |
| checkpoint (fanout) | 705–3346 | 913–1327 | 174–206 | 632–1880 | 1593–2294 |
| checkpoint (reset) | 559–1178 | 850–2135 | 165–198 | 466–714 | 391–1251 |
| rollback (reset) | 1084–1714 | 1148–2015 | 1081–1630 | 447–619 | 419–631 |
| fork N=4 (fanout) | 28.9–51.8 s | 4.2–9.0 s | 1.1–1.3 s | 2.9–52.2 s ¹ | 4.9–61.3 s ¹ |

**Store growth per verb** (MB):

| verb | git-criu | branchfs-criu | deltabox-sim | agentenv-fc | agentvfs-fc (v6) |
|---|---|---|---|---|---|
| checkpoint (linear) | 744–1241 | 10–102 | 10–102 | 654–5876 ² | 499–1008 |
| checkpoint (fanout) | 669–1129 | 10–93 | 9–92 | 671–933 | 377–661 |
| checkpoint (reset) | 719–1187 | 10–94 | 10–94 | 508–736 | 516–773 |
| fork N=4 (fanout) | **8354–10377** | 2–95 visible ³ | 1–94 | 0–581 | **1–16** |

¹ VM-arm forks block to children-completion — wall ≈ slowest child's suffix replay; CRIU-arm fork rows are setup-only (children run suffixes off the verb path, `children_done_us`).
² agentenv store is thermal: cold 2.3–5.9 GB/checkpoint, dedup-warm 0.65–0.93 GB — never equate the rows.
³ branchfs store is the *visible* delta — by-value base copies behind it (§1).

Per-instance latency record (mean of the two per-run cell medians; ms unless marked s):

| verb | instance | git-criu | branchfs-criu | deltabox-sim | agentenv-fc | agentvfs-fc (v6) |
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

**Structural residual (10 cells, all git-criu, kept red — the A1/A2/A3 evidence base at full completeness)**: (1) gitignored-file state is uncapturable — `git clean -fdxq` at rollback deletes the in-place-built C extensions the workload imports; (2) the checkpointer's commits are workload-visible — `git stash && pytest …; git stash pop` finds nothing to pop (sphinx 267/273, matplotlib 144; sympy 85 inverted — the arm restores /tmp from the commit, *more* faithful than null). Contrast the stamped accepted family: agentenv curl rc 7 vs null 6 is an *expression* difference with identical fs-visible effect; behavior-class divergence stays red by design.

Headline: **A4 fork economics** — agentvfs store per 4-child fork 1–16 MB (CAS by-reference + lazy serve) vs agentenv 0–581 MB (dedup-thermal) vs git-criu 8.35–10.38 GB. Environment reproduction is the process arms' priced gap (codified image rebuild + 5 branchfs patches + worktree-glue repair; the VM arms needed none of it).

## 4. Settled findings (2026-08-12/13 digs)

**a. NPF-storm root cause (fixed, folded into §2).** The in-guest exec-speed gap was NPF-exit storms on FC's demand-mapped RAM (no hardware dirty logging on this AMD host): first-touch population (no BIOS pre-touch; ~1 s per fresh guest GiB) + dirty-tracking write-protect re-arms per snapshot epoch. Proven by `kvm_exit` histograms (797k NPFs FC vs 1.3k qemu in one 18 s initrd probe). Fix package: `track_dirty_pages` OFF (Diffs = mincore-resident, the agentenv design point) + guest-RAM pre-fault at boot + parallel fork spawn + prepare-time baseline Full. Measured dead ends: host THP, `mitigations=off`, KSM, guest kernel class, CPUID exposure, FC debug-vs-release — all no-ops.

**b. Residual attribution (final).** The surviving ~3.3× on fs+mm-mixed suite steps vs agentenv is the **per-op FUSE serving path** — vhost-user round-trips through nydusd + RAFS + the agentvfs store. agentenv rides overlaybd (block backing, in-guest ext4 cache) at null parity (7.41 vs 8.05 s), so the VM layer is free. Ruled out by A/B: FUSE entry/attr timeouts, memory backing/NPF, blobcache warmth. The hugepage mechanism is stamped at the hypervisor level: `AGENTVFS_FC_HUGEPAGES=1` collapses NPFs 31× (1,588,930 → 50,600 in the traced cell) without moving fs-step latency. The only untried structural reducer is a block-backing variant (parked — complexity).

**c. hugetlbfs whole-granule memserve (landed, opt-in).** `RegionMapping` carries the handshake's page size as the fill granule; a fault on a 2 MiB region resolves to its whole granule (512 slots, one `UFFDIO_COPY`, then a **mandatory `UFFDIO_WAKE`** — hugetlbfs COPY does not un-park the faulting vCPU on kernel 7.0; cross-uffd EEXIST+wake re-pinned at 2 MiB). Vendored nydusd reports the mem-table fd's real page size via `fstatfs` (COPY-only ranges accepted — hugetlbfs has no ZEROPAGE). Validation cells all green (django reset/fanout, pylint fanout, pytest linear); serve-log proof `57344 pages / 112 faults` = exactly 512 pages/fault. Perf neutral-within-noise → opt-in only.

**d. release-nydusd stash/pop race — ROOTED + FIXED (2026-08-13).** With the release nydusd, sphinx `git stash && pytest …; git stash pop` steps diverged (rc 1 vs null 0): v7 orig-227 2/2, v8rel orig-267 5/6 cells, plus 2/2 in the 2026-08-13 morning probe — 7/8+ diverging cells on release vs 0/8+ on debug, interleaved same-host. The race was never a write-visibility bug: path-scoped daemon tracing on the FC repro (temporary instrumentation, since removed; raw evidence `/mnt/disk/tmp/race-trace/cells-t1`, `cells-t2`, gates `p14-gate-v10trace`, `p14-gate-v11keep`) showed every content read in the failing windows serving the correct bytes. The failure is git merge-ort's `verify_uptodate` (stat-vs-index) declaring a freshly-reverted file dirty, via TWO independent stat-incoherence mechanisms, both gated by the guest's 1.0 s dentry/attr TTL boundary (why release trips it and debug doesn't, and why 2–3-cell probe cadence never caught it):

1. **st_ino instability.** Pop's merge ran past the dentry TTL on a reverted file; the guest dropped the expired dentry, its FORGET drained the node, and `evict_if_drained` evicted the LIVE node — the immediate re-lookup minted a fresh nodeid for an untouched file, and the ino mismatch against the index record (non-racy: the file's mtime predates the index write, so no content re-check) read as "local changes would be overwritten". Named files correlated 1:1 with forget→evict→alloc triples in the trace. **Fix:** drain-eviction is deleted-nodes-only (`src/agentvfs/src/inode_table.rs`); live nodes linger at zero refs (nodeids still never reused; rollback invalidation via generation bumps unchanged). Table memory is now bounded by the live tree + undrained deleted zombies (noted for roadmap L0.2). Regression: `inode_table::tests::forget_relookup_returns_same_nodeid_for_live_path`.
2. **mtime clobbered at commit.** `commit_content_hash` re-stamped mtime with host-now on every staged commit, even though the guest's `file_update_time` SETATTR had already pushed the guest's own mtime (trace: the push lands between the write and the flush). git recorded the guest value; a TTL-expired revalidation later revealed the daemon's newer host stamp → phantom modification. In restored lineages the guest clock lags the host by minutes (the snapshot preserves the checkpoint-time clock), so the skew is seconds, not nanoseconds. **Fix:** a node flag (`mtime_from_guest`, serialized like the generation counter) set when a SETATTR applies mtime; staged commits keep the guest-owned value. Whole-content writes (create / O_TRUNC-in-open) still stamp host-now — the guest learns those values via the reply. Regression: `tests/vfs.rs::staged_commit_keeps_guest_owned_mtime`.

Fix 1 alone: gate14 v9fix subset — linear green ×2, fanout/reset red (mechanism 2). Both fixes: **gate14 v12fix2 (traced) and v13final (trace-free ship binary) — sphinx × null+agentvfs-fc × 3 shapes × 2 counted runs, 8/8 PASS, budgets frozen**; phase 0 (cargo test pin 310 + gate9d with only the stamped D4 flap) green. **Release flipped to the record default** in `adapters_fc.py`. Residual hazards (documented, not fixed): (a) a rename-vs-lookup window (the wt move and the table rewrite are separate atomic steps) could mint a duplicate nodeid under a multi-worker serving config — unreachable in the single-queue vhost-user configs used here and never observed in any trace; (b) the C++ desktop stack shares none of this code — its own inode/attr coherence is a separate, ungated audit.

**e. blobcache prefetch (landed, opt-in).** `AGENTVFS_FC_PREFETCH=1` → RAFS `prefetch_all` (8 threads, bulk localfs→blobcache copy at mount). fsdig7 3+3 interleaved: ~7% on the fs-heavy pytest step, ~3% wall, with a boot-time CPU tax on early compute steps. Marginal — with a localfs backend a blobcache hit and a backend miss are both local reads, so warmup cannot touch the per-op round-trip count.

**f. Methodology: single-run noise.** Cells on this host are unreliable for <30% effects (same config drifted 25.5–40 s morning→afternoon on identical code). Any step-level A/B needs interleaved repeats or a quieter machine; the null arm rides every gate as the drift control.

**g. virtio-fs DAX window (landed v1, opt-in).** `AGENTVFS_FC_DAX=1` → per-inode DAX on the marked read-hot trees (`dax_prefixes` = /opt/miniconda3 + /usr, minus conda-meta): guest reads/mmaps of base files map blobcache host pages straight into the guest through the FC fork's shared-memory window — zero FUSE round trips (gate13 B2 SIGSTOP proof). Requires `vmlinuz-dax` (kernel-dax/: upstream fuse_dax deadlocks in the virtio-fs completion worker; our async-removemapping patch). fsdig7 3+3 interleaved, 2026-08-14 (`out/p13-dax-ab3`; v1 `out/p13-dax-ab` same direction): engagement + correctness proven (3310/3310/3296 SHMEM_MAPs per on-cell, 0 mutation declines, all steps rc 0, completeness 4/4); **step latency ~neutral on the warm dig** (pytest step medians 21.05 off vs 21.95 on — the off-arm's guest page cache arrives warm inside the snapshot, so both arms ride memory-speed reads; the per-op FUSE path only fires on cold touches, which this dig lacks post-restore); interpreter-startup step ~11% (0.236→0.209 s median) and collect ~5% faster; **baseline store 13.7% smaller (168.7→145.6 MB median, tight across cells)** — guest page cache for marked files never enters the RAM image (the Phase 11/12 elision lever, delivered for the marked trees). Cold-touch / memory-pressure re-fault wins are mechanism-proven by gate13 but not matrix-measured — a cold-boot A/B is the follow-up. Two harness hazards found en route: conda-meta needs the deny-wins exclusion (conda mutates its history db under a marked tree; EACCES there is fatal to installs), and FC's per-request SHMEM_MAP info! wrote to stdout = the guest serial console — a line landing mid-ATVERB stranded a cell (v2 on-2); demoted to debug! (FC fork 0497cf00). v1 write hole: marked base files are immutable (mutations fail EACCES loudly); agent edits in /testbed are unaffected (unmarked → plain copy-up path). Cold-boot follow-up (2026-08-14, `out/p13-dax-cold-ab`, `cold-ab.sh`): fsdig8 = fsdig7's fs-heavy steps each preceded by a guest `sync; echo 3 > /proc/sys/vm/drop_caches` (exec.log COLD_DROP_OK on both arms — the drop landed), 3+3 interleaved, 6/6 steps in all six cells, 3352–3355 SHMEM_MAPs + ~3240 UNMAPs per on-cell (window eviction cycling under a >512 MiB marked tree — the async-removemapping path exercised at volume, no wedge), 0 mutation declines. **Refutation: cold ≈ warm for a local blobcache backend** — the off arm's cold steps match its own warm ab3 medians (collect 0.52 vs ~0.5 s; run 20.66 vs 21.05 s), so per-op FUSE round trips to a warm host cache cost ~nothing at this working-set scale. On-vs-off medians: collect 0.55 vs 0.52 s (neutral), run 18.99 vs 20.66 s (~8% but ranges overlap — inside the §4f <30% noise band), first interpreter start 0.20 vs 0.25 s (tight, ab3's ~11% direction), wall 74.0 vs 75.0 s. Baseline store reproduces exactly: 138.7 vs 160.7 MB median — the same 13.7% elision (ab3: 138.8/161.0). **Decision: the record matrix stays non-DAX — the flip criterion failed on latency.** DAX's matrix-measured value is the twice-reproduced store elision plus interpreter-start gains. Caveat that scopes the refutation: /testbed is unmarked in v1, so the dig's test-file traffic rode FUSE on both arms by design — what is refuted is the marked bulk-byte trees' data-path tax (where DAX engaged). The §4b fs+mm residual is therefore NOT marked-tree data round trips; the remaining suspects are /testbed small-file + metadata round trips (multi-queue serving is the claim-preserving reducer) and the mm side, not the data plane. Default OFF.

**h. virtio-fs multi-queue serving (landed Phase 15, 2026-08-14; default OFF — latency premise refuted).** `AGENTVFS_FC_REQUEST_QUEUES=N` (adapter) → nydusd `--request-queues N` + FC `num_request_queues` (the 9c surface, first exercised): N request queues with N daemon worker threads (hiprio folded into worker 0; the guest's per-CPU queue pick uses min(vcpus=2, N) on the matrix). The daemon serve path was rebuilt for it: direct `VhostUserBackend` impl (the crate's `RwLock<VhostUserBackendMut>` shim write-locks `handle_event` — a hidden second serializer), per-worker exit eventfds (a single shared eventfd wakes only the first reader), and the Phase 6 save drain re-based on a quiesce flag + vring-guard rendezvous with zero per-kick shared state (spec `docs/superpowers/specs/2026-08-14-agentvfs-phase15-multi-queue-design.md`). Phase 14's rename-stable identity was the recorded precondition. gate15 (`scripts/gate15-multi-queue.sh`): N=4 functional dig, rename-exchange storm with single-ino oracles (the Phase 14 race class end-to-end), SIGTERM clean worker join, and QEMU migrate-mid-dig at N=4 with a post-restore 2400-file oracle — all green. **Perf verdict: refuted as the §4b reducer, on both workload shapes.** (i) gate15's synthetic parallel metadata dig (4 in-guest workers, ~8.6k ops, entry/attr caching 0): mq4 305 vs mq1 245 cs medians, tight across 3+3 — **1.25× SLOWER**; the single worker batches kicks under EVENT_IDX and is never saturated at this arrival rate, so spreading requests only costs batching and adds wake overhead. (ii) Real dig (fsdig8, N=2, 3+3 interleaved, `out/p15-mq-ab`, `mq-ab.sh`): wall 74.2 = 74.2 s medians, pytest step 18.99 on vs 19.39 off (one off-arm 25.2 outlier; inside §4f noise), checkpoints identical (1.35 s). So "metadata round trips serialize on the single queue" does not survive measurement: the §4b per-op suspect narrows from queue SERIALIZATION to per-op path LENGTH — reducers that cut op count (readdirplus, landed) or remove the round trips wholesale (block-hybrid, parked) — plus the mm side. Default 1; the knob stays for saturated-worker shapes (many-vCPU guests, bulk non-DAX copy).

**i. Phase 16 attribution census + the §4b budget table (landed 2026-08-14; mm suspect refuted in-window, op-count mechanism confirmed with the daemon/transport split measured).** `AGENTVFS_FC_CENSUS=1` (adapter) → `AGENTVFS_CENSUS_DIR` env arms: per-opcode count+serve-time timers on all 32 AgentVfs FileSystem methods (read/write also record bytes), uffd fault/fill counters in memserve_fc's serve path, a 250 ms sampler writing `census-<role>-<pid>.jsonl`, and an in-band step-marker channel — a `setxattr("/", "user.agentvfs.census", ...)` intercepted ahead of the tree (the §4d guest-clock-lag lesson rules out any timestamp join), driver emission via the `ascensus=1` kernel cmdline (the `asshape=` precedent). Spec: `docs/superpowers/specs/2026-08-14-agentvfs-phase16-residual-attribution-design.md`. gate16 17/17: deterministic-dig op-count oracles (≥, never ==), marker isolation (in-guest xattr oracle + zero marker bytes in the committed store), synthetic overhead A/B 12 cs = 12 cs. **Dig A** (`census-ab.sh`, fsdig8 3+3 interleaved, `out/p16-census-ab`; join `census_join.py`): the pytest step costs **156.3k/156.9k/157.1k FUSE ops** across reps (tight — the workload is deterministic): lookup 25%, flush 14%, getattr 12%, ~361 MB read, only ~1.4 MB written. Σ in-daemon serve 4.8/6.4/7.9 s = 25–35% of the 19.4–22.9 s step wall, ≈46% (median) of the ~13.5 s gap vs the §4b null-parity frame — host-noisy per §4f where the op count is not. Serve time is concentrated: **fsync 2.3–5.5 s + opendir ~1.05 s ≈ 60% of Σserve**. **mm side: ZERO uffd faults on every exec step, all reps** — the lazy-RAM serve path does not fire in-window; the mm suspect is dead for the exec-step budget (Dig B's per-GiB ceiling is moot as the tiebreaker). Verdict per the pre-registered rule: Σfs lands at the <50% boundary, but the mechanism is measured end-to-end — the residual is **op count × per-op cost**, ~half inside the daemon (fsync/opendir-concentrated → targeted reducers: fsync batching / Phase 4's deferred WRITEBACK_CACHE, opendir path) and ~half in vhost-user transport + guest-kernel per-op overhead (removable only wholesale: block-hybrid's in-guest cache — its decision point opens with this sizing). Census overhead: on/off exec-step totals 24.4 vs 22.1 s medians (paired +0.4/+2.5/+1.9) — mechanism-bounded at ~20 ms of counter cost, inside the §4f <30% band; no budget asserted, record-only.

## 5. Reproduce

- Full gate: `OUT=/mnt/disk/tmp/p14-gate-vN bash scripts/gate14-agent-state-matrix.sh` (env: `GATE14_ARMS`, `GATE14_INSTANCES`, `GATE14_SHAPES`, `GATE14_SKIP_REGRESSION`; budgets frozen in `matrix.json`, asserted by the script; host must be otherwise idle — FC arms never overlap other VM work).
- Single cell: `cd benchmarks/agent-state && python3 harness.py --adapter <arm> --instance <iid> --shape linear|fanout|reset --out-dir <dir>`.
- Cold DAX A/B (§4g): `bash benchmarks/agent-state/cold-ab.sh` — fsdig8 3+3 interleaved into `out/p13-dax-cold-ab` (`OUT=` overrides; host idle, no leftover firecracker/nydusd).
- Multi-queue A/B (§4h): `bash benchmarks/agent-state/mq-ab.sh` — fsdig8 3+3 interleaved into `out/p15-mq-ab` (`OUT=` overrides; same idle-host rules). gate15 cells: `bash scripts/gate15-multi-queue.sh`.
- Census A/B (§4i): `bash benchmarks/agent-state/census-ab.sh` — fsdig8 3+3 interleaved into `out/p16-census-ab`; per-step budget table: `python3 benchmarks/agent-state/census_join.py <cell-out-dir>...`. gate16 cells: `bash scripts/gate16-attribution.sh`.
- Fixture gotcha: editing `guest-init.sh` requires a manual repack per iid — `bash benchmarks/agent-state/fc_fixture.sh <iid>` (the adapter only repacks when `boot.rafs` is missing).
- gate9d's r4 pin counts `cargo test -p agentvfs` tests (currently 308); suite growth needs a stamped re-pin commit (file-header convention).

SUT bugs found via this harness (each with fix commit + regression test): `f785819` store_dump recover-truncate raced daemon appends; `baba847` O_APPEND write emulation vs writeback flushes; `96b1e6a` nodeid switch on first mutation of a base-backed dir (guest getcwd ENOENT).
