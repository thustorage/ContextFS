# Pando — the explore-branch system record

**Pando** (formerly **AgentVFS**; code, crate, knob, and path identifiers keep the `agentvfs` spelling) is a writable, branchable, checkpointable filesystem built on content-addressed state. Its primary direction is **multi-agent collaborative version control**, with or without a sandbox. Sandbox fork and memory snapshots are optional acceleration and execution-state capabilities, not the repository model itself.

This file is the branch's concise design and evidence record. It preserves the section numbering used by older specs and scripts. Per-phase designs remain in `docs/superpowers/specs/`, gate and spike evidence in `scripts/` and `out/`, and benchmark details in `benchmarks/agent-state/`. The original detailed history is available in git history; this record no longer duplicates every incident, knob, and matrix generation.

- Branch: `explore`, through p154 (2026-11-25).
- Active implementation: **Rust only** (`src/agentvfs/` plus the Rust vendored/VMM integration it requires). The C++ tree (`src/cas/`) is a legacy implementation used only for historical, format, and semantic reference; it receives no new collaboration features and is not the future host product path.
- Recorded validation at p130: 750 `agentvfs` tests, workspace clippy clean, gate9d 43/43, and the gate14 fs-arm certification column 48/48. At p131: 763 `agentvfs` tests, `nydus-api` 129 tests, `nydusd` tests, workspace clippy, and the 13 checkpoint-fence cells pass. At p132: 785 `agentvfs` tests and workspace clippy pass; the two block merge cells also pass 20 repeated runs. At p133: 796 `agentvfs` tests, `nydus-api` 129 tests, `nydusd` tests, and workspace clippy pass. At p134: 801 `agentvfs` tests, `nydus-api` 129 tests, `nydusd` tests, workspace clippy, and gate30 10/10 checks pass. At p135: 807 `agentvfs` tests, workspace clippy, and gate30 12/12 checks pass. At p136: 810 `agentvfs` tests, workspace clippy, and gate30 14/14 checks pass. At p137: 880 `agentvfs` tests, workspace clippy, gate30 16/16, gate31 process 3/3 (including the real fusedev smoke), and gate31 mixed 28/28 pass. At p138: 908 `agentvfs` tests, workspace clippy, and gate32 5/5 pass, including durable crash/restart recovery and the real-process three-source fan-in/conflict/remote-prune cell. At p139: 924 `agentvfs` tests, 34 Python SDK/dogfood tests, and gate33 4/4 pass, including concurrent watch wakeups, AVC1/AVC2 roundtrips, and the three-agent kill -9/recovery workflow. At p140: 924 `agentvfs` tests, 34 Python SDK/dogfood tests, 3 Pi harness integration tests, and gate34 3/3 pass, including real extension `/tree` restore/undo, nonempty-root safety, watch, fan-in, and authority restart. At p141: 933 `agentvfs` tests, 34 Python SDK/dogfood tests, workspace clippy, gate34 3/3, and gate35 27/27 pass, including exact-commit merge-back in one running Firecracker/KVM guest, dirty/stale and writable-DAX/deferred-scratch refusal, read-only fd and process continuity, NotifySink apply-ack, retry, restart, and GC. The mixed cell uses two real Firecracker/KVM cold starts and proves host→sandbox→integration→fresh-sandbox ancestry and content. gate9d was attempted at p131 but its D2 eager-restore step failed identically with the pre-P131 release control, so no new gate9d pass is claimed for that phase. These entries distinguish the current checks from the historical p130 VM-gate records. At p142: 939 `agentvfs` tests, workspace clippy, gate33 5/5, and 36 Python SDK/dogfood tests pass, including the direct-HTTP two-authority process cell and two-sidecar network dogfood. The Gate 8 P142-only Dragonfly cell passes 2/2: on a 12,586,712 B artifact, the thin cross-peer arm records 4,194,305 B of origin body traffic and 8,392,408 B of `REMOTE_PEER` traffic while reusing its existing base. At p143: 941 `agentvfs` tests, 37 Python SDK/dogfood tests, workspace clippy, and gate33 5/5 pass, including clean/conflicted target-head replan, exact-compatible resolution reuse, changed-conflict re-resolution, source pinning, expected-old CAS, kill -9/restart, and GC. At p144: 950 `agentvfs` tests, 40 Python SDK/dogfood tests, workspace clippy, and gate33 5/5 pass, including subtree pruning, small-sequence Myers verification, text/chunk fallbacks, AVC3 roundtrips and bidirectional v3/v4 artifact fetch, binary operation merging, restart, and GC. At p145: all 959 `agentvfs` tests pass with `--test-threads=1`, 50 Python SDK/dogfood tests and four Pi tests pass (three existing cells plus one faux-provider AgentSession), workspace clippy is clean, gate36 passes 5/5, and gate34 passes 3/3, including custom blob/tree resolutions, resolution-preserving continue, authority/coordinator kill -9 recovery, fresh post-GC materialization, and ten repeated coordinator dogfoods. A later default full-suite run also passes all 959 tests; the earlier failures remain concurrency/flake watch items recorded in §13 rather than claimed root-cause fixes. At p146: 973 `agentvfs` tests, 56 Python SDK/dogfood tests, four Pi tests, workspace clippy, gate37 4/4, and gate34 3/3 pass, including lazy page loading, first/second commit cache oracles, low-lock harvest, host/staging failure paths, control-plane quotas, 100-workspace clean+conflicted fan-in, and six repeated scale cells. On the recorded host, the 100-workspace create total falls from roughly 2.03 s to 0.40 s, cold attach from roughly 2.03 s to 21 ms, and watch/reset from roughly 2.07 s to 0.99 s; these are local A/B measurements, not universal latency claims. At p147: 975 `agentvfs` tests, 56 Python SDK/dogfood tests, four Pi tests, workspace clippy, gate37 4/4, gate34 3/3, gate31 mixed 28/28, and gate38 2/2 pass. Gate38 runs 2/4/8 real concurrent Firecracker/KVM guests with independent stores, two conflicted sources, guest and authority SIGKILL recovery, continued fan-in, host-side DAG verification, and fresh-guest content verification; cache oracles use cap-one/two and the authority runs with cap-two. The 8-guest phase takes about 2.43 s and its 50 ms sampled aggregate process-RSS peak is about 1.526 GB (1.42 GiB); these are local measurements, not a hard memory bound or a 100-sandbox claim. At p148: all 975 `agentvfs` tests, 50 Python SDK/dogfood tests, the converter/trace-merge regressions, and the Gate39 adapter/real-authority tests pass. Gate39 passes 4/4: one `clean` DeepSeek/Pi SWE-bench episode replays 401/401 executable steps with 12/12 generation/replay tool-error classes matching, fresh-materialization verification over 10,230 paths, 11 tool-boundary commits producing 9 distinct heads, exact session/turn/tool provenance, and no live model call. Its real-edit derived A/B/C fan-in produces two automatic integrations and one conflict, then preserves exact content/ancestry through authority SIGKILL recovery, resolution-preserving continue, GC, and a second restart. The full-corpus census covers 183 clean episodes but only one representative episode has completed the end-to-end host replay/collaboration path; no full-corpus or mixed-sandbox real-workload claim is made. At p149: Gate40 passes 5/5, including all adapter tests, a four-episode host matrix, folding analysis, and the real-effect mixed cell. The matrix executes 1,771/1,771 steps with 123/123 generation/replay tool-error classes matching, 113 commits producing 66 distinct heads, and 31,856 paths verified through fresh materialization. Across 12 derived sources, 9 integrate automatically, 3 require conflict resolution, and Matplotlib instead proves a zero-resolver automatic merge. The mixed cell runs three Firecracker/virtio-fs guests on real A/B/C effects, verifies one conflict and nine final files in a fresh guest, and survives guest/authority recovery and GC. The default p147 2/4/8-sandbox gate, all `agentvfs` tests, 50 Python SDK/dogfood tests, and workspace clippy also pass. These remain four representative host episodes plus one mixed cell, not full-corpus or natural multi-agent evidence. At p150: Gate41 passes 5/5, including 20 merge tests, the read-only operation DTO test, all adapters, the two real operation chains, folding analysis, and mixed regression. Django and Astropy execute 1,131/1,131 steps with 95/95 generation/replay tool-error classes matching, 87 commits producing 44 heads, and 16,759 fresh-materialized paths. Five real Pi edit commits persist 8 AVC3 operations with zero fallback; every operation satisfies unique pre-image replacement, non-overlapping original coordinates, exact post-image replay, and DTO persistence checks. Rust multi-commit folding also passes insertion/deletion, neutral-commit, bounded-depth, and missing/tampered/merge-link fail-closed tests. The full `agentvfs` suite passes with `--test-threads=1`; one default-parallel writer-lock case failed once and passed alone, matching the recorded concurrency/flake watch item. All 50 Python SDK/dogfood tests, workspace clippy, the default p147 2/4/8-sandbox gate, and the real-effect mixed cell pass. Real independent op-bearing merge improvement remains unmeasured. At p151: Gate42 passes 3/3, including Rust merge/authority tests, all adapters, and the fixed independent-operation matrix. Two supported real cases, scikit-learn-11310 and sympy-21847, independently publish exact pivot chains and alternative edits with identical final trees for folded and direct-only histories. In both cases folding and direct-only produce `both_modified` conflicts: folding changes no outcome, direct-only requires one resolver per case, and no improvement is claimed. The full default-parallel and sequential `agentvfs` suites, 50 Python SDK/dogfood tests, clippy, and `git diff --check` also pass. This was negative evidence about folding's value on these independent real alternatives, but did not isolate the implementation cause. P152 fixes an overly broad insertion-conflict predicate, but its shared-pivot interpretation was wrong: Gate42 republished pivots with different timestamps, so the merge-base remained the original base and no shared-prefix folding conclusion can be drawn. At p152: Gate42 passes 3/3 over six fixed episodes, with four supported and two retained unsupported cases. Django-16667 is ready in both arms; the other three supported cases conflict in both arms despite an independent ready oracle. All four supported pairs were oracle-ready under that original-base final-state oracle, but this does not establish shared-pivot semantics or a folding requirement; Gate43 supersedes the experiment. Full default-parallel and sequential 981-test Rust suites, 50 Python SDK/dogfood tests, clippy, and Gate41 5/5 pass, including the real mixed regression. One default-parallel writer.lock flake was followed by successful isolated and complete reruns; it remains a watch item rather than a claimed fix. At p153: Gate43 passes 3/3 after correcting the shared-pivot topology and final-state oracle. Four supported real cases all merge automatically in both operation and snapshot arms with exact content/ancestry and zero resolver interventions; two unsupported cases remain visible. Shared merge-bases and final-tree equality hold in all four, operation metadata changes no outcome, and Django-16667 succeeds through final-state fallback despite an operation-oracle conflict. Gate42 and the proposed log-preserving normalization milestone are explicitly superseded. At p154: all 989 `agentvfs` tests and workspace clippy pass. Gate44 passes 2/2 with 57 Python SDK/real-sidecar tests and focused Rust merge/rebase/authority coverage. Gate43's four supported real cases still merge automatically in both arms, and Gate41 passes 5/5 including the real three-guest mixed regression. Strict recursive JSON object merging, file-kind conflict metadata, binary selection/regeneration, agent merge/report/rebase decisions, verification-failure safety, and durable linear rebase are implemented. Rebase preserves old history through final expected-old CAS and restart/GC, clears stale edit operations, and rejects runtime snapshots and merge-commit chains. No generic binary semantic merge, LLM resolution-quality, merge-commit rebase, or implicit shared-history rewrite is claimed. Gate45 will validate these capabilities on broader real workloads.
- **Current product gap and next priority:** Gate43 establishes correct shared-pivot final-state evaluation, and p154 adds layered deterministic merge, conflict file kinds and resolution hints, agent merge/report/rebase decisions, and explicit durable linear rebase. JSON object merging is strict and canonicalizing; binary artifacts require selection or regeneration rather than generic semantic merging. The next step is **Gate45: real-workload merge and resolution validation** with these new capabilities, not more folding machinery. Multi-commit folding leaves the critical path unless a genuine divergent multi-commit workload demonstrates a need. Natural same-base concurrent-agent trajectories, rename-event capture, and broader structured formats remain separate gaps. TLS and per-branch ACLs remain deferred until an untrusted deployment requires them. Larger real-sandbox fanout, eager/aggregate hard RSS bounds, larger-fanout/real-network performance, and less restrictive live-writer handoff remain open; the transparent host POSIX adapter remains optional follow-up work. The recommended implementation priorities are in §17.

## 1. Decision

Pando is the **writable, branchable layer** over immutable base state. File content, directory trees, metadata, and optional runtime state are content-addressed records; branches and checkpoints are cheap because they reuse those records rather than copying a rootfs.

The standing implementation decisions are:

1. **Writable layer, not another read-only image format.** The Rust path replaces nydusd's writable `PassthroughFs` slot and implements `fuse_backend_rs::api::filesystem::FileSystem` directly over `RafsSuper`.
2. **One daemon per sandbox.** The vendored nydusd API socket is the control channel; virtio-fs is the default fs arm. The block arm was evaluated and retired as an exploration direction, while its code and gates remain for regression.
3. **Single-file CAS.** A pack store uses append-only data and metadata files. Checkpoint, rollback, and branch creation publish head records; payload data is durable before metadata.
4. **File granularity.** File-level restore, diff, branching, and merge are the differentiators. Block-only COW is not the repository abstraction.
5. **Runtime state is optional and linked.** Firecracker/QEMU snapshots can pair RAM and device state with an exact filesystem root. A filesystem-only agent must not need a VMM or a memory snapshot.
6. **Distribution is git-shaped, not a distributed multi-writer filesystem.** Immutable objects replicate freely; mutable refs require explicit, atomic updates.
7. **Vendor with provenance.** Nydus and the required rust-vmm changes live under `src/vendor/`; the Firecracker fork is pinned under `thirdparty/firecracker`.
8. **Rust is the sole implementation target; collaboration is the next layer.** All new design and implementation work lands in Rust. C++ remains legacy reference material only. CAS, refs, fork, and rollback are necessary primitives, but they do not by themselves provide commit DAGs, merges, conflict resolution, or safe concurrent ref updates.
9. **Sandboxed and non-sandboxed agents are both first-class participants.** Existing virtio-fs/nydusd/DAX/notify/memsnap capabilities remain central to sandbox workspaces. A Rust host workspace surface will serve agents without sandboxes. Neither group should be forced into the other's runtime, and mixed collaboration is a required end state.

## 2. Architecture (as it stands)

```text
                         Active Rust foundation
  WorkingTree COW · tree delta · BLAKE3 blob/tree/attrs/chunk objects
  append-only PackStore · crash-safe refs · compression · indexes · GC/pins
  incremental Merkle commit · optional paired CAS memory/device snapshots
                                   │
                    shared Rust Repository semantics
                       (the §17 target, not yet complete)
                 ┌─────────────────┴─────────────────┐
                 ▼                                   ▼
      Sandbox Workspace                       Host Workspace
      (existing, first-class)                 (required Rust surface)
      guest agents                            host agents
        │ virtio-fs / FUSE                      │ Repository API and/or Rust FS adapter
        ▼                                       ▼
      vendored nydusd + AgentVfs               Rust workspace implementation
        ├─ RafsSuper lazy base                   (no C++ dependency, no VMM required)
        ├─ one mounted branch per backend
        ├─ layered fork-child stores
        └─ optional DAX/notify/memsnap/UFFD
```

The existing virtio-fs/nydusd path is not a legacy fallback: it is a first-class workspace environment for the collaboration work. The non-sandbox path will likewise be Rust, through a Repository API and, where ordinary POSIX access is required, a Rust host filesystem adapter. The legacy C++ implementation contains earlier commit and merge prototypes that may inform Rust design and format compatibility, but it is not a deployment target and receives no new features.

Resolution is WorkingTree delta (including tombstones) → WorkingTree base → immutable base. Base reads are lazy; writes copy up into the overlay and land in CAS. The Rust sandbox path currently switches one mounted branch explicitly or creates independent fork children with layered stores. The target Repository layer coordinates those branches and stores across sandbox, host, and mixed deployments.

### Storage and durability

- **Tier 1 — Visible:** writes update staged state and the working view.
- **Tier 2 — Durable bytes:** guest `fsync` persists pack data, but does not create a version. `AGENTVFS_DEFER_FSYNC_MS=50` is the recorded default, allowing a bounded durability window.
- **Tier 3 — Committed:** checkpoint serializes a locked tree snapshot and atomically publishes a versioned commit ref naming that tree and its parents. External image/root interfaces retain tree-hash semantics; legacy bare-tree refs migrate to canonical commit identities before new ancestry or merge publication.

Pack records are length-prefixed and checksummed. Recovery keeps the last complete data-before-metadata prefix and truncates torn tails. Large files use deduplicated chunks and manifests. Compressed stores are the default for new stores; indexes and metadata compaction bound reopen and append costs. GC must retain every live ref and every object reachable from pins and paired memory anchors.

### Runtime pairing

When runtime capture is enabled, quiescence binds RAM/device state and the filesystem to one instant. Live capture hashes and deduplicates in the pause window, then lands store mutation after resume; lineage advances only after LANDED. Sparse parent-linked memory manifests are bounded by periodic dense flattening and fail closed on missing parents, cycles, or excessive depth.

This pairing is a strength to preserve for sandbox workspaces. It is not a requirement for host-only commits, and runtime memory is not a candidate for three-way merge.

## 3. Research question and value claim

The original systems question was whether a running sandbox could fork in milliseconds and near-zero bytes by combining a writable CAS filesystem with content-addressed memory snapshots. The gates answered that question affirmatively within the recorded workloads: checkpoint, rollback, and fork scale with divergence rather than rootfs size, and lazy restore reduces resume cost and physical storage.

The current product question is broader:

> Can one Rust repository substrate give multiple agents Git-like isolated workspaces, inspectable history, atomic publication, merge/conflict workflows, and cross-store synchronization, whether each agent runs inside a sandbox, directly on a host, or in a mixed deployment?

The present answer is **partially**. Rust already provides the optimized storage and sandbox machinery, including the technologies needed to support collaboration inside sandboxes. The missing work is the shared Repository semantics and a Rust host workspace surface. Section 17 defines that work without migrating agents away from sandboxes or building new features on the legacy C++ implementation.

## 4. Verified platform facts

- RAFS provides immutable, lazily fetched base content; nydusd supplies transport and blob access. Pando owns mutable state.
- virtio-fs supports the required FUSE path but not a stock host-initiated notification queue. The explore branch therefore carries a negotiated vendor notify channel, with TTL invalidation as the correctness backstop.
- Firecracker required a host-side virtio-fs frontend and snapshot/dirty-log changes in the pinned fork. QEMU support remains as a regression path.
- Guest dirty-page accounting must include both KVM and the vhost-user backend `LOG_SHMFD` region; otherwise dirty-restricted memory snapshots are not restore-sound.
- Rollback under live guests requires explicit cache and open-handle semantics. The current fs arm uses drained in-place rollback by default; restore remains available for comparison and recovery.

The detailed platform evidence and negative results are in the phase specs under `docs/superpowers/specs/`.

## 5. Vendoring policy

Build inputs are the vendored copies in `src/vendor/nydus/` and `src/vendor/rust-vmm/`, with SPDX headers and local changes marked. `src/vendor/nydus/README.md` records provenance and synchronization checks. `thirdparty/nydus` is reference-only. The Firecracker fork is a pinned gitlink, not an implicit dependency on an arbitrary upstream checkout.

## 6. Research sequence

This section keeps only outcomes that change the current design or explain a standing constraint. Full incident narratives, rejected optimizations, and per-run measurements remain in the referenced specs and `out/` trees.

### 6.1 Foundation (p0–p12)

Established the Rust/C++ root-hash conformance oracle, format v2 metadata, pack crash recovery, the nydusd backend, checkpoint/rollback/branch control verbs, chunked writes, sandbox fork, CAS-shaped RAM snapshots, cross-host fetch/serve, and lazy runtime restore. Speculative chess demonstrated fork–explore–select, but also exposed the absence of cross-store merge: winner changes were applied as files rather than merged as versions.

### 6.2 The fs-arm residual campaign (p13–p23)

Added DAX, rename-stable identity, request attribution, deferred durability, chunked/ranged ingestion, and compression. The main negative result was that daemon micro-optimization alone could not remove first-touch FUSE transport cost. DAX's durable value is store elision and cache sharing; later work addressed writable-DAX coherence and exact dirty tracking.

### 6.3 The block arm (p24–p38)

Evaluated a virtio-blk overlay-root arm with CAS as the source of truth. It delivered lower first-touch overhead and correct freeze-point harvesting, derived image rebuilding, file-granular restore, and in-place rollback. It was later retired as an exploration direction; it is not the collaborative version-control foundation.

### 6.4 Rollback correctness under live guests (p39–p44)

Identified stale-write and kept-open-fd resurrection classes. The block arm gained stop-first draining and replacement apply; the fs arm initially retained witnesses and warnings. This work established that cache invalidation alone is not a sufficient live-rollback contract.

### 6.5 The capture arc (p45–p63)

Moved to release binaries, live state-only capture, pre-fault protection against stale inherited pages, and post-resume landing. The block-arm async harvest and image-builder storms were root-caused. The same capture/land discipline remains relevant when runtime state is linked to a commit.

### 6.6 Checkpoint latency and store scaling (p64–p71)

Added the unioned dirty-page contract, two-tier indexes, metadata compaction, cross-process memory append epochs, and deferred memory landing. These changes made checkpoint cost proportional to current divergence and kept concurrent memory writers from exposing stale prefixes.

### 6.7 fs-arm request-path levers (p72–p78)

Added negative-dentry caching, no-opendir, compound read-only opens, vring polling, no-writeback, and the deferred-fsync/attrs-memo defaults. Several cache and open-lifecycle ideas were rejected on measurement. The important collaboration constraint is that visibility and durability are separate: a write can be visible or durable without belonging to a commit.

### 6.8 Consolidation and the DAX default (p79–p107)

Closed staged-size, DAX-coherence, layout, and reclaim-wedge defects; added the shared content-addressed DAX cache. The final posture uses DAX selectively on eligible base files, with normal FUSE fallback for writable or unmappable content.

### 6.10 Post-record optimization arc (p108–p137)

- **p108–p115:** parallel memory landing, earlier land triggers, branch deletion with ref tombstones, GC roots/pins/memory anchors, and incremental Merkle commit.
- **p116–p121:** threaded and family-shared memory serving, compression by default, and the virtio-fs notify/ATTR_UPDATE channel with conditional TTLs.
- **p122–p128:** drained fs-arm in-place rollback, live-view visibility fixes, coarse-then-lazy invalidation, and guest readdir-cache correctness.
- **p129–p130:** sparse rollback/commit deltas, parent-linked sparse memory manifests, reuse overlays, and negotiated release-less read-only DAX opens. Optional children indexes, family hints, and sibling echo remained off when their end-to-end results did not justify them.
- **p131 — Rust Commit DAG + atomic refs:** added versioned commits with parents, Agent/task metadata, and optional state/runtime links; expected-old CAS publication; canonical deterministic legacy-tree migration that reuses existing tree commits; exact commit reset; v5 state blobs carrying both commit and tree identities; and commit-aware GC/store inspection. External `root`, block images, and memsnap anchors retain tree-hash semantics, while status/checkpoint responses also expose `commit`. Same-tree checkpoints reuse the current commit rather than growing empty history.
- **p132 — Rust three-way merge + conflict lifecycle:** added deterministic multi-parent merge-base, fast-forward/up-to-date handling, semantic metadata comparison, structural conflicts, durable `mplan` objects with restart support, resolution/abort, two-parent merge commits, and expected-old CAS publication. Prepared commit ids are persisted before publication for idempotent post-crash retry; mounted-target capture isolation preserves other branches. Active plans pin their histories, prepared commits, and custom resolution closures in GC. Structural replacement handles descendants explicitly, custom Tree resolutions materialize the complete subtree, and final merge trees receive any missing inode identities. Internal directory mtimes are excluded from conflict detection while hardlink group identity is preserved.
- **p133 — Cross-store closure transfer + sandbox merge:** added canonical streaming export/import and direct commit fetch with source-keyed manifest identities, complete destination verification, per-tag input limits, and expected-old remote-tracking ref CAS. Transfer pins cover every source/destination layer without introducing nonresident stale roots; layered destinations own the complete fetched closure rather than deduplicating it back into a parent whose GC could reclaim it. Two sandbox children and an advancing parent now form real two-parent merge commits, surviving GC and an independent parent-store restart. Runtime-memory-linked commits are explicitly rejected because MemStore migration is a separate protocol; no runtime link is silently discarded.
- **p134 — Repository API + deployment release gate:** extracted commit publication, legacy migration, and the complete merge lifecycle into the RAFS-free Rust `Repository`; `AgentVfs` now delegates store semantics and retains only mounted-view force-land, swap, and notification duties. `commit_working_tree` rejects stale views after merge/reset, uses the sampled head as the final CAS expected-old, and refreshes the view after successful publication, preventing unsynchronized or racing host workspaces from silently reverting merged content. Added host-only, sandbox-only, and mixed parity tests with conflict/abort, publication races, deterministic merge ordering, reset, GC, and restart. The new `gate30-repository-semantics.sh` runs the full Rust suite plus nine semantic cells and is wired into Rust CI; no VMM is required for this collaboration gate.
- **p135 — Workspace identity + inspection:** added independent Workspace create/attach/refresh with per-workspace branches, discard-delta refresh with stale-view retry, and provenance without changing AVC1 (`agent_id`/`task_id`, turn in `session_id`, tool call in label). Added zero-write dirty/live/committed diff, deterministic DAG log/show (timestamp descending, hash ascending), and legacy tree-ref inspection without minting objects. Workspace GC preserves the pending-set refusal instead of draining uncommitted objects. Gate30 now includes explicit Workspace and AgentVfs inspection cells.
- **p136 — Revert + reflog-equivalent retention:** separated reset (move an existing ref) from revert (publish an older tree with the current head as parent). Reset, branch deletion, fetch overwrite, and restore-state now install durable `history/<branch-hash>/<old-head>` retention refs before mutation; ordinary commit/merge/revert do not create redundant roots because their parent/tree links already retain the old state. Added explicit per-head and per-branch forget APIs, restart/GC coverage, forward revert DAGs, same-tree no-op behavior, and mounted block capture force-land plus invalidation tests.
- **p137 — Real two-agent collaboration vertical slice:** added nonblocking `writer.lock` exclusion before any pack recovery/truncation, with the lock carried across compaction and released on writer drop; `AgentVfs::drop` now also stops the deferred flusher so it cannot retain that lock. Repository workspace registration refuses GC whenever any live workspace has an uncommitted delta, even after drain/fsync; workspace detach releases the registration. `Workspace::write_blob` now serializes against GC and creates missing directory ancestors without permitting unreachable file-with-children shapes. Added path-scoped restore with source pins and conservative retention pruning that deletes only provably reachable retention refs.
- **p137 — Authority + explicit host workspace:** added the RAFS-free `agentvfs-repo` resident single-writer authority and thin CLI over bounded Unix-socket line JSON. It exposes workspace create/attach/detach/refresh, commit/provenance, status/diff/log/show, restore, read-only fetch, merge plan/resolve/abort/commit, reset/revert, checkpoint, retention prune, and GC. `HostWorkspace` materializes ordinary directories and explicitly harvests edits without `fold_into_base`; it preserves mode/ownership/xattrs/mtime and hardlink identity, rejects unsafe paths and unsupported special files, and writes metadata atomically. Host directories are never implicitly refreshed after another workspace advances their branch: unharvested edits survive, stale attach is refresh-only until the client adopts a head, and refresh/revert/detach have separate discard semantics. Restore is previewed before touching the real overlay.
- **p137 — Process + real mixed evidence:** `gate31-repository-process.sh` drives the sidecar from independent CLI processes through disjoint merges, cross-process conflict resolution, a one-winner merge race, dirty-GC refusal, kill -9/restart, and stale-directory recovery; its fusedev cell also passes real `/dev/fuse` writes/checkpoints/restart. `gate31-mixed-sandbox.sh` fetches a host history into an independent child store, writes and checkpoints from a real virtio-fs/Firecracker guest, advances the host parent, creates a real two-parent merge, and cold-starts a second VM from that merge. Every store has one live writer; no runtime snapshot is transferred or merged. The mixed gate deliberately does not claim conflict resolution, live merge-back into a running guest, scale, or performance coverage.
- **p138 — Durable fan-in + remote-ref lifecycle:** added deterministic sequential fan-in over the existing pairwise merge engine. Each operation snapshots every source commit, persists a `fplan` report behind an operation-id pointer, and records integrated/conflicted/failed steps independently. Stop and Continue conflict policies, bounded stale-plan replanning, post-publication report recovery, abort/forget, and report-driven GC roots are covered. Continue never pretends that an older conflict plan can publish over a later target head: the ordinary merge CAS reports `would_block` until the client replans. Reports and source closures survive source ref deletion, restart, and GC until explicit cleanup.
- **p138 — Authority + gate32:** added `fan-in`, status/list/abort/forget, `remote-list`, expected-old `remote-prune`, and `remote-forget` to the authority and CLI. Remote prune retains the old head, rejects live-workspace refs, and uses compare-and-delete on both store backends; remote forget provides the explicit retention cleanup needed after prune. Fetch expected-old conflicts now report `would_block` and are checked before closure copying as well as at publication. Fan-in/report/merge-plan mutations serialize with GC through the Repository control lock and remain single-authority operations, not a multi-writer report protocol. Pack ref publication and compaction use a separate `ref_mutation` lock for linearizable in-memory heads and metadata, while the append lock is released before head updates. New-operation host harvest is separated from existing-operation recovery, so an idempotent retry does not force a stale host directory to discard edits. `gate32-fan-in.sh` runs the full Rust suite plus storage, semantics, authority wire/negative paths, and real-process cells: three sources (clean/conflict/clean), partial success, bounded Blocked recovery, missing-plan and preserved-resolution recovery, explicit host refresh, remote lifecycle, kill -9/restart, stale-conflict refusal, and GC. It makes no watch, SDK, network, scale, performance, or running-guest merge-back claim.
- **p139 — Resumable head watch:** added `watch(workspace, known_head, timeout_ms)` to the authority and CLI. The long-poll checks the current branch head, waits with the registry lock released, and wakes on ref-mutating requests or shutdown. It returns the current head and a changed flag; intermediate changes may coalesce, so clients reconnect and resynchronize from the returned head rather than relying on an in-memory queue. Notifications also fire when an operation fails after its ref mutation, preventing lost wakeups. Watch tests prove commit/reset/shutdown wakeups and concurrent client progress.
- **p139 — Structured provenance + Python SDK:** added optional `turn_id`/`tool_call_id` through AVC2 while preserving AVC1 bytes and hashes when the fields are absent. New readers promote clean p135 `session_id`/`turn=… tool_call=…` evidence without guessing; old readers reject AVC2 loudly. `ping` now advertises capabilities for fan-in, remote lifecycle, watch, and structured metadata. The stdlib-only `sdk/python` client implements capability checks, workspace/turn/commit, fan-in/status, watch, merge conflict handling, and remote lifecycle. Its dogfood uses three independent SDK agent processes plus a coordinator: parked watches, A/C clean and B conflicted fan-in, kill -9/restart, stale-plan refusal, fresh-plan resolution, full DAG/content checks, and cleanup/GC.
- **p140 — Existing Pi harness migration:** moved the existing Pi extension to a selectable `agentvfs-repo` backend while preserving the legacy FUSE/`agentvfs-ctl` fallback. The new backend maps snapshot checkpoint to `commit`, rollback to `reset`, and adds watch/fan-in commands. It bootstraps nonempty project directories by atomically writing only `.agentvfs/workspace.json` and then attaching, so existing files are harvested rather than overwritten. New agent workspaces use the authority-native `workspace-create` when the directory starts empty, so base materialization and metadata publication are one operation and cannot leave a false mirror after a refresh failure. Nonempty roots are attached only when their head is unborn or metadata already exists; unrelated content is never silently replaced. Workspace IDs and backend tags are explicit to prevent applying a legacy hash to the new store. Reset errors include the actual post-attempt head because reset moves the ref before materialization. Workspace slots are revalidated after authority restart, and unrelated nonempty roots are rejected instead of replacing existing history. Real extension tests cover `/tree` restore and undo, nonempty-directory preservation, watch, fan-in, and kill -9/restart.
- **p141 — Running-guest live merge-back:** added `POST /api/v2/agentvfs/merge-back` to the fs-arm daemon. The request names an exact integration commit, expected-old child commit, read-only source store/parents, and a `remotes/...` tracking ref. The daemon remains the child store's only writer, transfers and verifies the exact closure, requires expected-old to be an ancestor of the target, advances an existing tracking ref only along known ancestry, and publishes the mounted branch with CAS after the tree rebuild. It does not recompute a different merge or copy winner files. Dirty live state, stale heads, writable FUSE handles, writable DAX mappings, and dirty/deferred-truncate scratches fail with `would_block`; read-only handles and ordinary guest processes continue across the swap. Clean comparison and rebuild share one WorkingTree write lock, DAX grant/removal and scratch mutations are serialized, and a retry accepts a tree already applied before ref publication. `gate35-live-merge-back.sh` proves 27 checks in one real Firecracker/KVM VM: dirty refusal preserves content until an explicit operator reset, the same VMM and guest process survive, a pre-merge read-only fd reads the merged tree, exact two-parent ancestry and idempotent retry hold, a later C3 rejects the old request, and process restart plus GC retain the complete history. Guest visibility may use the TTL backstop; separate Rust integration tests prove merge-back's NotifySink invalidation/apply-ack and the writable-DAX/deferred-scratch refusal matrix. This is a clean-boundary operation, not transparent live-writer coherence, RAM merging, runtime transfer, or a network protocol.

- **p142 — Network artifacts + repository remote vertical slice:** added deterministic `AVPA0001` commit artifacts with a root, bounded object index, record offsets, index hash, and total length while preserving the existing `AVCL0001` object encoding. Direct HTTP and dfdaemon-proxy transfers share one `RangeSource` importer: it reads the index, skips local objects, coalesces missing runs, validates every fetched object and the complete destination closure, fsyncs, and only then CAS-publishes the ref. Retry resumes at object/run granularity; push additionally requires fast-forward ancestry and rejects reserved retention/tracking targets. `agentvfs-repo serve --listen` exposes authenticated mutable-ref and push endpoints separately from immutable artifact GET/HEAD; uploads stream to bounded temporary files and become visible atomically. `clone`/`fetch-remote`, exact-commit idempotent `push`, and `pull` (fetch + the existing merge-plan/resolve/commit lifecycle) are available through the CLI and Python SDK, with network I/O outside the authority registry lock. The real-process P142 cell proves two independent authorities, authentication refusal, clone, bidirectional commits, push retry, non-fast-forward rejection, clean and conflicted pull, restart, and GC; the SDK dogfood proves the same client surface from two real sidecars. Direct HTTP and a two-peer Dragonfly fabric are certified; the thin cross-peer arm moves 8,392,408 B from peers against 4,194,305 B from origin on a 12,586,712 B artifact. TLS, per-branch authorization, mid-range resume, larger fan-out, and performance are not claimed.
- **p143 — Target-head replan with resolution reuse:** added `merge_replan` through Repository, Workspace, AgentVfs, the authority/CLI (`merge-replan`), and Python SDK (`merge-replan-v1` capability). Replanning pins the old plan's exact `theirs` commit, reads the target's current head, recomputes merge base/kind/tree/conflicts, and carries a resolution only when path, conflict kind, and all base/ours/theirs Entries are identical. A changed conflict becomes unresolved again; when all carried resolutions complete the new plan, the ordinary resolution pass reconstructs and validates its tree. The old plan remains durable and abortable, repeated replan at an unchanged head is idempotent, and publication still goes through the existing expected-old CAS. Tests cover clean race recovery, partial resolution reuse, changed-conflict re-resolution, a moving source ref, prepared-commit recovery, kill -9/restart, and GC; the three-agent SDK dogfood now replans after restart without re-resolving B's unchanged conflict. Text three-way merge, rename detection, structured merge policies, and automatic replan policy orchestration remain separate work.
- **p144 — Layered merge + verified atomic edits:** directory decisions now recurse only through changed trees; unchanged subtree decisions skip descendants, while final WorkingTree materialization still expands selected subtree leaves for serializer/custom-resolution compatibility. Text blobs up to 4 MiB use common-prefix/suffix trimming and a 256-step Myers trace (8 MiB output cap), with exact metadata three-way selection; overlapping edits, non-UTF-8/NUL input, missing content, and budget overflow fall back to conflicts. On v4 stores, equal-length chunked blobs merge disjoint per-chunk changes by reusing existing chunk hashes; same-chunk edits, legacy identities, and length changes fall back. Optional AVC3 commits carry 1–64 inline raw-path byte-range replacements (256 KiB each, 512 KiB total), preserving AVC1/AVC2 bytes when absent. Operation merging requires direct single-parent commits and exact per-path replay to each side before merging non-overlapping ranges, so tampered logs are never trusted. The SDK `Turn.replace_bytes` records original-file coordinates while adjusting current disk offsets, gated by `edit-ops-v1`. Tests include 961 small-sequence diff reconstructions, structural/custom-tree regressions, real v4 chunk reuse, tampered/overlapping log refusal, and a NUL-containing two-agent SDK merge across kill -9/restart and GC. AVC3 edit operations also survive v3→v4 and v4→v3 artifact fetch plus GC without extra closure objects. Fixed chunks are not CDC, operation logs do not yet fold multi-commit chains, and no rename/AST/CRDT support or performance improvement is claimed without a dedicated matrix.
- **p145 — Custom resolutions + resumable collaboration loop:** added `merge-resolve --resolution workspace --workspace <host-slot>` through authority, CLI, and Python SDK (`merge-resolve-entry-v1`). The authority harvests the conflict path from an explicit host workspace; blobs/symlinks use the harvested Entry, while Trees are re-rooted and fully re-serialized because overlay directory hashes may be stale or zero. Custom Entries continue through the existing validation, GC roots, restart, and exact-input replan rules. Added read-only `merge-status` and explicit `fan-in-continue`: ordinary terminal fan-in retry remains replay-only, while continue adopts ready plans, replans stale resolutions, records the replacement in the report before aborting the old plan, and closes Integrated steps through the existing prepared-commit/CAS recovery path. Changed conflicts become unresolved again, Blocked retains resolved plans, and Failed remains a terminal step. The stdlib-only `IntegrationCoordinator` composes explicit members, resumable watch, resolution workspaces, conflict callbacks, and bounded continue without a private database. Gate36 covers custom file/subtree/empty-tree resolution, dirty-workspace GC refusal, host stale/dirty continue refusal, multi-step/multi-round changed-conflict coordination, retry exhaustion, three real SDK agent processes, authority kill -9, a separate resolver coordinator killed after its resolution becomes durable, exact custom content/DAG/provenance, idempotent replay, GC, and restart. A faux-provider Pi AgentSession cell exercises real extension turn-end commits for three agents and a resolver without external model APIs. A crash between replacement-report publication and old-plan abort can leave an old plan pointer for explicit manual cleanup; no multi-writer report protocol, persistent event queue, external LLM call, scale, or performance claim is made.
- **p146 — Lazy cold workspaces, low-lock harvest, and scale governance:** `workspace_create`/`workspace_attach`/`workspace_refresh` now install a lazy CAS base through `StorePageSource`. Lookup and direct-children reads load one tree page per uncached level, negative lookups stop at the parent, and full iteration/serialize/restore materialize atomically without discarding pending delta. The first lazy commit always takes the full fallback with reuse disabled; only a complete post-serialize cache enables the next incremental commit. `poll(2)` replaces the accept loop's fixed 20 ms sleep, removing a fixed protocol-latency floor that otherwise hid lazy gains. Host harvest splits into `HarvestSnapshot` (short control hold) → owned `DirScan` (registry/control released, per-file reads) → apply (short revalidation hold). Base/delta fingerprints, branch/current state, dev/inode/mode/size/mtime, and blob/attrs existence are checked before applying; stale host edits, workspace mutations, ref advances, and reclaimed staging fail with retryable `would_block` rather than incomplete publication. New `ResourceLimits` provide workspace-slot, concurrent-watch, fan-in-source, and per-workspace dirty-entry/content-byte backpressure. Defaults are unlimited for slots/dirty limits, 256 watchers, and 128 fan-in sources; zero means unlimited (advertised as JSON `null` by `ping`), and existing reports may always continue. Dirty limits are checked on a cloned overlay before harvest apply, so a rejected Status/Diff/Commit leaves the live delta unchanged. These are control-plane limits, not RSS limits or tenant security. Gate37 runs 10/32/100 workspaces with clean+conflicted fan-in, watch/restart/GC, changed-conflict re-resolution, and all four quota classes. Baseline and final A/B evidence is under `out/p146-baseline/` and `out/gate37-workspace-scale/`. No page-cache eviction, hard RSS bound, VM/sandbox scale, multi-tenant authorization, or universal performance claim is made.
- **p147 — Bounded lazy pages + real sandbox collaboration:** the lazy CAS page cache is now a per-tree, page-count-bounded LRU (default 1024 pages; `AGENTVFS_LAZY_PAGE_CACHE_PAGES`, zero means unlimited). CAS decode stays outside the cache lock, insertion and eviction are atomic, live `Arc` pages remain valid after eviction, failed loads are never cached, and cap-one/two tests prove reload and materialization correctness. This limits lazy decoded-page residency between eager materializations; it does not bound eager bases, per-page bytes, global RSS, or all workspaces together. Gate38 starts 2/4/8 independent child stores, nydusd instances, and Firecracker/KVM guests concurrently. Every guest writes a unique file, two guests conflict on one shared file, and every child publishes a real checkpoint commit. Agent 0 is killed with its VMM after a successful checkpoint and its store is recovered and GCed; the integration authority is separately killed after the conflicted fan-in report, restarted, and continued to completion through an API-only target (avoiding stale/root-owned host materialization). Host-side checks walk the complete integration-parent chain from `final_head` and verify every required source and commit; a fresh guest verifies every expected file. Short hashed `/tmp` control sockets avoid `SUN_LEN` failures while stores and logs stay in the evidence directory. The final 8-guest case finishes its concurrent sandbox phase in about 2.43 s and records a 50 ms sampled aggregate RSS peak of about 1.526 GB (1.42 GiB), with per-role breakdowns across sandbox, recovery, integration, and final verification (store preparation is excluded). Firecracker RSS includes each 512 MiB guest RAM mapping; per-process HWM maxima are also reported but are not an instantaneous aggregate. The authority runs with a two-page lazy cache, while dedicated cap-one/two oracles assert actual eviction and reload; the KVM leg itself does not independently prove cache engagement. All serial/API/commit/resource evidence is retained. No external LLM, memsnap/runtime transfer, hard RSS bound, or 100-sandbox scale claim is made.
- **p148 — Real-LLM workload collaboration vertical slice:** added optional Pi converter turn/tool provenance without changing default frozen-step output, `benchmarks/trajectory-gen/collaboration_replay.py`, focused adapter/corpus tests, and `scripts/gate39-real-workload-collaboration.sh`. The adapter checks the pinned image digest, frozen base ancestry (allowing recorded SWE-bench setup commits), executable-step completeness, and generation/replay tool-error classes. The `django__django-14404` clean episode replays 401/401 executable steps with 12 matching generation/replay error pairs, verifies 10,230 paths through a fresh materialization of the final replay commit, and produces 9 distinct heads from 11 tool-boundary commits. Real writes from `tests/admin_views/tests.py` form derived A/B versions, `verify_test.py` supplies C, and the real `sites.py` edit advances the integration parent; A and C integrate automatically, B conflicts and resolves to its real recorded version, C's later integration forces stale-plan continue, and exact content/parents/provenance survive authority SIGKILL, GC, and another restart. The 183-clean-episode census records 3,268 exec, 63,281 write, and 847 edit steps; 49 same-path full-write version sets across 12 episodes, 99 episode/path instances with multiple session effects, and 9 instances compatible with this derived A/B/C shape. Only the census is corpus-wide; end-to-end coverage is one host episode with derived topology, not natural multi-agent data, 183 replayed collaborations, live task-success evaluation, or mixed-sandbox evidence. Raw evidence is under `out/gate39-real-workload/`.
- **p149 — Representative real-workload matrix and mixed validation:** added `collaboration_matrix.py`, `collaboration_mixed.py`, `folding_evidence.py`, their focused tests, and `scripts/gate40-real-workload-matrix.sh`. Four frozen episodes (`django__django-14404`, `django__django-14855`, `astropy__astropy-14096`, and `matplotlib__matplotlib-13989`) execute 1,771/1,771 steps with 123 matching generation/replay error pairs, 113 commits producing 66 heads, and 31,856 fresh-materialized paths. Replay runs as root for traced system paths, normalizes `/testbed` ownership at quiescent checkpoints, and scopes Git `safe.directory` to that workspace through the process environment. The derived collaboration path accepts both real outcomes: three episodes resolve one conflict each, while Matplotlib integrates all three sources with zero conflicts and a final tree equal to the complete recorded B version. Across the matrix, 9 of 12 sources integrate automatically and 3 need one resolver each. Folding analysis identifies two real three-effect chains—Django's turn 18/20/24 write/write/edit chain and Astropy's turn 12/23/30 edit/edit/edit chain—plus four multi-head turns, but current commits have provenance without AVC3 operations, so no folding compatibility or improvement is claimed. The mixed cell injects the real base files and writes real A/B/C effects through three Firecracker/virtio-fs guests, then verifies final B/C/main digests in a fresh guest after conflict recovery and GC. Default p147 2/4/8-sandbox behavior also passes unchanged. Raw evidence is under `out/gate40-real-workload-final/`.
- **p150 — Precise AVC3 capture and multi-commit folding:** the replay driver saves each original Pi edit's pre-image; the adapter accepts an operation only when every old string is unique, original-coordinate ranges do not overlap, AVC3 caps hold, and exact post-image replay succeeds, then compares the persisted read-only DTO operations. Two real episodes produce 8 operations across 5 commits with zero fallback. Rust `operation_chain_changes` accepts bounded direct single-parent chains only when every changed link satisfies parent tree + operations = current tree; neutral commits are allowed, while missing/tampered operations, merge links, excessive depth, unsupported shapes, and failed replay fail closed. Multi-commit chains normalize into base-coordinate byte ranges before the existing three-way operation merge and expected-old CAS publication, without rewriting the DAG. Tests cover disjoint edits, insertion/deletion normalization, neutral commits, depth limits, and bad links. Gate41 executes 1,131 steps with 95 matching generation/replay error pairs and 16,759 fresh-materialized paths, while full sequential Rust, 50 Python SDK/dogfood tests, clippy, the default p147 2/4/8 gate, and mixed regression pass. Operation capture and unit folding do not yet demonstrate an automatic-merge improvement on independent real branches. Raw evidence is under `out/gate41-multi-commit-folding/`.
- **p151 — Folded/direct-only experiment, superseded:** `operation_merge_eval.py` found real pivots where distinct later Pi edits could apply independently, then published folded and direct-only heads with identical final trees and compared merge outcomes, resolver work, content, ancestry, restart recovery, and GC. Two supported cases produced `both_modified` conflicts under both arms. Later DAG inspection showed that each arm republished the pivot with a different timestamp and therefore a different commit hash; the actual merge-base remained the original base. Consequently this is not a shared-prefix experiment and cannot establish a folding benefit or requirement. Its recovery/content-test machinery is reusable, but its folding interpretation and baseline are superseded by Gate43. Historical raw evidence remains under `out/gate42-operation-merge-evaluation-final-r2/`.
- **p152 — Insertion-range fix and superseded conflict interpretation:** two zero-length insertions at different base positions no longer conflict solely because both are insertions, while different insertions at the same position still do; this bugfix and its regression tests remain valid. The broader fixed matrix, direct content/ancestry checks, and unsupported/failure reporting also remain useful. However, the Gate42 topology duplicated pivot commits, so its outcomes cannot justify shared-pivot log normalization or establish a multi-commit folding requirement. The independent byte oracle describes one possible final-state merge from the original base; it does not turn duplicated pivots into shared ancestry. The previously proposed log-preserving normalization milestone is withdrawn. Gate42's six-episode report is retained only as historical evidence under `out/gate42-operation-merge-evaluation-final-r3/`; Gate43 supersedes its evaluation design. Full default-parallel and sequential Rust suites pass 981 tests, all 50 Python SDK/dogfood tests and workspace clippy pass. Gate41 passes 5/5 with 1,131/1,131 replayed steps, 8 operations and zero fallback, and the real three-guest mixed regression verifies nine final files after recovery and GC. One default-parallel writer.lock failure preceded the successful isolated and complete reruns and remains a recorded concurrency/flake watch item.
- **p153 — Corrected shared-pivot final-state evaluation:** Gate43 publishes the recorded pivot chain once, creates both alternative heads from that exact pivot commit, and asserts that each merge plan's `base`, `ours`, and `theirs` are the intended commits. Operation-bearing and snapshot-only arms have the same merge-base and byte-identical final trees; only `edit_ops` differs. Independent oracles start at the shared pivot, and both automatic merges and explicit resolutions verify fresh content and two-parent ancestry after restart and GC. The final-state oracle is the content-correctness check; an operation-oracle conflict alone is not a failure because the layered engine may legitimately fall back to text or another final-state merge. This evaluates standard final-state three-way merging and operation metadata, not multi-commit folding. The fixed six-case corpus is retained without selecting on outcomes. Formal Gate43 passes 3/3: four supported cases are all ready in both arms with zero resolver interventions, two unsupported cases remain visible, and all four shared bases and final-tree pairs are verified. `operations_changes_outcome=0`, so operation metadata changes no outcome. Django-16667's operation oracle conflicts but its final-state fallback merges successfully and matches the final-state oracle. Raw evidence is under `out/gate43-shared-pivot-merge-final-r2/`.
- **p154 — Layered merge, agent resolution, and explicit linear rebase:** deterministic merging now falls back from verified operations/chunks to strict JSON object merging and then bounded text merging. JSON objects merge recursively by key; arrays, scalar conflicts, delete/edit, malformed input, and duplicate keys fail closed. Successful JSON output is pretty-printed with a trailing newline, so formatting and object order are canonicalized rather than byte-preserved. Conflict DTOs expose `file_kind` (`text`/`json`/`binary`/structural kinds) and resolution hints; binary conflicts offer selection, workspace-backed regeneration, or report rather than generic semantic merging. The Python `AgentResolutionLoop` accepts explicit merge/report/rebase decisions, per-path choices, verification callbacks, and an optional durable JSON report. Verification failure and report leave the branch unchanged. Rebase has a separate durable `rbase` plan and `rebase-linear-v1` authority/CLI/SDK surface: direct single-parent filesystem chains only, one commit replayed at a time, runtime-snapshot links and nested rebase decisions rejected, `edit_ops` cleared on rebased commits, and the original branch unchanged until the final expected-old CAS. Old heads and active-plan closures survive GC/restart. Merge plans cannot accidentally publish as rebase and vice versa. Gate44 passes 2/2, including 57 Python SDK/real-sidecar tests and Rust merge/rebase/authority tests. No LLM resolver-quality, generic binary semantic merge, merge-commit rebase, or shared-history rewrite-by-default claim is made. Raw evidence is under `out/gate44-layered-merge-resolution-final-r2/`.

The p108–p130 arc added no collaboration semantics. P131 lands the P0.1 history model and the P0.2 CAS/reset subset; P132 lands the P0.4 merge/conflict workflow; P133 lands P0.5 cross-store filesystem integration; P134 lands the P0.6 deployment release gate; P135 adds the P0.3 workspace identity, inspection, and provenance slice; P136 adds revert and reflog-equivalent retention. P137 completes P0.2 and turns the repository library into a real host/sandbox collaboration loop. P138 lands the first P1 integration-control slice: durable fan-in and remote-ref lifecycle. P139 adds resumable head watch, structured turn/tool metadata, and the first Python SDK/dogfood. P140 migrates the existing Pi harness to the new authority while preserving legacy rewind behavior and adding watch/fan-in. P141 adds clean live merge-back into a running fs-arm guest with exact ancestry, retry, dirty/stale refusal, and real-VM recovery evidence. P142 lands the direct-HTTP and two-peer Dragonfly network artifact/remote slice and its Python SDK path. P143 adds explicit durable target-head replanning that preserves only exactly compatible conflict resolutions without weakening publication CAS. P144 adds changed-subtree pruning, bounded Myers text merging, disjoint v4-chunk splicing, and atomically persisted/verified AVC3 edit operations with conservative snapshot fallbacks. P145 adds workspace-backed custom resolutions, explicit durable fan-in continue, the Python IntegrationCoordinator, and process/faux-Pi recovery evidence. P146 adds lazy cold workspaces, two-phase low-lock harvest, readiness-based accept waiting, and 100-workspace scale/governance evidence. P147 adds bounded lazy-page caching and real 2/4/8-sandbox collaboration/recovery evidence. P148 lands the first Gate39 host vertical slice over frozen real-LLM edits and a corpus-wide clean-workload census. P149 adds the representative four-episode host matrix, clean/conflicted real outcomes, folding-chain analysis, and the real-effect three-guest mixed cell. P150 adds exact AVC3 capture and bounded multi-commit folding with real operation evidence. P151 compares independent folded and direct-only histories and finds no outcome improvement in either supported real alternative. P152 fixes insertion handling but its folding interpretation is superseded because Gate42 duplicated the pivot commits. P153 corrects the evaluation to one shared pivot and final-state operation/snapshot comparisons, returning the next decision to real-workload three-way merge evidence (§17.4). P154 adds strict JSON object merging, conflict file kinds, agent resolution decisions, and durable linear rebase, with Gate45 now intended to validate them on broader real workloads. Automatic boundary policies beyond explicit SDK turns, rename/structured merging beyond JSON objects, larger-fanout and real-network performance evidence, less restrictive live-writer handoff, eager/global memory bounds, larger real-sandbox fanout, lazy VFS startup, and the transparent host POSIX adapter remain open. TLS and per-branch authorization also remain unimplemented but are deferred deployment work, not current collaboration-validation prerequisites.

## 7. The agent-state benchmark harness

### 7.1 Shared workload environment

The harness replays frozen trajectories with the same steps and return-code validation on every arm. The standard envelope is 2 CPU / 4 GiB / no swap / no network; later desktop and fanout families widen RAM as documented. Checkpoints occur at quiescent boundaries, and probes validate both filesystem and, where applicable, runtime continuity. Small effects require interleaved A/B runs; single shared-host cells are not reliable evidence for small differences.

### 7.2 Baseline arms

- **null:** plain container, used for execution and return-code reference.
- **git-criu:** Git filesystem commits plus CRIU process state. Gitignored state and workload-visible checkpointer commits remain structural limitations.
- **branchfs-criu:** BranchFS plus CRIU; useful as a branching-filesystem comparison, with by-value cross-branch costs in the recorded setup.
- **deltabox-sim:** userspace DeltaBox mechanism simulation, used as a semantics reference.
- **agentenv-fc:** Firecracker + overlaybd/ublk, representing block-level sandbox checkpoint/fork.

These baselines optimize sandbox state capture in different ways. They do not provide Pando's target multi-agent commit/merge/conflict semantics.

### 7.3 Reference configuration

The current fs-arm record uses release nydusd, Firecracker, compressed CAS, incremental commit, DAX with shared cache, notify with lazy invalidation, drained in-place rollback, sparse memory manifests, UFFD restore, and family-shared memory serving. Fork children have independent writable stores layered over a read-only parent and resume in parallel after the same paired checkpoint.

The block arm remains available through its old gates but is retired from the default direction.

### 7.4 Knob registry

The authoritative registry is `benchmarks/agent-state/adapters_fc.py`; daemon-side knobs are next to their implementations. Important recorded defaults include:

- `AGENTVFS_STORE_ZSTD=on`, `AGENTVFS_INCREMENTAL_COMMIT=on`, `AGENTVFS_MEM_SPARSE=on`.
- `AGENTVFS_DEFER_FSYNC_MS=50`, `AGENTVFS_FC_ROLLBACK=inplace`.
- DAX, shared DAX cache, notify, lazy invalidation, and release-less read-only opens are on with guest/feature eligibility checks.
- `AGENTVFS_CHILDREN_INDEX`, family hints, sibling echo, and whole-run DAX prefetch are off because their recorded end-to-end results did not justify default enablement.

This file intentionally no longer duplicates every environment variable and its flip history.

## 8. Results

### 8.1 Gate ledger

The gate series established conformance, boot, durability, live rollback, sandbox fork, distribution, runtime COW, cross-host serve, DAX, and failure recovery. Notable recorded results include:

- Rust and C++ produce identical roots for the conformance corpus.
- A 1 MiB edit to a committed 512 MiB file stores only the edited chunk class rather than another whole file.
- Firecracker fork children restore lazily and share immutable CAS content; unregistered mapper and torn-artifact cases fail loudly.
- gate9d is recorded at 43/43, gate9e at 20/20, and the gate14 fs-arm certification column at 48/48 for the final p130 posture.
- gate24 validated the now-retired block arm; gate26–29 cover the additional workload families.

Exact commands and raw evidence are in `scripts/`, `scripts/spike/`, and the corresponding `out/` directories. Budgets were frozen before each comparison; this concise record does not attempt to normalize numbers from different host, VMM, or baseline generations.

### 8.2 Gate14 matrix summary

The SWE-bench matrix uses eight frozen instances × linear/fanout/reset shapes. Across the recorded generations, Pando improved from a correct but slower fs arm to competitive checkpoint/rollback latency and substantially lower storage through deduplication and memory COW.

Examples kept as historical evidence, not universal performance claims:

- v30 recorded 112/112 cells and 15.0 GB versus 296.3 GB for the compared AgentENV storage configuration.
- v31/v32 retained 112/112 after the reclaim fix and shared DAX cache.
- p130's fs-arm certification column passed 48/48 against frozen budgets.

Early cross-baseline numbers are retained in git history. They should not be compared directly with later release-only, cumulative-store, dirty-log, or AgentENV-version configurations without the original run metadata.

### 8.3 Benchmark families

- **OSWorld:** desktop workloads validated checkpoint and restore behavior at larger RAM sizes and exposed a hardlink rollback hot path, subsequently fixed.
- **terminal-bench:** 147/147 recorded green; Pando won the recorded checkpoint, rollback, fork, and storage classes.
- **Toolathlon:** 98/98 recorded green; the principal win was storage, with reset-checkpoint near parity.
- **CyberGym:** offline loopback verification enabled repeatable scoring; recorded checkpoint, rollback, fork, and storage advantages.
- **AutomationBench:** heap-heavy playback exercised runtime snapshots as workload state, with recorded checkpoint and storage advantages.

These results validate state capture and restoration, not collaborative merge correctness. Collaboration requires a separate acceptance suite (§17.6).

### 8.4 Bugs found by the harness

The gates found and pinned real defects in recovery truncation, append semantics, inode identity, rename and hardlink handling, stale writes, metadata visibility, DAX mapping and reclaim, memory-writer ordering, guest cache invalidation, and rollback continuity. Their regression tests are part of the implementation. This record keeps the class list rather than duplicating every investigation; detailed root-cause chains remain in §6's phase specs and raw evidence.

## 9. Trajectory corpora

All families use frozen `.steps.jsonl` generated from agent sessions and validated for offline replay fidelity before matrix inclusion. Corpora cover SWE-bench, OSWorld, terminal-bench, Toolathlon, CyberGym, and AutomationBench. The v2 recollection retains more native reads, execs, writes, edits, and tool observations through filesystem tracing.

The local SWE-bench corpus is already a real-LLM asset, not a synthetic workload. `benchmarks/trajectory-gen/out/qwen500-full-io/` contains the online Pi generation run, including raw model sessions and trace events; `benchmarks/trajectory-gen/frozen500/` contains the frozen offline-replay artifacts and `FREEZE.json` provenance. Its 500 SWE-bench Verified episodes comprise 69 `qwen3.8-max` and 431 `deepseek-flash` runs. The manifest classifies 183 as `clean`, 166 as `low`, and 151 as `high` replay fidelity; the initial collaboration matrix must use `clean` episodes rather than treating all 500 as equivalent. Generation required model APIs once, but replay requires no external LLM calls.

These episodes are real **single-agent** trajectories, generally at different repository base commits. They are not a ready-made natural multi-agent collaboration corpus. The next gate must distinguish real model-generated edits from the branch topology constructed to exercise collaboration; derived fan-out/fan-in results must not be presented as naturally recorded multi-agent behavior.

The p148 census covers the 183 `clean` episodes (168 DeepSeek and 15 Qwen): 3,268 exec, 63,281 write, and 847 edit steps; 2,541 per-episode non-generated project effect paths; 49 same-path full-write version sets across 12 episodes; 99 episode/path instances with multiple session effects; and 9 instances with the same-path versions plus two independent effects needed by the first derived A/B/C shape. Only two exec command token sequences contain `mv`, and the fanotify tracer omits rename events, so neither a filesystem rename rate nor a decision to deprioritize rename support can be inferred from that token count.

Generation, fidelity, freeze, fixture, and matrix commands live in each family's `benchmarks/*-gen/` or `benchmarks/trajectory-gen/` documentation. Frozen datasets and images are external artifacts; fixture edits require the corresponding repack step.

## 10. Failure conditions

The original central sandbox claim did not hit its fatal conditions: working sandbox fork exists on two VMM paths, atomic capture has a quiescence protocol, and fork cost does not scale with full rootfs size.

Serious narrowings were recorded and addressed, including readdir cost, rollback visibility, unregistered memory mappers, full-private-RAM copies, stale inherited pages, no-writeback staged size, DAX reclaim, and live-view write visibility. Remaining open items are in §13. A passing sandbox gate must not be presented as evidence for unimplemented repository collaboration semantics.

## 11. Non-goals

- A distributed, multi-writer POSIX filesystem with transparent shared-writer coherence.
- Block-level COW as the repository abstraction.
- A custom guest driver when virtio-fs can carry the required operations.
- Mandatory VMM or memory snapshots for host-only agents, or mandatory removal of an agent's existing sandbox to participate in collaboration.
- Merging RAM images as if they were filesystem trees.
- New feature development on the legacy C++ implementation, or treating its host adapters as the future non-sandbox product path.
- A host-only rollout that defers sandbox collaboration until the end. Existing virtio-fs sandbox integration is a required P0 validation environment.

Multiple guest branches inside one backend are not required for the target design: one backend can represent one workspace, while the Rust repository control plane coordinates many sandbox, host, and mixed workspaces.

## 12. Threat model

The backend parses guest-controlled FUSE messages on the host. The intended boundary is one backend per VM, Rust on the parse path, fuzzed deserializers, seccomp/namespace confinement, and authenticated control operations with branch isolation. The current API socket's file permissions are not a complete same-UID authentication or multi-tenant authorization model. Threat-model hardening remains a product requirement, especially once agents can push refs or resolve other agents' conflicts. For the current trusted, single-user local workload validation, TLS and per-branch ACLs are deferred rather than next-phase deliverables. The existing HTTP listener remains a trusted-network research surface and must not be exposed to an untrusted deployment on that basis.

## 13. What remains open

### Collaboration and repository gaps

- **Immediate priority:** validate the p154 layered merge and resolution semantics on broader real workloads. Deterministic merging covers operations/chunks, strict JSON objects, and bounded text; conflicts expose file kinds and resolution hints, with agent merge/report/rebase decisions and binary selection/regeneration. Rebase is explicit, linear, durable, and CAS-protected rather than an implicit conflict button. Gate45 must measure actual automatic merges and resolver outcomes before adding more merge machinery. Multi-commit folding is no longer the default next step; a genuine divergent multi-commit workload must first demonstrate a need. This remains offline semantic validation, not new model generation, TLS, or per-branch ACL work.
- P140 provides the existing Pi harness on the new authority with rewind/undo, watch, and fan-in, while retaining the legacy fallback. P141 adds live merge-back at a clean boundary: uncommitted state and writable handles/DAX must be resolved or closed first, and the block arm is excluded. Still missing: automatic boundary detection outside explicit SDK turns and a less restrictive running-writer handoff.
- P142 lands authenticated direct-HTTP clone/fetch/push/pull, indexed thin-object ranges, object/run-granular retry, and two-peer Dragonfly P2P distribution of immutable artifacts. Still missing: TLS, per-branch authorization, mid-range resume, larger-fanout and real-network performance evidence, and a long-term compatibility contract. Runtime-memory-linked commits still fail transfer loudly because MemStore migration is a separate protocol.
- P143 adds explicit `merge-replan`: it pins the source commit, replans against the current target head, and reuses only resolutions whose complete conflict inputs are unchanged. Old plans remain durable and every publication still requires expected-old CAS. Rename-aware and broader structured resolution policies remain open.
- P144 adds changed-subtree decision pruning, bounded UTF-8/Myers merging, disjoint fixed-chunk splicing on v4 stores, and AVC3 byte-range operations persisted atomically with their commits. P150 extends operation merging with bounded direct single-parent chains and exact per-link replay; all unsupported shapes still fall back. Independent real-branch merge-rate/performance evidence, rename/AST-aware policies, and lazy merge output representation remain open.
- P145 adds host-workspace custom resolutions and durable fan-in continue/orchestration, including resolver provenance and process/faux-Pi recovery evidence. Automatic boundary detection outside explicit turns, persistent subscriptions, scale, and authorization remain open. A crash between replacement-report publication and old-plan abort can leave an old plan pointer requiring explicit cleanup; no garbage-plan ownership sweep is claimed.
- P146 adds lazy cold workspaces, low-lock harvest, readiness-based accept, and 100-workspace scale/governance evidence; p147 subsequently adds page-count-bounded lazy-page eviction. VFS startup/rollback has not been converted, and hard RSS bounds, multi-tenant authorization, VM/sandbox scale, and environment-independent latency claims remain open.
- P147 bounds each lazy page cache by page count and proves 2/4/8 real guest collaboration, guest/authority recovery, and fresh-guest verification. Eager bases, large individual pages, aggregate workspaces, and VMM memory are not covered by that cache bound; 16/32/100 real-sandbox scale, byte/global RSS bounds, and environment-independent performance claims remain open. Live external-model execution is also uncovered, but it is not a prerequisite for the next gate, which replays existing real-LLM sessions offline.
- P148 proves the first real-LLM host replay/collaboration episode and a 183-clean-episode census; p149 completes the representative host matrix and mixed sample; p150 proves exact operation capture and bounded folding. P151/p152's folded/direct experiment is superseded because it duplicated pivot commits; p152's insertion fix remains valid. Gate43 corrects the topology and measures final-state operation/snapshot merges from one shared pivot. Full-corpus replay, natural same-base concurrent-agent traces, and rename-event capture remain open. The next evidence must measure standard three-way merge outcomes and resolver work on corrected real-workload topologies, not add folding machinery or operation counts alone.
- The host surface is explicit materialize/harvest, not transparent POSIX. Deeper lazy workspace instantiation and a compatibility-stable versioned protocol remain open. The current authority protocol has capability discovery and a Python SDK, but it is still a v1 integration surface, not a long-term compatibility promise.
- Rename/AST-aware merge and further integration automation remain P1 candidates, but their order should be selected from real-workload conflict and edit-chain measurements rather than fixed in advance. Authorization is deferred deployment work. The layered merge engine and conflict protocol are the base; the three-source gate32 process cell and P144 algorithm tests are not real-workload, scale, bounded-memory, or performance claims.
- The mixed gate starts a fresh sandbox from the integration commit; gate35 separately covers clean live merge-back into the original running guest. Runtime snapshot refs remain in the commit format, while the full capture/land flow still pairs memsnap through the existing tree-root anchor rather than publishing a commit-backpointer to the manifest. No runtime snapshot is transferred or three-way merged by merge-back.
- The legacy C++ merge is reference material only. Its missing resolution workflow and incomplete metadata comparison (`uid/gid/attrs` in `same_entry`) must not be carried into the Rust design.

### Engineering residuals

- Cross-host byte paths are tested, but recorded network latencies are primarily loopback-stamped.
- Threat-model hardening is declared rather than fully gated. The authority socket is mode 0600, but same-UID callers are trusted; peer-credential authorization and per-branch permissions are not implemented.
- P146 moves host file-content reads outside the repository control lock and revalidates before apply; large-directory streaming and further critical-section reduction remain future work. Materialization fails loudly when the current user cannot preserve recorded ownership rather than silently changing uid/gid.
- The p32/p41 resume over-sleep anomaly and intermittent unit-test flakes remain watch items. P145 full-suite verification hit an unrelated DAX mount `EINVAL`, an existing live-pin refusal, and a post-test `control` process hang in different runs; the exact DAX case passed 20 sequential plus 40 concurrent repeats and the live-pin case passed 20 repeats, so these remain concurrency/flake watch items rather than claimed P145 regressions or fixed root causes.
- A marked-hardlink GETATTR path can still scan a large tree; the shared DAX cache has manual GC.
- Historical optional optimizations remain opt-in or parked where their measurements did not justify default enablement.

## 14. External technique surveys

The branch evaluated OverlayFS/overlaybd-style block COW, EROFS/fscache, alternative FUSE libraries, io_uring/passthrough ideas, DAX, P2P distribution, CRIU, and sandbox checkpoint systems. The durable conclusion is that transport and snapshot techniques are useful implementation choices, but they do not replace repository semantics. Detailed surveys and negative results remain in the original history and phase specs.

## 15. Reproduce

Run commands from the repository root on the recorded host class (x86-64 with KVM for VM gates). Keep the host otherwise idle for latency-sensitive VM comparisons. Raw evidence belongs under `out/` or the configured `/mnt/disk` output tree.

**Build and unit gates:**

```bash
cargo test -p agentvfs
cargo clippy --workspace --locked -- -D warnings
bash scripts/gate30-repository-semantics.sh
bash scripts/gate31-repository-process.sh
bash scripts/gate32-fan-in.sh
bash scripts/gate33-watch-collaboration.sh
bash scripts/gate34-pi-harness.sh
bash scripts/gate36-collaboration-loop.sh
bash scripts/gate37-workspace-scale.sh
bash scripts/gate38-real-sandbox-scale.sh
bash scripts/gate39-real-workload-collaboration.sh
bash scripts/gate40-real-workload-matrix.sh
bash scripts/gate41-multi-commit-folding.sh
bash scripts/gate43-shared-pivot-merge.sh
bash scripts/gate44-layered-merge-resolution.sh
bash scripts/gate9d-fc-memcow.sh
python3 benchmarks/agent-state/fc_checkpoint_test.py
```

The P143 focused cells are:

```bash
cargo test -p agentvfs --locked --test fan_in replan_preserves_only_unchanged_conflict_resolutions
cargo test -p agentvfs --locked --test authority_process conflicted_replan_preserves_compatible_resolutions_across_restart_and_gc
cargo test -p agentvfs --locked --test authority_process concurrent_merge_commit_single_winner_loser_would_block
```

The P144 algorithm and SDK cells are:

```bash
cargo test -p agentvfs --locked --lib merge::tests
cargo test -p agentvfs --locked --lib commit::tests::avc3_edit_operations_roundtrip_and_fail_closed
cargo test -p agentvfs --locked --lib transfer::tests::avc3_edit_operations_survive_artifact_fetch_and_gc
AGENTVFS_REPO_BIN="$PWD/target/debug/agentvfs-repo" PYTHONPATH="$PWD/sdk/python" \
  python3 -m unittest sdk.python.dogfood.EditOperationDogfood -v
```

The P145 custom-resolution and recovery cells are:

```bash
cargo test -p agentvfs --locked --test fan_in continue_
cargo test -p agentvfs --locked --test authority workspace_resolution_
cargo test -p agentvfs --locked --test authority_process workspace_resolution_
AGENTVFS_REPO_BIN="$PWD/target/debug/agentvfs-repo" PYTHONPATH="$PWD/sdk/python" \
  python3 -m unittest coordinator_dogfood.CoordinatorDogfood -v
AGENTVFS_REPO_BIN="$PWD/target/debug/agentvfs-repo" \
  node --import ./extensions/pi/tests/register.mjs \
  --test extensions/pi/tests/p145_collaboration.test.ts
```

The process gate includes the real fusedev smoke when `/dev/fuse` and the fixture are available; an environmental skip is reported explicitly. Gate33's full Rust suite includes the P143/P144 cells; its three-agent SDK dogfood proves resolution-preserving replan after restart, and the edit-operation dogfood proves binary AVC3 merge after restart and GC. Gate33 additionally runs the P142 two-authority network process cell and the two-sidecar Python network dogfood: direct-HTTP clone/fetch/push/pull, thin artifact ranges, authentication, push races, conflicts, restart, and GC. It does not start an actual Dragonfly fabric or claim TLS/P2P/performance. The required mixed collaboration certification is separate and needs KVM plus the `/tmp/p0` fixture:

```bash
bash scripts/gate31-mixed-sandbox.sh
bash scripts/gate35-live-merge-back.sh
```

The P142 Dragonfly-only cell reuses the Gate 8 scheduler/two-peer fabric without running its VM arms:

```bash
P142_ONLY=1 OUT=/tmp/agentvfs-p142-gate8 bash scripts/gate8-distribution.sh
```

It uses a >4 MiB novel object: peer A clones the new commit, then peer B (which already has the base) thin-fetches it. The cell checks exact commits and base reuse, and requires bounded origin body bytes plus observed `REMOTE_PEER` traffic. The p142 run passes 2/2: artifact 12,586,712 B, thin-arm origin body 4,194,305 B, and `REMOTE_PEER` delta 8,392,408 B. Latencies are loopback-stamped; this is a distribution-correctness cell, not a network-performance result.

A passing process gate alone does not complete the mixed milestone. The mixed gate is a semantic cold-start scenario, not a performance matrix. Gate35 is the separate running-guest certification: it applies an exact merge commit without rebooting, proves dirty/stale refusal and read-only continuity, and reopens the store for recovery/GC. Its successful apply requires a clean tree with no writable FUSE handles or writable/dirty DAX state. Guest visibility may use the TTL backstop; merge-back's NotifySink invalidation/apply-ack and the writable-DAX/deferred-scratch matrix have direct Rust integration coverage.

**Matrix and single cells:**

```bash
OUT=/mnt/disk/tmp/p14-gate-vN bash scripts/gate14-agent-state-matrix.sh
cd benchmarks/agent-state
python3 harness.py --adapter <arm> --instance <iid> --shape linear --out-dir <dir>
```

Use `scripts/gate24-block-hybrid.sh` through `gate29-automationbench-matrix.sh` for the older block and family regressions, and `scripts/spike/` for focused continuity, rollback, DAX, visibility, and cross-host checks. Each script header records its environment and budgets.

**Fixture rule:** trajectories and drivers are baked into FC fixtures. Editing steps, `replay_driver.py`, or guest initialization requires the corresponding `fc_fixture*.sh <iid>` repack; otherwise a run can silently use the old workload.

## 16. Legacy citation map (baselines-config.md §-anchors)

`benchmarks/agent-state/baselines-config.md` is deleted. Older code comments, specs, and gate scripts citing its sections resolve here. The original section numbers above are retained so these mappings remain valid.

| baselines-config anchor | content | now in |
|---|---|---|
| §0 | shared workload environment | §7.1 |
| §1 | baseline arms | §7.2 |
| §2 | agentvfs-fc config + knobs | §7.3–§7.4 |
| §3a–§3b | gate14 v6.1/v7 records | §8.2 and git history |
| §3c–§3g | v15/v24/v25/v27/v28 | §8.2 and git history |
| §3h–§3l | OSWorld / terminal-bench / Toolathlon / CyberGym / AutomationBench | §8.3 |
| §4a–§4f | NPF storms, residual attribution, hugetlbfs, release race, prefetch, noise methodology | §6.2, §7.1, §7.4 |
| §4g–§4m | DAX v1, multi-queue, census, p17 reducers, TTL, block-hybrid | §6.2 |
| §4n–§4o | compression, DAX dirty tracking | §6.2 |
| §4p–§4ab | block arm | §6.3 |
| §4ac | block drain | §6.4 |
| §4ad–§4as | release flip, live capture, stale-inherit, c46 saga, capture arc | §6.5 |
| §4at–§4bd | dirty contract, indexes, compaction, append epoch, async land | §6.6 |
| §4be–§4bp | request-path levers | §6.7 |
| §4bq–§4bs | no_writeback saga | §6.8 and git history |
| §4bt–§4cb | fh0 patch, reset-checkpoint arc | §6.8 and git history |
| §4cc | fork publish refuted | §6.8 and git history |
| §4cd–§4ch | DAX+compound certification | §6.8 and git history |
| §4ci–§4cn | reclaim wedge saga | §6.8 and git history |
| §4co–§4cs | shared DAX cache + closures | §6.8 |
| §5 | reproduce | §15 |

## 17. Recommended direction: multi-agent collaborative version control

### 17.1 Objective and boundary

Pando's next milestone is not a faster sandbox verb, another repository primitive, or a security deployment release. Gate42's folding comparison is superseded because it duplicated the pivot commits; p150's operation capture and p152's insertion fix remain useful, but the proposed log-preserving normalization milestone is withdrawn. Gate43 restores correct final-state evaluation, and p154 adds strict JSON object merging, conflict file kinds, agent merge/report/rebase decisions, and explicit durable linear rebase. The next milestone is **Gate45 real-workload merge and resolution validation** with these capabilities, not another merge algorithm by default. The requirement for identical semantics inside sandboxes, on hosts, and across mixed deployments remains. TLS and per-branch ACLs are not prerequisites for trusted local validation and are deferred until a deployment crosses a real trust boundary.

The guiding boundaries are:

> **All new design and implementation are Rust. C++ is legacy reference material, not a second implementation target.**

> **Repository and workspace semantics are mandatory; each agent may use a sandbox or not, and mixed collaboration must work.**

Existing sandbox technology is part of the main path, not something agents must abandon for collaboration. Core algorithms should be environment-independent, but each milestone must also validate the existing virtio-fs sandbox path early. The future host workspace is another Rust adapter over the same semantics, not a host-only product phase and not a continuation of `src/cas/`.

This does not require a distributed shared-writer filesystem, a multi-process writable pack store, or a complete Git replacement. A single-writer repository control plane, or independent writer stores joined by fetch/push, is sufficient. One nydusd backend may continue to mount one branch: that backend represents one sandbox workspace while the Rust repository coordinates sandbox, host, and mixed workspaces.

### 17.2 Target model

A repository should center on these objects and invariants:

```text
Commit {
    tree,
    parents[],
    agent_id, task_id, message, created_at,
    turn_id / tool_call_id / session_id       (optional),
    agent_state_ref                           (optional),
    runtime_snapshot_ref                      (optional)
}

Workspace {
    repository, branch, base_commit,
    private_dirty_overlay, explicit_routing_token,
    deployment = sandbox | host
}

RefUpdate {
    name, expected_old, new, operation_id, actor, timestamp
}

Conflict {
    path, kind, base_entry, ours_entry, theirs_entry, resolution?
}
```

The invariants are:

1. A commit is immutable and names its complete filesystem tree and ancestry. Filesystem-only commits do not require a runtime snapshot.
2. Every writer has a stable workspace and dirty overlay. Its deployment is `sandbox` or `host`; both implement the same Rust Repository contract, and a repository may contain both. Explicit workspace identity is portable; legacy cgroup routing is historical reference, not branch identity.
3. A ref advances only if its current value equals `expected_old`. A losing writer receives a conflict and retries from the new head; it never silently overwrites another agent's publication.
4. Merge operates on commits, not two mutable WorkingTrees. It produces either a fast-forward/merge commit or a durable, inspectable conflict plan.
5. Cross-store integration transfers verified object closures and refs. Copying changed files through vsock is an apply optimization, not a substitute for merge provenance.
6. GC follows commit parents, live and remote-tracking refs, reflogs/pins, active merges/workspaces, and optional state/runtime links.
7. Filesystem trees and semantic agent state may merge; RAM does not three-way merge. Runtime state is explicitly selected, regenerated, or discarded.

The minimal API surface should cover workspace create/attach, commit with expected head, branch create/delete, status, dirty and committed diff, DAG log/show, path restore, reset/revert, merge plan/resolve/abort/commit, and object/ref fetch/push. A Git-style index, rebase, stash, and blame are not prerequisites.

### 17.3 P0 — complete the collaboration loop first

P0 items are dependency-ordered. Core semantics must not be tied to one VMM or benchmark, but the existing virtio-fs sandbox path is exercised from the first vertical slice rather than deferred behind a host-only rollout. Host support is new Rust work; no P0 item requires new C++ functionality.

#### P0.1 Unify the commit and history model — LANDED (p131)

- Add a versioned commit object to the Rust pack/object layer. Legacy `src/cas/commit.h` and `src/cas/commit.cpp` may inform its fields and compatibility tests, but the implementation is new Rust code.
- Move Rust refs from bare tree roots to typed commit targets. Define an explicit legacy-tree-root migration; never guess an object's type from its hash.
- Record parents and agent/task provenance. Link semantic agent state and the optional memsnap manifest instead of creating parallel, unrelated histories.
- Extend Rust GC, store inspection, restart, and conformance tools to traverse commit ancestry and optional linked artifacts. Exercise commit objects through both ordinary and layered sandbox stores from the start.

**Exit condition:** Rust represents linear and two-parent histories, reopens them after restart in ordinary and sandbox-layered stores, and retains their complete closures across GC. Legacy C++ fixtures may be used as read-only compatibility oracles, but no C++ feature parity is required.

**Status:** satisfied by versioned `Commit` objects, tag-based legacy resolution/migration, v5 sandbox state, and commit-aware GC. The implementation is entirely Rust.

#### P0.2 Add atomic publication and safe recovery semantics — LANDED (p137)

- Implement `compare_and_swap_ref(name, expected_old, new)` under one repository writer/append authority. Preserve the existing data-before-metadata durability order.
- Keep pack stores single-writer. Coordinate multiple local workspaces through the repository authority; coordinate independent stores through transfer operations.
- Split today's rollback vocabulary into `reset` (move a ref) and `revert` (new commit with the current head as parent and an older tree as content). Add path-scoped restore separately.
- Add reflogs or equivalent retention pins for moved/deleted refs and active workspaces so a previous head cannot become unreachable and be collected accidentally.

**Exit condition:** two racing publishers cannot both advance the same expected head; crash points leave either the old or new valid publication; reset/revert followed by GC preserves the documented history.

**Status (p137):** expected-old CAS, concurrent-winner, duplicate-branch rejection, exact commit reset, legacy migration, forward revert, path-scoped restore, and reflog-equivalent retention are implemented and tested. Reset, branch deletion, fetch overwrite, and restore-state preserve old heads through durable retention refs. Conservative pruning deletes only retention targets reachable from the current head; unreachable history still requires explicit forget. Pack writer exclusion is enforced before recovery, and live-workspace GC refusal covers drained uncommitted deltas. Time/TTL retention policies remain P1 policy work rather than a correctness gap.

#### P0.3 Make workspaces and inspection deployment-independent — PARTIAL (p137)

- Introduce explicit Rust workspace identity/routing tokens and agent identity. A sandbox workspace attaches through the existing nydusd/virtio-fs backend; a host workspace attaches through a new Rust Repository API and, when transparent POSIX access is needed, a Rust host filesystem adapter.
- Expose branch and workspace creation without a global `branch_select` side effect on other agents. One backend may remain one sandbox workspace; it must not serialize unrelated workspaces onto a shared mounted branch.
- Provide `status`, path-level dirty sets, committed and live diff, DAG log, and show. Reuse and generalize `src/agentvfs/src/tree_delta.rs` rather than creating a second diff engine.
- Carry agent/task/turn/tool-call metadata into commits and support checkpoint-on-boundary policies without requiring a VMM pause for filesystem-only commits. Sandbox workspaces may additionally atomically link runtime state through the existing capture/land protocol.
- Keep branch instantiation lazy enough that adding workspaces does not duplicate every full WorkingTree eagerly.
- Treat sandbox, host, and mixed repositories as compatibility requirements in the API and test fixtures from the outset. Do not require an agent to leave its sandbox to use these operations.

**Exit condition:** a Rust client can create two workspaces in any supported deployment combination, make independent changes, and inspect identical history/diff semantics. Existing sandbox workspaces use virtio-fs; host workspaces use only Rust code.

**Status (p137, partial):** independent Workspace create/attach/detach/refresh, per-workspace branches, provenance, zero-write dirty/live/committed diff, deterministic DAG log/show, path restore, and legacy tree-ref inspection are implemented and tested. The resident `agentvfs-repo` authority exposes these semantics to real processes. `HostWorkspace` provides a real materialized-directory surface with explicit harvest/commit, while independent sandbox daemons and the authority integrate through verified closure transfer; gate31 proves this mixed loop with real VMs. Automatic boundary policies, deeper lazy instantiation, structured turn/tool fields, and a transparent host POSIX adapter remain open. `Deployment::Sandbox` still describes the daemon integration topology rather than one unified in-process Workspace implementation, so this item stays PARTIAL.

#### P0.4 Implement merge and the conflict lifecycle — LANDED (p132)

- Implement merge-base, fast-forward detection, three-way tree merge, and two-parent merge commits in Rust. Legacy `src/cas/branch_merge.cpp` is a semantic reference only, not code to extend or a second implementation to maintain. Define criss-cross behavior rather than silently choosing an arbitrary base forever.
- Cover the metadata omitted by the legacy prototype's `same_entry`, including `uid/gid/attrs`. Rust merge must cover content, kind, mode, ownership, xattrs, hardlinks, tombstones, and structural file/directory changes.
- Produce a durable merge plan containing base/ours/theirs entries and conflict kinds. Add resolve, continue, and abort operations. A conflict or failed final CAS leaves the target head unchanged.
- Publish the merge commit only with the target's expected old head. If publication loses a race, retain the plan, recompute against the new target, and report the outcome explicitly.
- P0 may report same-file content differences as whole-file conflicts. Text-level and rename-aware automation belong to P1; manual or agent-assisted resolution must already work in P0.

**Exit condition:** disjoint changes merge cleanly; edit/edit, delete/edit, file/directory, rename, and metadata cases have deterministic results; conflicts carry enough information for a client to resolve, continue, or abort.

**Status:** satisfied by deterministic merge-base, semantic three-way merge, durable active plans with resolution/abort, idempotent prepared-commit publication after crash windows, canonical legacy ancestry, restart coverage, and active-plan GC. Structural and custom-subtree resolutions preserve explicit conflict choices and materialize complete, mountable trees. Text-level and rename-aware merge remain future work by design.

#### P0.5 Enable cross-store integration for sandbox children — LANDED (p133)

- Implement local object-closure import/export for commits, trees, blobs, attrs, chunks, and required refs. Verify hashes and fail loudly on incomplete closures.
- Allow a parent/integration repository to fetch a child commit, merge it with the parent's continued history, and retain the child and parent as merge parents.
- Define pin/lease rules so source and destination GC cannot reclaim objects while transfer or merge is in progress. Layer depth may be bounded by flattening during transfer; correctness must not depend on an unbounded live parent chain.
- Replace the speculative workflow's semantic reliance on winner-file apply with commit transfer + three-way merge. File-delta application may remain an optimized materialization step after the version graph is correct.
- Use the existing virtio-fs and layered-store paths as soon as P0.1–P0.4 vertical slices become available. This is a required sandbox collaboration milestone, not an optional follow-up to a host-only product.

**Exit condition:** two sandbox children diverge from one fork point while the parent also advances; each child can be integrated with a real merge commit and without losing the parent's later writes. The same transfer and merge machinery is reusable when host and sandbox workspaces share a repository.

**Status:** satisfied for filesystem commits by verified canonical transfer, expected-old tracking refs, layered closure ownership, transfer-wide GC leases, and the two-child/advancing-parent merge test with GC and restart. Runtime-memory-linked commits fail loudly because MemStore migration is separate; network/HTTP fetch, runtime snapshot transfer, and remote-ref lifecycle management remain follow-up work rather than being silently treated as complete.

#### P0.6 Make sandbox, host, and mixed deployment coverage a Rust release gate — LANDED (p134)

Create one Rust repository semantics suite plus deployment-level integration tests. Run core cases without a VMM for fast iteration, and run the existing virtio-fs sandbox cases from the first milestone. Add the Rust host workspace and mixed sandbox↔host cases as its surface becomes available; never substitute legacy C++ host tests for this coverage.

Existing sandbox benchmarks remain regression gates but do not substitute for collaboration tests. P0 is complete only when the applicable §17.6 cases pass for sandbox-only, host-only, and mixed deployments, including crash and GC cases, and no agent must change its runtime merely to participate.

**Status (p137):** satisfied for the current Repository/AgentVfs/authority surface. `gate30` passes 16 checks without a VMM and runs in Rust CI. `gate31-repository-process.sh` adds real daemon/client processes, true client races, durable cross-process resolution, dirty-GC refusal, kill/restart, and fusedev I/O, and is also wired into Rust CI. `gate31-mixed-sandbox.sh` passes 28 checks with two real Firecracker/KVM cold starts, real two-parent ancestry, and merged-content verification in a fresh guest. The VM gate is a required local/KVM certification, not a hosted-CI claim. P0.3 remains partial only for the explicit non-goals recorded there; scale is not claimed. P141 subsequently adds the separate clean running-guest merge-back certification recorded above.

### 17.4 P1 — real-workload validation, integration quality, and scale

With p140's Pi harness migration, p141's clean running-guest merge-back, p142's direct-HTTP plus two-peer Dragonfly remote vertical slice, p143's resolution-preserving replan, p144's layered merge/edit operations, p145's custom-resolution/coordinator loop, and p146's lazy/scale/governance loop, plus p147's bounded lazy pages and real 2/4/8-sandbox evidence in place, Gate43 establishes corrected final-state evaluation and p154 adds layered merge, agent decisions, and durable linear rebase. The next dependency is **Gate45 real-workload merge and resolution validation** with those capabilities. Gate42's folding comparison and the proposed log-preserving normalization milestone no longer guide this path. TLS, per-branch authorization, and larger-fanout/real-network deployment work are deferred; eager/global memory bounds and larger real-sandbox fanout also remain subsequent work rather than prerequisites for the validation gate.

#### Gate39 real-LLM workload collaboration — FIRST HOST SLICE LANDED (p148)

Use the existing local `benchmarks/trajectory-gen/out/qwen500-full-io/` sessions and `frozen500/` replay artifacts. The first milestone requires **no new external LLM calls**. It has five stages:

1. **Freeze the input and fidelity envelope.** Start with the 183 `clean` episodes in `FREEZE.json`; keep `low`/`high` episodes out of correctness acceptance. Record provider/model, base commit, image digest, prompt, raw session, and replay provenance. Run a cheap census over the clean corpus before selecting a frozen representative integration subset; do not make 183 KVM runs a release requirement.
2. **Replay real edits through the Rust Repository.** Add an offline adapter from the recorded Pi turn/tool boundaries and `.steps.jsonl` effects to `agentvfs-repo` workspaces. Publish commits with the real session/turn/tool provenance, harvest through the ordinary host workspace path, and verify status/diff and exact replayed content. This validates real commit granularity and working-tree behavior rather than only checkpoint/fork/rollback annotations.
3. **Construct a labeled collaboration matrix.** From a shared recorded prefix, create workspaces for disjoint edits, same-file overlaps, delete/edit, rename, and multi-turn edit chains. A divergent branch is admitted only if its recorded suffix replays successfully from that prefix; do not invent edit content to force a conflict. These are **real LLM edits with a derived branch topology**, not naturally recorded multi-agent sessions. Natural same-base concurrent-agent trajectories are a separate evidence gap and are not required for this first gate.
4. **Measure integration quality before choosing new algorithms.** Report conflicts by kind and path, automatic-merge rate, resolver interventions and resolved bytes, rename frequency, edit-operation chain lengths, commits and bytes per turn, fan-in latency, and which existing snapshot/text/chunk/edit-operation mechanism resolves each case. Use the results to choose between rename detection, multi-commit operation folding, structured-file plugins, and boundary-policy work; their order is no longer fixed in advance.
5. **Recheck the collaboration invariants on the real workload subset.** Verify exact branch content against an independent replay oracle, complete merge ancestry, provenance, expected-old CAS behavior, resolution-preserving replan, coordinator/authority recovery, and GC. Run the broad matrix on host workspaces and a small representative sandbox/mixed sample through the existing virtio-fs path. A passing old synthetic gate remains necessary but is not a substitute for this evidence.

**Status (p149):** the frozen representative host matrix and small mixed sample are green, including exact provenance, digest/ancestry checks, generation/replay error parity, fresh-materialization verification, real-edit derived clean/conflicted fan-in, authority recovery, and GC. Four episodes execute 1,771 steps and verify 31,856 paths; the mixed cell verifies real effects in a fresh third guest. Full-corpus replay, natural multi-agent traces, and rename-event capture remain absent. The folding analysis identifies two three-edit chains and four multi-head turns but no AVC3 operations yet, so the next milestone must instrument exact operations before evaluating folding.

**Exit condition:** Gate39 reproducibly consumes only frozen local artifacts, reports its real-edit/derived-topology boundary explicitly, passes replay/content/DAG/recovery/GC checks on the frozen clean subset, and publishes the integration-quality measurements that select the next merge implementation. It makes no claim that replaying a trajectory reproduces live model task-solving ability, and no TLS, per-branch ACL, or live external-model dependency.

TLS and per-branch ACLs remain unimplemented deployment hardening, not deleted requirements and not current deliverables. The existing token-authenticated HTTP surface is sufficient only for the trusted research environment; an untrusted multi-user or remote rollout must reopen that work before exposure.

#### p150 precise edit operations and multi-commit folding — LANDED

1. **Capture operations, not just provenance.** At each recorded Pi edit boundary, preserve the exact pre-image and convert unique `oldText -> newText` replacements into raw-path byte-range AVC3 operations with exact offsets. Full-write and exec-derived effects remain snapshot fallbacks unless they can be represented and verified without guessing. Preserve the existing size/count caps and AVC1/AVC2 compatibility.
2. **Fold only provably equivalent chains.** Starting at the merge base, accept direct single-parent commits whose per-path operations replay exactly to each intermediate and final tree. Normalize later operations into base coordinates, compose same-path edits where possible, and leave any merge commit, unlogged change, ambiguous offset, or failed replay as the existing snapshot/text/chunk/conflict path. Never rewrite the commit DAG or trust an operation log that disagrees with tree content.
3. **Evaluate against the p149 candidates.** Use Django's turn 18/20/24 write/write/edit chain and Astropy's turn 12/23/30 edit/edit/edit chain as real inputs. Report accepted operations/chains, folding fallbacks, exact-content checks, and automatic-merge outcomes against the P144 direct-commit-only baseline. The four multi-head turns are additional coverage, not evidence of a merge improvement by themselves.
4. **Keep the collaboration invariants.** Recheck expected-old CAS, resolution-preserving replan, authority recovery, GC, and fresh host/sandbox materialization. Do not use the current provenance-only replay as an AVC3 compatibility or performance claim, and do not start rename/AST automation before the corresponding workload evidence exists.

**Status (p150):** all four stages are implemented and green. Real Pi edits produce 8 verified operations with zero fallback, and bounded chains pass disjoint, insertion/deletion, neutral-commit, and fail-closed tests. The DTO exposes persisted operations, and the real matrix plus mixed regression, full sequential Rust, 50 Python SDK/dogfood tests, clippy, and default p147 2/4/8 gate pass. Operation capture and unit folding do not yet quantify a real merge improvement.

**Result and next (p151–p153):** Gate42's folded/direct comparison is not a valid shared-prefix or folding-value baseline because it republished the pivot into distinct commits. P152's insertion fix and operation/test infrastructure remain, but its normalization proposal is withdrawn. Gate43 publishes one shared pivot and compares operation-bearing and snapshot-only heads with identical merge bases and final trees, independently verifies final content and ancestry, and reports actual resolver work. After the corrected six-case matrix, the next milestone is broader real-workload three-way merge and conflict-resolution validation; folding or other new merge machinery requires fresh workload evidence.

#### Gate44 layered merge and agent resolution — LANDED (p154)

1. Deterministic merging layers verified operations/chunks, strict recursive JSON object merging, and bounded text merging. JSON arrays, scalar conflicts, delete/edit, malformed input, and duplicate keys fail closed; successful JSON is pretty-printed with a trailing newline.
2. Conflict DTOs expose file kinds and resolution hints. Binary conflicts select a side, regenerate through an explicit workspace, or remain reported; no generic binary semantic merge is claimed.
3. The Python `AgentResolutionLoop` supports merge/report/rebase decisions, per-path choices, verification callbacks, and optional durable reports. Verification failure and report leave the branch unchanged.
4. `rebase-linear-v1` provides durable per-commit conflict progress, single-parent replay, expected-old final CAS, retention, restart, and GC. It accepts only direct single-parent filesystem chains, rejects runtime-snapshot links and merge-commit replay, clears stale `edit_ops`, and requires explicit rewrite permission. Gate44 passes 2/2 with 57 Python tests and focused Rust merge/rebase/authority coverage.

#### Gate45 real-workload final-state matrix — NEXT

1. Enumerate the existing 183 `clean` frozen episodes and all eligible per-path Pi edit sequences without live model calls. Reuse the Gate43 independent-alternative selector, preserve unsupported cases, and keep image/digest/infrastructure failures distinct.
2. Publish each shared pivot once and assert the actual merge-base and final head inputs. Exercise the p154 deterministic layers and record which layer succeeds or conflicts; use snapshot-only final-state merging as the baseline and retain operation metadata only as a measured comparison.
3. Report automatic merges, conflict kinds, agent-resolution outcomes, verification results, resolver interventions, and resolved content, with independent content oracles and exact ancestry. Recheck recovery and GC on a representative subset and retain negative results. Exercise explicit rebase separately from two-parent merge validation.
4. Choose further merge work only from repeated corrected-workload failures or unnecessary resolver work. Folding, rename detection, and structured/AST formats beyond JSON objects are not prerequisites. Natural same-base concurrent-agent trajectories remain a separate evidence gap rather than something this offline matrix can claim to cover.

1. **Fan-in and remote refs — LANDED (p138):** deterministic sequential pairwise merge, durable per-child success/conflict/failure reports, Stop/Continue policies, restart and GC coverage, and remote-tracking ref list/expected-old prune/explicit forget through the authority and CLI.
2. **Notification and client integration — FIRST SDK LANDED (p139):** coalescing long-poll watch with reconnect resync, structured turn/tool fields, capability discovery, a stdlib-only Python SDK, and a three-agent process dogfood. Pi harness migration is landed (p140), including /tree rewind/undo and real extension tests. Automatic boundary detection outside explicit SDK turns and a long-term compatibility contract remain open.
3. **Running-guest merge-back — CLEAN BOUNDARY LANDED (p141):** exact integration commit transfer and CAS application without guest reboot, clean-tree/head and writable-writer refusal, idempotent recovery, and 27 real-VM checks. Arbitrary live-writer/DAX handoff and block-arm support remain open.
4. **Network repository protocol — DIRECT HTTP + TWO-PEER DRAGONFLY LANDED (p142):** immutable indexed AVPA artifacts, missing-object negotiation against the destination index, thin Range transfer, token authentication, non-fast-forward rejection, and object/run-granular resumable verified transfer are implemented. `clone`/`fetch-remote`, exact-commit idempotent `push`, and `pull` (fetch + merge, never an unconditional ref copy) share the authority and Python SDK. The artifact GET path accepts a dfdaemon proxy and stable task-id/scheduling-policy headers; the two-peer cell proves 8,392,408 B of peer traffic against 4,194,305 B of origin traffic on a 12,586,712 B artifact. TLS, per-branch authorization, mid-range resume, and larger-fanout/real-network evidence remain open; TLS and per-branch authorization are deferred rather than Gate39 dependencies.
5. **Better merge automation — REPLAN (p143) + LAYERED MERGE/EDIT OPS (p144) + CUSTOM RESOLUTION/CONTINUE (p145) LANDED:** durable replan preserves only exactly compatible resolutions under expected-old CAS. Changed-subtree decision pruning, bounded Myers text merging, disjoint v4-chunk splicing, and verified AVC3 byte-range operations cover clean content merges with snapshot fallback. Host-workspace Entries carry genuinely new resolved content, and explicit fan-in continue closes durable reports across replan and coordinator/authority recovery. P150 lands precise AVC3 capture and multi-commit operation folding, but the P151/P152 evaluation does not establish a folding benefit or requirement because its pivot commits were duplicated. P152's distinct-position insertion fix remains valid. Gate43 instead measures standard final-state three-way merging from a shared pivot, with operation and snapshot arms over identical inputs. P154 adds strict JSON object merging, file-kind-aware conflict handling, agent merge/report/rebase decisions, and durable linear rebase; Gate45 will validate these on broader real workloads. Further folding, rename detection, structured formats beyond JSON objects, and explicit ours/theirs/union policies remain later candidates whose order depends on corrected workload evidence rather than the withdrawn normalization proposal. These remain optimizations over the P0 conflict protocol, not replacements for it.
6. **Scale and governance — 100-WORKSPACE CONTROL PLANE (p146) + REAL 2/4/8 SANDBOXES (p147) LANDED:** 10/32/100-workspace correctness and local A/B evidence, lazy cold-state loading, two-phase low-lock harvest, per-workspace/dirty resource quotas, and `would_block` backpressure. Roughly 100-workspace control-plane scale is covered with clean+conflicted fan-in, watch/restart/GC, and changed-conflict re-resolution. Bounded lazy-page LRU and real 2/4/8-guest collaboration/recovery/fresh-verification are covered separately, with sampled aggregate RSS. Eager/global hard RSS bounds, 16/32/100 real-sandbox scale, and retention policies remain open. Branch protection and authorization for ref/conflict operations are deferred with the other trust-boundary work.

### 17.5 P2 — optional power features

Implement only when pulled by real users:

- cherry-pick, merge-commit rebase, stash, blame, and full tag semantics (linear single-parent rebase landed at p154);
- Git import/export or a Git remote bridge;
- semantic code merge and LLM-assisted conflict resolution;
- deeper integration between semantic agent-state histories and filesystem history.

These features must not delay real-workload collaboration validation or motivate more sandbox-specific optimizations without a demonstrated repository-level blocker.

### 17.6 Acceptance scenarios

The new repository suite should include at least the following end-to-end cases. At p142, scenarios 1–3 have real-process authority coverage, scenario 4 remains a semantic unit matrix, scenario 5 has layered-store coverage plus real VM integration, scenario 6 has pack crash tests plus fan-in report recovery and process kill/restart coverage rather than every publication-point injection, and scenario 7 has both a host+VM mixed cell and clean live merge-back in the original running guest. Scenario 8 has a three-source partial-success process cell and, at p146, 10/32/100-workspace clean+conflicted fan-in, watch/restart/GC, and control-plane quota evidence; at p147 it also has real 2/4/8-sandbox collaboration, recovery, and sampled-memory evidence. Hard bounded-memory and larger-real-fanout claims remain open. Scenario 9 has direct-HTTP real-process and Python SDK coverage plus a two-peer Dragonfly cell; its TLS, larger-fanout, and real-network performance claims remain open. P145 adds scenario 10 with real process and faux-Pi lifecycle coverage; it is not an external-LLM or mixed-VM claim. Scenario 11 has its p149 representative host matrix and mixed cell, using the existing frozen real-LLM assets offline rather than adding a live-model dependency. Full-corpus replay and natural multi-agent trajectories remain open. P150 adds scenario 12 with exact operation capture and bounded folding. P151/P152's folded/direct experiment is retained as superseded history rather than a valid shared-prefix baseline. Gate43 satisfies the corrected acceptance target: one shared pivot, verified merge-base/heads/final-tree equality, operation-versus-snapshot final-state merging, and exact content/ancestry after recovery and GC. Four supported cases are ready in both arms with zero resolver interventions, two unsupported cases remain, and operation metadata changes no outcome. Gate44 adds layered deterministic merge, agent resolution decisions, and durable linear rebase; Gate45 is the next acceptance target.

1. **Disjoint fan-out:** two agents edit different paths and merge cleanly in either order; the resulting graph contains the expected ancestry.
2. **Conflict lifecycle:** two agents edit one file differently; the client inspects base/ours/theirs, resolves and continues, or aborts with the original target head and tree intact.
3. **Publication race:** two merges based on one expected head race; exactly one CAS succeeds and the loser retries without lost updates or corrupted objects.
4. **Structural and metadata matrix:** delete/edit, add/add, file/directory replacement, rename/rename, mode/uid/gid/xattr, symlink, and hardlink cases have explicit expected outcomes.
5. **Sandbox sibling integration:** parent and two fork children all advance; both children merge back with real parent links and no semantic dependence on copying the winner's files.
6. **Recovery and retention:** reset, revert, branch deletion, restart, torn append, and GC preserve exactly the documented reachable history and optional runtime links.
7. **Deployment and mixed-mode parity:** sandbox-only agents, host-only agents, and a mixed set sharing one repository receive the same commit, diff, merge, and conflict behavior. Host agents require no VMM; sandbox agents retain virtio-fs and optional runtime snapshots; neither side is forced to migrate.
8. **Scale (P1):** many clean branches and some conflicted branches fan in with partial-success reporting, bounded memory, and no cross-agent ref or GC interference.
9. **Network distribution (P1):** independent authorities clone an exact history, fetch only missing objects, publish pushes with expected-old/fast-forward checks, reject stale or unauthenticated updates, recover after interruption/restart, and retain the complete DAG through GC. Pull publishes clean merges and preserves durable conflicts without moving the target head. The same immutable artifact works through direct HTTP and a Dragonfly proxy; both are certified at p142, with only two peers rather than a production-fanout claim.
10. **Agent-resolved collaboration (P1):** several agents integrate disjoint and conflicting edits; a resolver publishes genuinely new custom content, stale plans retain only compatible resolutions, and a fresh coordinator closes the same durable fan-in report after authority and coordinator process deaths. Exact content, ancestry, resolver provenance, idempotent replay, and GC/restart hold. P145 covers this with SDK processes and faux-provider Pi AgentSessions; automatic model-driven resolution quality and mixed-VM coverage are separate claims.
11. **Real-LLM workload validation (P1, next):** selected `clean` frozen SWE-bench episodes replay through real Rust workspaces with session/turn/tool provenance and exact content checks. Derived fan-out/fan-in cases cover the observed disjoint, overlap, delete/edit, rename, and multi-turn shapes; every report distinguishes real model edits from synthetic branch topology. Merge ancestry, publication races, replan/continue, crash recovery, and GC remain correct on the frozen integration subset. The output includes conflict/automation/resolution and cost measurements that determine the next merge-automation implementation. No live model, TLS, or per-branch ACL is required, and no natural multi-agent-trajectory or live task-success claim is made. P149 covers this scenario for the frozen four-episode host matrix and one three-guest mixed cell, not the full corpus or a natural multi-agent trajectory.
12. **Operation capture and folding (P150):** original Pi edits persist byte-exact AVC3 operations only when unique pre-image replacements, non-overlap, caps, and post-image replay hold. Bounded direct single-parent chains fold disjoint and insertion/deletion edits, neutral commits survive, and missing/tampered/merge links fail closed without changing history. Five real edit commits produce 8 operations with zero fallback, while DTO persistence, recovery, GC, and mixed materialization hold. P151 completes that baseline for scikit-learn-11310 and sympy-21847: both produce `both_modified` conflicts under folding and direct-only, so no improvement is claimed. P152 fixes overly broad insertion handling and expands the fixed real candidate corpus, but the Gate42 shared-pivot interpretation is withdrawn because its pivot commits were duplicated. Gate43 supersedes that experiment with one shared pivot commit and operation/snapshot arms over identical final-state inputs. All four supported cases merge automatically in both arms with zero resolver interventions, and operation metadata changes no outcome. Subsequent acceptance must broaden corrected real-workload three-way merge and conflict-resolution evidence rather than assuming folding helps.
13. **Layered merge, agent resolution, and explicit rebase (p154):** strict JSON objects merge by key while arrays, scalar conflicts, duplicate keys, and delete/edit fail closed; text/binary/json conflict metadata drives explicit agent decisions. Binary content is selected or regenerated rather than semantically guessed. Agent verification failure/report leaves the branch unchanged. Linear rebase replays direct filesystem commits with durable conflict progress, clears stale operations, retains old heads, and publishes only through final expected-old CAS; runtime snapshots, merge commits, nested rebase, and implicit shared-history rewriting are refused. Gate44 covers 57 Python tests and focused Rust semantics, not LLM resolution quality or full-corpus coverage.

### 17.7 Practical reuse map

- Treat legacy C++ `CommitData`, parent traversal, and daemon merge flow as **read-only semantic and compatibility references**. Do not extend `src/cas/` or use it as the future host product path; every new implementation artifact belongs to the Rust stack.
- Reuse Rust `tree_delta`, sparse Merkle walking, WorkingTree COW, pack durability, compression, indexes, GC, and pins as the optimized implementation base.
- Reuse or reimplement semantic agent-state provenance in Rust rather than creating a separate versioning universe or adding a new C++ dependency.
- Keep the existing nydusd/virtio-fs/DAX/notify path as the sandbox workspace foundation. Keep memsnap capture/land and atomic FS+runtime pairing as optional `runtime_snapshot_ref` producers and restore accelerators.
- Use `HostWorkspace` for explicit host directory materialize/harvest and `agentvfs-repo` for the external control surface. Both share `Repository`/`Workspace`; a transparent host filesystem adapter, if pulled by usage, must reuse the same core rather than creating another version-control implementation.
- Reuse `benchmarks/trajectory-gen` sessions, frozen steps, fidelity classes, and image/fixture plumbing for Gate39. The new component is an offline Repository/authority collaboration adapter and evaluator, not another trajectory generator or a second replay format. The existing agent-state checkpoint/fork/rollback annotations remain useful regression workloads but do not provide turn/tool commit semantics.
- Keep one backend per mounted sandbox workspace and one live writer per store. The resident Rust authority sits above deployment adapters; sandbox child stores and the integration store join through closure transfer rather than distributed writes into `PackStore`.

The architectural test for every subsequent change is simple: **does it improve agents' ability to create, inspect, publish, integrate, and recover versions in sandbox, host, and mixed deployments without requiring a runtime migration?** Sandbox optimizations remain valuable when they serve that goal or protect existing regressions, but they are no longer the default definition of progress.

## References

Active implementation: `src/agentvfs/`, `src/vendor/nydus/`, `src/vendor/rust-vmm/`, `thirdparty/firecracker/`, and `benchmarks/agent-state/kernel-dax/`. Legacy reference only: `src/cas/`. Design and evidence: `docs/design/agent-state-as-a-file.md`, `docs/roadmap.md`, `docs/superpowers/specs/`, `scripts/`, and `out/`.

External references: [virtio-fs specification](https://github.com/oasis-tcs/virtio-spec/blob/master/device-types/fs/description.tex), [Linux virtio-fs documentation](https://www.kernel.org/doc/html/latest/filesystems/virtiofs.html), and [fuse-backend-rs](https://github.com/cloud-hypervisor/fuse-backend-rs).
