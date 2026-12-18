# Pando — the explore-branch system record

**Pando** (formerly **AgentVFS**; code, crate, knob, and path identifiers keep the `agentvfs` spelling) is a writable, branchable, checkpointable filesystem built on content-addressed state. Its primary direction is **multi-agent collaborative version control**, with or without a sandbox. Sandbox fork and memory snapshots are optional acceleration and execution-state capabilities, not the repository model itself.

This file is the branch's concise design and evidence record. It preserves the section numbering used by older specs and scripts. Per-phase designs remain in `docs/superpowers/specs/`, gate and spike evidence in `scripts/` and `out/`, and benchmark details in `benchmarks/agent-state/`. The original detailed history is available in git history; this record no longer duplicates every incident, knob, and matrix generation.

- Branch: `explore`, through p162 (2026-12-15).
- Active implementation: **Rust only** (`src/agentvfs/` plus the Rust vendored/VMM integration it requires). The C++ tree (`src/cas/`) is a legacy implementation used only for historical, format, and semantic reference; it receives no new collaboration features and is not the future host product path.
- **Current state and next priority:** p156 completes the requested collaboration semantics (unified `WorkspaceSession`, rename-aware merge, verified AST/ZIP plugins, JSON policies, binary handling, runtime bundles and recapture); p157 hardens protocol versions, cross-format bundles and prepare/CAS/adopt recovery; p158 adds automatic Host/API commit boundaries; p159 reduces fan-in, pack and authority fixed costs; p160 attaches lazy CAS bases at VFS restore; p161 skips duplicate RAFS path walks on base hits; p162 adds an uncompressed-store capture dedup cache and records density and AgentENV comparisons. Detailed outcomes, limits and superseded experiments are in the §6.10 ledger. The next engineering priority is the thin **Rust Sandbox Runtime** architecture and phased plan in §18, targeting measured lifecycle and memory bottlenecks. Long-term compatibility contracts and deployment trust controls remain required after or alongside the runtime API freeze; TLS and per-branch ACLs remain mandatory before any untrusted deployment. Transparent host POSIX, less restrictive live-writer handoff, aggregate memory bounds, larger real-sandbox/network scale, and real full-corpus or natural multi-agent evidence remain open, pulled by usage. Multi-commit folding, merge-commit rebase, and additional structured formats are optional later work, not prerequisites.
- **p162 evidence boundary:** capture dedup is a bounded 32-entry per-hasher cache for byte-identical pages in uncompressed deferred captures; sampled fingerprints select candidates, but full-page comparison is mandatory, misses retain distinct arena spans, and compressed stores keep the original path. The measured 131.38→56.55 ms (-57.0%) ABBA result is a synthetic 512 MiB memfd deferred split on an uncompressed (store version 2) store; compressed stores are unmeasured. A 128 MiB all-unique workload costs 3.6% more, and real-KVM 256 MiB patterned-page reset reduces `live_hash` by 4.7%/8.0%/6.7% at c1/c2/c3 with replay and RC checks green, without establishing end-to-end rollback improvement. An earlier 389 ms capture / 532 ms pause figure has no retained raw sample and is not used; retained 512 MiB split timings assign 102–119 ms to `hash_walk`. The retained p162 full run records 1,262 Rust tests; the retained clippy log contains 117 warnings without the standard `-D warnings` invocation, so p162 clippy cleanliness requires a rerun. Pando live 2/4/8-child fanout peaks at 5.77/6.87/9.37 GB total PSS (decimal GB, live 50 ms samples; includes nydusd and memsnap; 4/6/10 Firecracker processes). AgentENV v0.2.6 peaks at 1.61/2.79/5.18 GB in recorded Firecracker-only totals that omit its server and uvm-ublk-daemon processes, so the 3.59x/2.46x/1.81x ratios are not same-scope total PSS. Warm prepare (AgentENV 0.73–0.98 s versus Pando 11.95–13.70 s) compares different scopes: Pando includes daemon/VM boot plus a prepare-time Full baseline snapshot and split, while AgentENV is a cold-create request to an already-running server with server/ublk lifecycle outside the timer. Restore-mode rollback is 220–303 ms versus Pando 502–724 ms; Pando's default drained in-place rollback is 56.8–66.7 ms same replay cell. Fanout f1/f2 ranges show no universal fork winner. Evidence is under `/mnt/disk/pando-sandbox-opt/`.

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
8. **Rust is the sole implementation target.** All new design and implementation work lands in Rust. C++ remains legacy reference material only. The collaboration layer built on CAS, refs, fork, and rollback—commit DAGs, merges, conflict resolution, and safe concurrent ref updates—is implemented in Rust.
9. **Sandboxed and non-sandboxed agents are both first-class participants.** Existing virtio-fs/nydusd/DAX/notify/memsnap capabilities remain central to sandbox workspaces, and the Rust host workspace serves agents without sandboxes. Neither group should be forced into the other's runtime, and mixed collaboration is a required end state.

## 2. Architecture (as it stands)

```text
                       Active Rust foundation
  WorkingTree COW · tree delta · BLAKE3 blob/tree/attrs/chunk objects
  append-only PackStore · crash-safe refs · compression · indexes · GC/pins
  incremental Merkle commit · optional paired CAS memory/device snapshots
                                   │
                 shared Rust Repository semantics (landed)
                  Repository · Workspace · WorkspaceSession
                 ┌─────────────────┴─────────────────┐
                 ▼                                   ▼
      Sandbox Workspace                       Host Workspace
      (first-class)                           (Rust surface)
      guest agents                            host agents
        │ virtio-fs / FUSE                      │ Repository API / HostWorkspace
        ▼                                       ▼
      vendored nydusd + AgentVfs               Rust workspace implementation
        ├─ RafsSuper lazy base                   (no C++ dependency, no VMM required)
        ├─ one mounted branch per backend
        ├─ layered fork-child stores
        └─ optional DAX/notify/memsnap/UFFD
                 ▲
                 │ lifecycle, process, socket, UFFD and lease ownership
        thin Rust Sandbox Runtime (target, §18)
                 └─ calls Repository/authority semantics; does not re-implement merge
```

The existing virtio-fs/nydusd path is not a legacy fallback: it is a first-class workspace environment. The non-sandbox path is likewise Rust, through a Repository API and, where ordinary POSIX access is required, the explicit materialize/harvest `HostWorkspace`; a transparent host filesystem adapter remains future work. The legacy C++ implementation contains earlier commit and merge prototypes that may inform Rust design and format compatibility, but it is not a deployment target and receives no new features.

Resolution is WorkingTree delta (including tombstones) → WorkingTree base → immutable base. Base reads are lazy; writes copy up into the overlay and land in CAS. The sandbox path switches one mounted branch or creates layered fork children; Repository coordinates sandbox, host, and mixed deployments, and the thin Runtime adds sandbox lifecycle and process ownership.

### Storage and durability

- **Tier 1 — Visible:** writes update staged state and the working view.
- **Tier 2 — Durable bytes:** guest `fsync` persists pack data, but does not create a version. `AGENTVFS_DEFER_FSYNC_MS=50` is the recorded default, allowing a bounded durability window.
- **Tier 3 — Committed:** checkpoint serializes a locked tree snapshot and atomically publishes a versioned commit ref naming that tree and its parents. External image/root interfaces retain tree-hash semantics; legacy bare-tree refs migrate to canonical commit identities before new ancestry or merge publication.

Pack records are length-prefixed and checksummed. Recovery keeps the last complete data-before-metadata prefix and truncates torn tails. Large files use deduplicated chunks and manifests. Compressed stores are the default for new stores; indexes and metadata compaction bound reopen and append costs. GC must retain every live ref and every object reachable from pins and paired memory anchors.

### Runtime pairing

When runtime capture is enabled, quiescence binds RAM/device state and the filesystem to one instant. Live capture hashes and deduplicates in the pause window, then lands store mutation after resume; lineage advances only after LANDED. Sparse parent-linked memory manifests are bounded by periodic dense flattening and fail closed on missing parents, cycles, or excessive depth.

This pairing is a strength to preserve for sandbox workspaces. It is not a requirement for host-only commits, and runtime memory is not a candidate for three-way merge. Runtime lifecycle ownership and the exact checkpoint transaction are specified in §18.

## 3. Research question and value claim

The original systems question was whether a running sandbox could fork in milliseconds and near-zero bytes by combining a writable CAS filesystem with content-addressed memory snapshots. The gates answered that question affirmatively within the recorded workloads: checkpoint, rollback, and fork scale with divergence rather than rootfs size, and lazy restore reduces resume cost and physical storage.

The current product question is broader:

> Can one Rust repository substrate give multiple agents Git-like isolated workspaces, inspectable history, atomic publication, merge/conflict workflows, and cross-store synchronization, whether each agent runs inside a sandbox, directly on a host, or in a mixed deployment?

The present answer is that the repository and workspace substrate is in place: Rust provides the storage, merge/conflict, protocol-hardening, automatic-boundary, and host-workspace surfaces, and the sandbox technology remains a first-class path. The next gap is composition and ownership of sandbox lifecycle in a thin Rust Runtime (§18), together with the measured prepare/restore and memory-density bottlenecks and the deployment trust controls required before untrusted exposure.

## 4. Verified platform facts

- RAFS provides immutable, lazily fetched base content; nydusd supplies transport and blob access. Pando owns mutable state.
- virtio-fs supports the required FUSE path but not a stock host-initiated notification queue. The explore branch therefore carries a negotiated vendor notify channel, with TTL invalidation as the correctness backstop.
- Firecracker required a host-side virtio-fs frontend and snapshot/dirty-log changes in the pinned fork. QEMU support remains as a regression path.
- Guest dirty-page accounting must include both KVM and the vhost-user backend `LOG_SHMFD` region; otherwise dirty-restricted memory snapshots are not restore-sound.
- Rollback under live guests requires explicit cache and open-handle semantics. The current fs arm uses drained in-place rollback by default; restore remains available for comparison and recovery.

The detailed platform evidence and negative results are in the phase specs under `docs/superpowers/specs/`. Runtime lifecycle facts, process topology, and measurements are in §18.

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

### 6.10 Phase and gate ledger (p108–p162)

| Phase | Landed outcome | Exit evidence, limits, and superseded notes |
|---|---|---|
| p108–p130 | Parallel memory land, earlier triggers, branch-deletion tombstones, GC pins/memory anchors, incremental Merkle; threaded/family serve, compression default, notify/ATTR_UPDATE; drained fs in-place rollback, lazy invalidation, readdir cache; sparse rollback/manifests, reuse overlays, release-less DAX opens. | Gate series records. Optional children indexes, family hints, and sibling echo stayed off on end-to-end evidence. |
| p131 | Versioned Commit DAG with parents/provenance, typed refs, expected-old CAS, deterministic legacy-tree migration, exact reset, v5 state blobs, commit-aware GC. | Rust suites green; legacy tree hashes remain external semantics and same-tree checkpoints reuse commits. |
| p132 | Deterministic merge-base, three-way merge, semantic metadata/structural conflicts, durable `mplan`, resolution/abort, two-parent merges, prepared-commit recovery. | Rust suites green; whole-file conflicts remained acceptable in P0. |
| p133 | Cross-store closure export/import, direct commit fetch, transfer pins, layered ownership, two-child/advancing-parent merge. | Filesystem-only transfer rejects runtime-linked commits loudly; MemStore transfer was separate work later landed via AVPB. |
| p134 | RAFS-free `Repository` extracted; `AgentVfs` retains mounted-view duties; stale-view rejection; host/sandbox/mixed parity. | `gate30-repository-semantics.sh` initial cells pass and enter Rust CI; no VMM required. |
| p135 | Workspace create/attach/refresh, zero-write diff, DAG log/show, provenance, pending-delta GC refusal. | Gate30 adds workspace/inspection cells. |
| p136 | Reset versus revert versus path-scoped restore, durable `history/` retention refs, explicit forget, forward revert DAGs. | Rust suites green; time/TTL retention remains policy work. |
| p137 | `writer.lock` exclusion before recovery, cross-compaction lock carry, live-workspace GC refusal, `agentvfs-repo` authority, `HostWorkspace` materialize/harvest, `gate31-repository-process` and mixed sandbox gate. | Gate31 process 3/3 including real fusedev smoke; gate31 mixed 28/28 with two real Firecracker/KVM cold starts; no conflict-resolution, scale, or live merge-back claim there. |
| p138 | Durable sequential fan-in with per-source reports, Stop/Continue, remote-ref list/prune/forget, ref-mutation lock separation. | Gate32 5/5; single-authority operations, not a multi-writer report protocol. |
| p139 | Resumable long-poll `watch`, AVC2 structured turn/tool metadata, capability discovery, stdlib Python SDK and three-agent dogfood. | Gate33 4/4; intermediate changes coalesce, clients resync from returned head. |
| p140 | Pi extension migrated to authority backend with nonempty-root bootstrap, watch/fan-in, reset/restore; legacy fallback retained. | Gate34 3/3 including `/tree` restore/undo and authority restart. |
| p141 | fs-arm `merge-back` of an exact integration commit into one running guest; dirty/stale/writable-DAX/deferred-scratch refusal; read-only fd/process continuity; NotifySink apply-ack and retry. | Gate35 27/27 in a real Firecracker/KVM guest; clean-boundary operation only. |
| p142 | Indexed `AVPA0001` artifacts, direct-HTTP/two-peer Dragonfly transfer, authenticated mutable refs/push, thin Range import with retry, clone/fetch/pull. | Gate8 P142 cell 2/2 on 12,586,712 B: 4,194,305 B origin body versus 8,392,408 B `REMOTE_PEER`; loopback; no TLS, per-branch auth, mid-range resume, or larger-fanout claim. |
| p143 | `merge-replan` pins the old source, replans against current target head, reuses only exactly compatible resolutions, preserves expected-old CAS. | Gate33 5/5 including kill -9/restart and GC; source pins and resolution reuse tested. |
| p144 | Changed-subtree decision pruning, bounded Myers text, v4 disjoint chunk splicing, verified atomic AVC3 edit operations and bidirectional v3/v4 fetch. | Gate44 2/2 with 57 Python SDK/real-sidecar tests and focused Rust coverage; fixed chunks, no CDC, multi-commit folding deferred. |
| p145 | Workspace-backed custom resolutions, read-only merge status, explicit `fan-in-continue`, stdlib `IntegrationCoordinator`. | Gate36 5/5, gate34 3/3, 50 Python tests and four Pi tests; full suite passed sequentially; crash between replacement report and old-plan abort needs manual cleanup. |
| p146 | Lazy cold workspaces, two-phase low-lock harvest, `poll` accept, `ResourceLimits` quotas, 100-workspace clean+conflicted fan-in. | Gate37 4/4, 56 Python tests; local A/B 100-workspace create ~2.03→0.40 s, cold attach ~2.03 s→21 ms; control-plane limits are not RSS bounds or tenant security. |
| p147 | Per-tree page-count-bounded lazy LRU cache; gate38 starts 2/4/8 independent child stores, nydusd, Firecracker/KVM guests; guest SIGKILL recovery, authority kill -9 continue. | Gate38 2/2; final 8-guest phase ~2.43 s, 50 ms sampled aggregate RSS peak ~1.526 GB (1.42 GiB), local only; no 100-sandbox or hard-RSS claim. |
| p148 | Gate39 offline host replay of one real-LLM episode with provenance, derived A/B/C fan-in, conflict recovery; 183-clean-episode census. | Gate39 4/4: 401/401 steps, 12/12 tool-error classes, 9 heads, 10,230 fresh paths; no full-corpus or mixed-sandbox-scale claim. |
| p149 | Gate40 four-episode host matrix, folding-chain analysis, real-effect three-guest mixed cell. | Gate40 5/5: 1,771/1,771 steps, 31,856 paths, 9/12 sources auto-integrate; derived topologies, not natural multi-agent evidence. |
| p150 | Precise AVC3 capture from real Pi edits; bounded direct single-parent multi-commit folding with per-link replay; neutral commits accepted, bad links fail closed. | Gate41 5/5: 1,131/1,131 steps, 8 operations across 5 commits, zero fallback; no independent automatic-merge improvement yet. |
| p151–p153 | Gate42 folded/direct comparison (p151) attempted real pivot chains; p152 fixed distinct-position insertion conflicts but its shared-pivot interpretation was withdrawn because pivots were republished as different commits. Gate43 corrects topology: one shared pivot, same merge-base and byte-identical final trees for operation and snapshot arms. | Gate42 and the log-preserving normalization milestone are superseded (`out/gate42-operation-merge-evaluation-final-r2/`, `-r3/`). Gate43 3/3 (`out/gate43-shared-pivot-merge-final-r2/`): four supported cases ready in both arms with zero resolver interventions, two unsupported cases visible, operation metadata changes no outcome, Django-16667 merges via final-state fallback despite operation-oracle conflict. |
| p154 | Gate44 layered deterministic merge: strict recursive JSON objects, conflict `file_kind`/hints, binary select/regenerate/report, Python `AgentResolutionLoop`, durable linear `rbase` rebase. | Gate44 2/2, 57 Python tests; rebase accepts direct single-parent filesystem chains only, rejects runtime links and merge-commit chains, clears stale operations; no LLM-quality or generic binary merge claim. |
| p155 | Gate45 real layered validation: agent-selected two-parent text merge, single-parent rebase with retained history, deterministic Python compile/agent regeneration. | Gate45 3/3 with SIGKILL recovery, GC, fresh materialization; JSON has no eligible real alternative pair; derived single-agent episode without full replay. |
| p156 | Gate46 unified `WorkspaceSession` prepare→publish→adopt→recover, rename-aware merge with persistent inode origins, AST/ZIP plugins, versioned JSON policies, AVC4 and streaming layered FS+Mem AVPB bundles, merge-time runtime selection, recapture. | Gate46 all checks pass; gate35 27/27, gate31 mixed 28/28; `gate9d` D2 eager-restore hits a guest kernel panic matching the pre-P131 recorded failure class, so no new D2 pass is claimed. |
| p157 | Gate47 golden legacy records, unknown-version fail-closed checks, bundle round-trips across store formats 2/3/4/5, prepare/CAS/adopt kill -9 recovery, 25 repeated concurrent rollbacks. | Gate47 passes with SDK, full Rust suite, clippy; compatibility hardening matrix, not a permanent protocol promise; no TLS/ACL or RAM merge. |
| p158 | Gate48 legacy-compatible `Turn` plus session/tool-call boundaries using durable prepare→publish→adopt, `AutoCommitSession` idle debounce with flush/close, drift continuation, kill -9 recovery. | Gate48 passes with ten dogfood repeats; scope is authority Host/API sessions, no new sandbox checkpoint protocol, and in-flight publication is not transactional rollback. |
| p159 | Fan-in uses 256 stable shards and shared clean/report gates; pack fsync releases `pending` during I/O; report writes avoid full-body hashes/unchanged pointer roundtrips; Unix authority caps 1024 connections and reaps empty idle after 600 s. | 1,258 Rust and 69 Python tests, clippy, gate38 2/4/8 KVM. Four concurrent fan-ins 223.3→162.2 ms (-27.3%); one 128-source fan-in 4485 versus 4470 ms (no material change); cold open 8.72 ms at 3000 and 19.10 ms at 5000 commits. C++ unchanged. Evidence under `/mnt/disk/pando-next-opt2/results/`. |
| p160 | VFS mount and device-state restore attach lazy CAS bases; tree pages load on demand while full serialization stays fail-closed; lazy I/O errors propagate; hardlink groups materialize for group operations; DAX scratch and zero-change commits preserved. | 1,260 Rust tests and clippy; gate38 2/4/8 and stock-kernel AutomationBench reset/fanout pass. Eight alternating nydusd starts on one committed store: 10.14→5.82 ms ready median (-42.6%), 13.85→12.65 MiB ready RSS median (-8.7%); small end-to-end runs give no stable latency claim. Evidence under `/mnt/disk/pando-sandbox-opt/`. |
| p161 | Base lookup retains the parent RAFS location; locked revalidation still checks WorkingTree entries, opaque dirs, deletion, and moved parents, but skips the duplicate immutable path walk when the parent location is unchanged. | 1,261 Rust tests and clippy; gate38 2/4/8 and stock-kernel reset/rollback pass. Two paired stock-kernel fanout runs reduce mean lookup serve time 6.6%/39.5%, median 17.98→13.63 us (-24.2%); wall medians 29.6→29.9 s and fork means 1225.3→1226.3 ms; no end-to-end latency claim. Evidence under `/mnt/disk/pando-sandbox-opt/`. |
| p162 | Uncompressed deferred capture uses a bounded 32-entry per-hasher cache for byte-identical pages; sampled fingerprint selection requires full-page comparison; misses keep distinct arena spans; compressed stores keep the original path. | 1,262 Rust tests recorded; retained clippy log shows 117 warnings without `-D warnings` (rerun required). Synthetic uncompressed memfd ABBA 131.38→56.55 ms (-57.0%), all-unique +3.6%, real-KVM `live_hash` -4.7%/-8.0%/-6.7%, no end-to-end rollback improvement; density and AgentENV comparison caveats are in the front-matter evidence boundary. Evidence under `/mnt/disk/pando-sandbox-opt/p162-ab2/`, `p162-mem-big-ab/`, `p162-density-pool2-n*/`, and `agentenv-cells*/`. |

## 7. The agent-state benchmark harness

### 7.1 Shared workload environment

The harness replays frozen trajectories with the same steps and return-code validation on every arm. The standard envelope is 2 CPU / 4 GiB / no swap / no network; later desktop and fanout families widen RAM as documented. Checkpoints occur at quiescent boundaries, and probes validate both filesystem and, where applicable, runtime continuity. Small effects require interleaved ABBA runs; single shared-host cells are not reliable evidence for small differences. Cross-adapter comparisons must state process scope and prepare/restore boundaries; §18.3 records the known scope differences.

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

This file intentionally no longer duplicates every environment variable and its flip history. §18.4 moves runtime knobs into a typed configuration boundary.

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

- v30 recorded 112/112 cells and 15.0 GB versus 296.3 GB for the compared AgentENV storage configuration; v31/v32 retained 112/112 after the reclaim fix and shared DAX cache.
- p130's fs-arm certification column passed 48/48 against frozen budgets.

Early cross-baseline numbers are retained in git history. They should not be compared directly with later release-only, cumulative-store, dirty-log, or AgentENV-version configurations without the original run metadata. The same rule applies to scoped p162 prepare/PSS comparisons (§18.3).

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

These episodes are real **single-agent** trajectories, generally at different repository base commits. They are not a ready-made natural multi-agent collaboration corpus. Derived fan-out/fan-in results must not be presented as naturally recorded multi-agent behavior.

The p148 census covers the 183 `clean` episodes (168 DeepSeek and 15 Qwen): 3,268 exec, 63,281 write, and 847 edit steps; 2,541 per-episode non-generated project effect paths; 49 same-path full-write version sets across 12 episodes; 99 episode/path instances with multiple session effects; and 9 instances with the same-path versions plus two independent effects needed by the first derived A/B/C shape. Only two exec command token sequences contain `mv`, and the fanotify tracer omits rename events, so neither a filesystem rename rate nor a decision to deprioritize rename support can be inferred from that token count.

Generation, fidelity, freeze, fixture, and matrix commands live in each family's `benchmarks/*-gen/` or `benchmarks/trajectory-gen/` documentation. Frozen datasets and images are external artifacts; fixture edits require the corresponding repack step.

## 10. Failure conditions

The original central sandbox claim did not hit its fatal conditions: working sandbox fork exists on two VMM paths, atomic capture has a quiescence protocol, and fork cost does not scale with full rootfs size.

Serious narrowings were recorded and addressed, including readdir cost, rollback visibility, unregistered memory mappers, full-private-RAM copies, stale inherited pages, no-writeback staged size, DAX reclaim, and live-view write visibility. Remaining open items are in §13. A passing sandbox gate must not be presented as evidence for unimplemented repository collaboration semantics or for future runtime phases that have not run.

## 11. Non-goals

- A distributed, multi-writer POSIX filesystem with transparent shared-writer coherence.
- Block-level COW as the repository abstraction.
- A custom guest driver when virtio-fs can carry the required operations.
- Mandatory VMM or memory snapshots for host-only agents, or mandatory removal of an agent's existing sandbox to participate in collaboration.
- Merging RAM images as if they were filesystem trees.
- New feature development on the legacy C++ implementation, or treating its host adapters as the future non-sandbox product path.
- A host-only rollout that defers sandbox collaboration until the end. Existing virtio-fs sandbox integration is a required validation environment.

Multiple guest branches inside one backend are not required for the target design: one backend can represent one workspace, while the Rust repository control plane coordinates many sandbox, host, and mixed workspaces. The thin Runtime in §18 also avoids new repository semantics, new storage formats, an async framework, or per-sandbox supervisor daemons.

## 12. Threat model

The backend parses guest-controlled FUSE messages on the host. The intended boundary is one backend per VM, Rust on the parse path, fuzzed deserializers, seccomp/namespace confinement, and authenticated control operations with branch isolation. The current API socket's file permissions are not a complete same-UID authentication or multi-tenant authorization model. Threat-model hardening remains a product requirement, especially once agents can push refs or resolve other agents' conflicts. For the current trusted, single-user local workload validation, TLS and per-branch ACLs are deferred rather than next-phase deliverables; they remain mandatory before any untrusted deployment. The existing HTTP listener remains a trusted-network research surface and must not be exposed to an untrusted deployment on that basis. Any future Runtime control socket inherits these constraints: mode 0600 and same-UID trust are not authentication.

## 13. What remains open

### Collaboration and repository gaps

- **Next priority:** build the thin Rust Sandbox Runtime (§18) on the landed p156–p158 substrate. Long-term compatibility contracts and deployment trust controls follow or accompany the runtime API freeze; transparent host POSIX, less restrictive live-writer handoff, aggregate memory bounds, and larger sandbox/network scale remain pulled by usage. TLS and per-branch ACLs remain mandatory before untrusted deployment.
- Landed collaboration surface: p140 provides the Pi authority backend with legacy fallback; p141 adds clean-boundary running-guest merge-back where dirty state, stale heads, writable FUSE handles, writable DAX, and deferred scratch must resolve or close first (block arm excluded; less restrictive running-writer handoff open); p156 unifies `WorkspaceSession`, rename-aware merge, verified AST/ZIP plugins, JSON policies, binary handling, deterministic reports, and faithful AVPB FS+Mem runtime bundles with exact tree/VMM pairing (RAM is never three-way merged); p158 adds automatic turn/tool-call and idle-quiesce boundaries for authority Host/API sessions while in-flight publication is not transactional rollback. Runtime-linked commits transfer through cross-store-format version-checked FS+Mem bundles; filesystem-only transfer continues to reject runtime-linked commits loudly. Persistent subscriptions, scale, and authorization remain open; a crash between replacement-report publication and old-plan abort can leave an old pointer requiring manual cleanup, with no garbage-plan ownership sweep.
- Merge evidence and limits: p142 lands authenticated direct-HTTP clone/fetch/push/pull, indexed thin-object ranges, object/run-granular retry, and two-peer Dragonfly distribution; TLS, per-branch authorization, mid-range resume, larger-fanout and real-network performance evidence, and a long-term compatibility contract remain open. Gate43's corrected shared-pivot evaluation shows operation metadata changes no outcome, and the P151/P152 folded/direct experiment is superseded (p152's distinct-position insertion fix remains valid). Multi-commit folding, merge-commit rebase, and structured formats beyond JSON objects are optional later candidates pending workload evidence. Full-corpus replay, natural same-base concurrent-agent traces, and rename-event capture remain open; the next merge evidence must measure real three-way merge outcomes and resolver work on corrected topologies rather than add folding machinery.
- Host surface and protocol: explicit materialize/harvest, not transparent POSIX. Deeper lazy workspace instantiation and a compatibility-stable versioned protocol remain open. The authority protocol has capability discovery and a Python SDK, but it is still a v1 integration surface, not a long-term compatibility promise. The legacy C++ merge is reference material only; its missing resolution workflow and incomplete metadata comparison (`uid/gid/attrs` in `same_entry`) must not be carried into the Rust design.
- Runtime and measurement gaps: prepare/restore decomposition (daemon/VM boot, baseline snapshot, split, server infrastructure); parent VM full materialization; child private-page/PSS accounting across full process trees (nydusd, memsnap, AgentENV server/ublk); repeated `MemStore::open` on lifecycle paths; serial Python watcher `post_verb`; shared-page strategy as separate later design; compressed-store p162 dedup unmeasured; unretained 389/532 ms baseline dropped; full-scope AgentENV measurement and explicit restore-versus-in-place labels.

### Engineering residuals

- Cross-host byte paths are tested, but recorded network latencies are primarily loopback-stamped.
- Threat-model hardening is declared rather than fully gated. The authority socket is mode 0600, but same-UID callers are trusted; peer-credential authorization and per-branch permissions are not implemented.
- P146 moves host file-content reads outside the repository control lock and revalidates before apply; large-directory streaming and further critical-section reduction remain future work. Materialization fails loudly when the current user cannot preserve recorded ownership rather than silently changing uid/gid.
- The p32/p41 resume over-sleep anomaly and intermittent unit-test flakes remain watch items. P145 full-suite verification hit an unrelated DAX mount `EINVAL`, an existing live-pin refusal, and a post-test `control` process hang in different runs; the exact DAX case passed 20 sequential plus 40 concurrent repeats and the live-pin case passed 20 repeats, so these remain concurrency/flake watch items rather than claimed regressions or fixed root causes.
- A marked-hardlink GETATTR path can still scan a large tree; the shared DAX cache has manual GC. Historical optional optimizations remain opt-in or parked where their measurements did not justify default enablement.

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
bash scripts/gate45-layered-workload.sh
bash scripts/gate46-collaboration-completion.sh
bash scripts/gate47-protocol-hardening.sh
bash scripts/gate48-automatic-commit-boundary.sh
cargo test -p agentvfs --locked --test merge_repository
python3 benchmarks/agent-state/fc_checkpoint_test.py
```

`gate31-repository-process.sh` includes the real fusedev smoke when `/dev/fuse` and the fixture are available; an environmental skip is reported explicitly. `gate33` also runs the P142 two-authority network process cell and two-sidecar Python network dogfood. Focused P143–P145 cells remain in their test targets and git history; the full suites are covered by `gate33`/`gate34`/`gate36` and the workspace tests. `gate41` is retained as the superseded folded/direct experiment driver; `gate42` is historical evidence under `out/`.

**Mixed KVM certification:** this requires KVM plus the `/tmp/p0` fixture:

```bash
bash scripts/gate31-mixed-sandbox.sh
bash scripts/gate35-live-merge-back.sh
bash scripts/gate9d-fc-memcow.sh
bash scripts/gate9c-firecracker.sh
bash scripts/gate9e-fc-crosshost.sh
```

A passing process gate alone does not complete the mixed milestone. The mixed gate is a semantic cold-start scenario, not a performance matrix. Gate35 is the separate running-guest certification: it applies an exact merge commit without rebooting, proves dirty/stale refusal and read-only continuity, and reopens the store for recovery/GC. Its successful apply requires a clean tree with no writable FUSE handles or writable/dirty DAX state. Guest visibility may use the TTL backstop; merge-back's NotifySink invalidation/apply-ack and writable-DAX/deferred-scratch matrix have direct Rust integration coverage. `gate9c`/`gate9e` cover Firecracker DEVICE_STATE negotiation failures, snapshot-load clean exits, fork multi-child parent stores, and cross-host fetch/serve regressions.

**Matrix and single cells:**

```bash
OUT=/mnt/disk/tmp/p14-gate-vN bash scripts/gate14-agent-state-matrix.sh
cd benchmarks/agent-state
python3 harness.py --adapter <arm> --instance <iid> --shape linear --out-dir <dir>
```

Use `scripts/gate24-block-hybrid.sh` through `gate29-automationbench-matrix.sh` for older block and family regressions, and `scripts/spike/` for focused continuity, rollback, DAX, visibility, and cross-host checks. Each script header records its environment and budgets. Runtime contract, lifecycle, fault-injection, compatibility, and ABBA performance commands are added as §18 phases land; no §18 phase is recorded as passed yet.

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

Pando's next milestone is the thin Rust Sandbox Runtime (§18), integrating the landed collaboration substrate into one lifecycle and consistency plane while removing duplicated orchestration and measuring the fixed overheads that limit prepare, restore, fork, and memory density. The p156 collaboration semantics, p157 protocol/recovery hardening, and p158 automatic boundaries remain the base; Gate42's folding comparison is superseded, and p154/p155 retain layered merge and durable linear rebase. Identical repository semantics apply inside sandboxes, on hosts, and across mixed deployments. Long-term compatibility contracts and deployment trust controls remain required milestones; TLS and per-branch ACLs remain mandatory before an untrusted deployment.

The guiding boundaries are:

> **All new design and implementation are Rust. C++ is legacy reference material, not a second implementation target.**

> **Repository and workspace semantics are mandatory; each agent may use a sandbox or not, and mixed collaboration must work.**

Existing sandbox technology is part of the main path, not something agents must abandon for collaboration. Core algorithms should be environment-independent, but each milestone must also validate the existing virtio-fs sandbox path early. The host workspace is another Rust adapter over the same semantics, not a host-only product phase and not a continuation of `src/cas/`.

This does not require a distributed shared-writer filesystem, a multi-process writable pack store, or a complete Git replacement. A single-writer repository control plane, or independent writer stores joined by fetch/push, is sufficient. One nydusd backend may continue to mount one branch: that backend represents one sandbox workspace while the Rust repository coordinates sandbox, host, and mixed workspaces. The Runtime owns sandbox process and lifecycle state; it does not absorb Repository semantics (§18.1).

### 17.2 Target model

A repository centers on these objects and invariants:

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

The minimal API surface covers workspace create/attach, commit with expected head, branch create/delete, status, dirty and committed diff, DAG log/show, path restore, reset/revert, merge plan/resolve/abort/commit, and object/ref fetch/push. A Git-style index, rebase, stash, and blame are not prerequisites. Runtime lifecycle ownership, checkpoint transactions, and process ownership are defined in §18 and do not alter these invariants or filesystem-only commit behavior.

### 17.3 P0 — collaboration loop complete

P0 items are dependency-ordered and completed. Core semantics are not tied to one VMM or benchmark, while the existing virtio-fs sandbox path is exercised in the vertical slices. Host support is Rust; no P0 item requires new C++ functionality.

| Item | Required invariant and exit | Landed evidence |
|---|---|---|
| P0.1 Commit and history model | Versioned commits with parents/provenance; typed refs with explicit legacy-tree migration that never guesses type from hash; GC/store inspection traverse ancestry and optional links; no C++ parity requirement. | p131 versioned `Commit`, canonical legacy resolution, v5 state, commit-aware GC. |
| P0.2 Atomic publication and recovery | `compare_and_swap_ref` under one writer authority; data-before-metadata; single-writer packs; reset (move ref) versus revert (new commit) versus path restore; reflog/retention pins keep old heads recoverable. | p137 expected-old CAS, racing publishers, duplicate-branch rejection, exact reset, forward revert, path restore, retention refs, writer exclusion before recovery, live-workspace GC refusal. |
| P0.3 Deployment-independent workspaces and inspection | Explicit workspace identity/routing; sandbox and host attach through their adapters; one backend one workspace; status/diff/log/show reusing `tree_delta`; metadata provenance and checkpoint policies; lazy instantiation; sandbox/host/mixed parity. | p135 create/attach/refresh, provenance, inspection, GC pending refusal; p146 lazy cold workspaces; p156 `WorkspaceSession` unifies capabilities, status/diff, prepare→publish→adopt→recover, expected-old CAS, drift refusal, idempotent recovery; host inode origins persist rename identity. |
| P0.4 Merge and conflict lifecycle | Merge-base, fast-forward, three-way semantic merge including content/kind/mode/ownership/xattrs/hardlinks/tombstones/structural changes; durable plans with base/ours/theirs and conflict kinds; resolve/continue/abort; failed CAS leaves target unchanged; race handling explicit. | p132 deterministic merge-base, durable `mplan`, resolutions, two-parent merge commits, prepared-commit recovery; p156 rename-aware matrices, divergent-rename conflicts, custom-subtree materialization, restart and active-plan GC. |
| P0.5 Cross-store integration | Verified closure import/export; conflict-free fail-loud closure checks; parent/child two-parent merges; pin/lease rules; bounded flattening; reuse from host/sandbox workspaces. | p133 canonical transfer, expected-old tracking refs, layered closure ownership, transfer GC leases, two-child/advancing-parent merge; p156 faithful AVPB FS+Mem bundles for runtime-linked commits, with filesystem-only transfer still rejecting them loudly. |
| P0.6 Deployment release gate | One Rust repository semantics suite plus deployment integration tests; core cases runnable without VMM; virtio-fs sandbox and mixed host↔sandbox cases; never substitute legacy C++ tests. | p134 `gate30-repository-semantics.sh` in Rust CI; p137 `gate31-repository-process.sh` (real processes, races, kill/restart, fusedev) in CI; `gate31-mixed-sandbox.sh` 28/28 with two real Firecracker/KVM cold starts; p141 adds clean running-guest merge-back. VM gates remain local/KVM certification, not hosted-CI claims. |

### 17.4 P1 — real-workload evidence, integration hardening, and scale

P1 outcomes are recorded in the §6.10 ledger; this table keeps the durable capability and limit boundary.

| Slice | Landed capability and evidence | Remaining limits |
|---|---|---|
| Integration control and watch | p138 fan-in reports, Stop/Continue, remote-ref lifecycle (gate32 5/5); p139 long-poll watch with reconnect resync, AVC2 provenance, Python SDK (gate33 4/4); p140 Pi authority backend and fallback (gate34 3/3). | Single-authority operations; intermediate watch changes coalesce. |
| Live merge-back | p141 exact integration commit into a running fs-arm guest; clean-tree/head and writable-writer/DAX/scratch refusal; idempotent retry; 27 real-VM checks (gate35). | Clean-boundary only; arbitrary live-writer handoff, block arm, and RAM merging are out of scope. |
| Network repository protocol | p142 indexed AVPA artifacts, direct HTTP and two-peer Dragonfly, token authentication, non-fast-forward rejection, object/run-granular retry, clone/fetch/push/pull; Gate8 P142 cell 2/2 on 12,586,712 B artifact. | Loopback latencies, no TLS, per-branch authorization, mid-range resume, or larger-fanout/real-network evidence. |
| Merge automation and recovery | p143 resolution-preserving `merge-replan`; p144 changed-subtree pruning, bounded Myers text, v4 chunk splicing, verified AVC3 operations; p145 custom workspace resolutions and durable `fan-in-continue` with `IntegrationCoordinator` (gate36 5/5). | Crash between replacement report and old-plan abort can leave a pointer for manual cleanup; no persistent event queue or LLM-quality claim. |
| Workspace scale and lazy state | p146 lazy cold workspaces, low-lock harvest, `poll` accept, quotas, 10/32/100-workspace evidence (gate37 4/4); p147 page-bounded lazy LRU and gate38 2/4/8 real guests with recovery (2/2). | Quotas are not RSS bounds; eager base/page-size/global memory and larger real-sandbox scale remain open. |
| Real-workload validation | p148 Gate39 host replay of one real-LLM episode (401/401 steps, 9 heads) plus 183-clean census; p149 Gate40 four-episode matrix (1,771/1,771 steps, 31,856 fresh paths) and mixed cell. | Derived topologies, not natural multi-agent traces; full-corpus replay and rename-event capture remain open. |
| Operation capture and shared-pivot evaluation | p150 Gate41 exact AVC3 capture (8 operations, zero fallback) and bounded multi-commit folding; p151–p153 Gate42 folded/direct comparison superseded because pivots were duplicated commits, while p152's insertion-range fix remains; Gate43 corrected one shared-pivot final-state evaluation (3/3). | Operation metadata changes no outcome; two unsupported cases remain; log-preserving normalization milestone withdrawn. |
| Layered merge, agent resolution, rebase | p154 Gate44 strict JSON object merge, conflict file kinds/hints, binary select/regenerate/report, `AgentResolutionLoop`, durable linear `rbase` (2/2, 57 Python tests); p155 Gate45 real text merge/rebase and deterministic binary regeneration (3/3). | JSON has no eligible real alternative pair; no LLM resolution-quality, generic binary merge, merge-commit rebase, or implicit history rewrite. |
| Collaboration completion and hardening | p156 Gate46 unified `WorkspaceSession`, rename-aware merge, AST/ZIP plugins, JSON policies, binary handling, AVPB FS+Mem bundles, runtime selection/recapture; p157 Gate47 golden legacy records, unknown-version fail-closed, cross-format bundles, kill -9 recovery, 25 concurrent rollbacks; p158 Gate48 automatic Host/API boundaries, drift continuation, kill -9 recovery. | Gate47 is a hardening matrix, not a permanent contract. Gate48 covers Host/API sessions only; in-flight publication is not transactional rollback. TLS/ACL remain mandatory before untrusted deployment. |

### 17.5 P2 — optional power features

Implement only when pulled by real users:

- cherry-pick, merge-commit rebase, stash, blame, and full tag semantics (linear single-parent rebase landed at p154);
- Git import/export or a Git remote bridge;
- semantic code merge and LLM-assisted conflict resolution;
- deeper integration between semantic agent-state histories and filesystem history.

These features must not delay runtime work or real-workload validation, and must not motivate more sandbox-specific optimizations without a demonstrated repository-level blocker.

### 17.6 Acceptance scenarios

The repository suite covers at least the following end-to-end cases. Status notes identify what is landed and what remains open; a passing older synthetic gate is necessary but not a substitute for real-workload or runtime evidence.

1. **Disjoint fan-out:** two agents edit different paths and merge cleanly in either order; the resulting graph contains expected ancestry.
2. **Conflict lifecycle:** two agents edit one file differently; the client inspects base/ours/theirs, resolves and continues, or aborts with the original target head and tree intact.
3. **Publication race:** two merges based on one expected head race; exactly one CAS succeeds and the loser retries without lost updates or corrupted objects.
4. **Structural and metadata matrix:** delete/edit, add/add, file/directory replacement, rename/rename, mode/uid/gid/xattr, symlink, and hardlink cases have explicit expected outcomes.
5. **Sandbox sibling integration:** parent and two fork children all advance; both children merge back with real parent links and no semantic dependence on copying winner files.
6. **Recovery and retention:** reset, revert, branch deletion, restart, torn append, and GC preserve exactly the documented reachable history and optional runtime links.
7. **Deployment and mixed-mode parity:** sandbox-only, host-only, and mixed agents sharing one repository receive the same commit, diff, merge, and conflict behavior. Host agents require no VMM; sandbox agents retain virtio-fs and optional runtime snapshots.
8. **Scale:** many clean and some conflicted branches fan in with partial-success reporting, bounded resources, and no cross-agent ref or GC interference. 100-workspace control-plane evidence landed p146; real 2/4/8-sandbox evidence landed p147; hard RSS bounds and larger real-sandbox scale remain open.
9. **Network distribution:** independent authorities clone an exact history, fetch only missing objects, publish with expected-old/fast-forward checks, reject stale or unauthenticated updates, recover after interruption/restart, and retain the DAG through GC; pull publishes clean merges and preserves durable conflicts. Direct HTTP and two-peer Dragonfly are certified at p142; TLS, larger fanout, and real-network performance remain open.
10. **Agent-resolved collaboration:** several agents integrate disjoint and conflicting edits; a resolver publishes custom content, stale plans retain only compatible resolutions, and a fresh coordinator closes the same durable fan-in report after authority and coordinator deaths. P145 covers this with SDK processes and faux-Pi sessions; model-driven resolution quality and mixed-VM coverage remain separate claims.
11. **Real-LLM workload validation:** selected clean frozen SWE-bench episodes replay through real Rust workspaces with provenance and exact content checks over derived fan-out/fan-in shapes, reporting conflict/automation/resolution measurements. P149 covers a four-episode host matrix and one three-guest mixed cell; full-corpus and natural multi-agent evidence remain open.
12. **Operation capture and folding/shared-pivot evaluation:** unique pre-image replacements persist byte-exact AVC3 operations with caps/replay checks; bounded direct single-parent chains fail closed on bad links. P151/P152's duplicated-pivot experiment is superseded; Gate43's shared-pivot evaluation covers four ready cases in both arms with zero resolver interventions and two unsupported cases, showing operation metadata changes no outcome.
13. **Layered merge, agent resolution, and rebase:** strict JSON objects merge by key while arrays/scalar conflicts/duplicate keys fail closed; conflict metadata drives explicit agent decisions; binary content is selected or regenerated; linear rebase replays direct filesystem commits with durable progress, clears stale operations, retains old heads, and publishes only through expected-old CAS. Gate44 covers these semantics, not LLM resolution quality or full-corpus coverage.
14. **Real layered merge and rebase:** recorded text effects produce a verified two-parent agent-selected merge and single-parent rebase with retained history; deterministic Python compilation and agent regeneration produce exact binary bytes, parents, recovery, GC, and fresh materialization. Gate45 remains a derived single-agent episode; JSON has no eligible real pair.
15. **Runtime lifecycle and memory density (open, §18.6):** one thin Runtime owns sandbox process/socket/fd/UFFD/lease state across create, checkpoint, restore, rollback, fork, teardown, and kill -9 recovery; Rust/clippy plus gate9c/9d/9e, gate14, gate31/35/38 and fault-injection tests pass; full-process PSS and ABBA phase timings are recorded with identical scope labels; no Repository semantic regression and no hidden adapter state machine.

### 17.7 Practical reuse map

- Treat legacy C++ `CommitData`, parent traversal, and daemon merge flow as **read-only semantic and compatibility references**. Do not extend `src/cas/` or use it as the future host product path; every new implementation artifact belongs to the Rust stack.
- Reuse Rust `tree_delta`, sparse Merkle walking, WorkingTree COW, pack durability, compression, indexes, GC, and pins as the optimized implementation base.
- Reuse or reimplement semantic agent-state provenance in Rust rather than creating a separate versioning universe or adding a new C++ dependency.
- Keep the existing nydusd/virtio-fs/DAX/notify path as the sandbox workspace foundation. Keep memsnap capture/land and atomic FS+runtime pairing as optional `runtime_snapshot_ref` producers and restore accelerators.
- Use `HostWorkspace` for explicit host directory materialize/harvest and `agentvfs-repo` for the external control surface. Both share `Repository`/`Workspace`; a transparent host filesystem adapter, if pulled by usage, must reuse the same core rather than creating another version-control implementation.
- Reuse `benchmarks/trajectory-gen` sessions, frozen steps, fidelity classes, and image/fixture plumbing. The collaboration adapter and evaluator are not another trajectory generator or replay format. The existing agent-state checkpoint/fork/rollback annotations remain regression workloads but do not provide turn/tool commit semantics.
- Keep one backend per mounted sandbox workspace and one live writer per store. The resident Rust authority sits above deployment adapters; sandbox child stores and the integration store join through closure transfer rather than distributed writes into `PackStore`.
- For the thin Runtime (§18), reuse existing nydusd/virtio-fs/AgentVfs, memsnap/memserve, Repository/authority, WorkspaceSession publication, and std thread/UDS/synchronous patterns. Do not build a second merge engine, storage format, scheduler framework, or per-sandbox supervisor.

The architectural test for every subsequent change is simple: **does it improve agents' ability to create, inspect, publish, integrate, and recover versions in sandbox, host, and mixed deployments without requiring a runtime migration?** Sandbox optimizations remain valuable when they serve that goal or protect existing regressions, but they are no longer the default definition of progress.

## 18. Rust Sandbox Runtime: current stack, complexity verdict, target architecture, and phased plan

### 18.1 Scope and boundary

The **Sandbox Runtime** is the sandbox execution plane: it owns preparation, process/directory/socket/fd/UFFD lifetime, quiescence/checkpoint ordering, restore/rollback/fork orchestration, memory-serving coordination, clean live merge-back invocation, teardown, and recovery reconciliation. `Repository` and `WorkspaceSession` remain sole authority for refs, commit DAGs, merges, conflict plans, fan-in, transfer/remotes, GC/pins, and publication-intent semantics. Runtime calls those operations through existing APIs/authority socket and never becomes a second repository writer.

Runtime v1 non-goals:

- No new VMM/FS/memory algorithm; no embedded FUSE/vhost server.
- No Repository semantics in the Runtime: no merge, rebase, fan-in, remote/auth, GC policy, plugins, or RAM three-way merge.
- No file capture/restore (`--mem-file`, eager File backend), synchronous land-before-resume, QEMU/QMP lifecycle, or block-arm path in Runtime v1; they remain legacy compatibility/regression only.
- No takeover of Python trajectory replay, fixtures, scoring, annotation, or matrices.
- No per-sandbox supervisor, async runtime, new database, new storage format, or distributed multi-writer store protocol.
- No mandatory VMM/snapshot for host-only workspaces; TLS and per-branch ACLs remain mandatory before untrusted deployment.

Runtime v1 targets **Firecracker + live capture + deferred land**, with an explicit optional **Firecracker fs-only** mode (no memory capture/UFFD). Support and evidence classification:

| Combination | Runtime v1 status | Evidence label |
|---|---|---|
| Firecracker + live capture + deferred land | Normative v1 transaction (parentless live root → parented live Diff) | FC live deferred Runtime equivalents/fault injection |
| Firecracker explicit `fs_only` | Supported optional mode | dedicated fs-only Runtime driver/equivalents |
| Firecracker fork/family from FC live deferred checkpoints | Phase 3 Runtime capability | FC live deferred fork/family equivalents |
| File (`--mem-file`/eager File), sync land, QEMU/QMP | Rejected by v1 parser/state machine | Legacy compatibility/regression only |
| Block arm | Excluded from v1 | Legacy compatibility/regression only |

`--mem-file` cannot pair with `--defer-land` (`src/agentvfs/src/bin/memsnap.rs:472-481`), and the legacy file branch lands synchronously before resume (`benchmarks/agent-state/adapters_fc.py:2883-2899`); both are legacy-only. Live root requires pre- and post-capture swap-clean proofs bracketing capture in one paused FC instance; post-proof failure discards capture and forbids root publish; post-fetch failures permit only same-capture retry or stop/restore/new safe root.

### 18.2 Current stack: what exists and what is missing

No unified Rust Sandbox Runtime exists today: reusable runtime components, storage, and repository semantics exist, while a Python orchestration layer owns most lifecycle decisions. Current stack includes legacy file/QEMU paths; v1 scope is FC live deferred plus explicit fs-only.

| Component | Current implementation | Owns | Gap for unified Runtime |
|---|---|---|---|
| `agentvfs` crate | Library + four binaries: `cas_digest`, `agentvfs-repo`, `store_dump`, `memsnap` (`src/agentvfs/Cargo.toml:9-40`; modules `src/agentvfs/src/lib.rs:9-61`). Modules: storage (`object_store`, `pack_store`, `working_tree`, `commit`, `session_state`), `vfs`, memory (`memsnap*`, `memserve*`), control (`repository`, `authority`, `workspace_session`, `host_workspace`). | Pack/CAS durability, WorkingTree, FS verbs, memory manifests/UFFD serving, Repository/workspace semantics, authority line JSON. | No sandbox/VM table, lifecycle state machine, process reaping, socket/fd ownership, or operation idempotency. |
| `agentvfs-repo` authority | Resident single-writer sidecar per integration store; holds `writer.lock`; bounded UDS line-JSON, optional auth HTTP (`authority.rs`). | Repository/workspace ops, refs/commits/merge/rebase/fan-in/remote/GC, Api/Host session registry. | Registry only Api/Host sessions; no sandbox/VM request classes; not lifetime owner for VMM or per-sandbox nydusd/memsnap. |
| Per-sandbox `nydusd` + `AgentVfs` | One vendored nydusd process per sandbox/child/restore; embeds `AgentVfs`, exposing `/api/v2/agentvfs/*`, virtio-fs/vhost-user, DAX/notify (`src/vendor/nydus/service/src/fs_service.rs:388-784,948-964`). | Mounted branch, WorkingTree delta, inode/handle/DAX/notify, FS checkpoint/rollback/branch/merge-back/state blobs, pack writer lock. | Started/killed externally; no host-level owner of Child, sockets, lease transitions, failure recovery. |
| `memsnap` / `memserve` | CLI subcommands (split/join/export/fetch/prefault-plan/manifest-head) and long-lived `serve` (QEMU legacy) or `serve --firecracker` (dual UFFD/family/pool slot). | Memory manifest/chunk/mtail/thint, live/file capture and defer-land (v1: FC live deferred only), UFFD fill, family serve, pool slot handshake. | Receives brokered pid/memfd-fd/regions/sockets; does not own VMM processes or sandbox transaction. |
| Firecracker / QEMU (legacy) | External VMMs with snapshot/load, UFFD, dirty-log, DAX-window, pre-fault; pinned FC fork. | Guest CPU/RAM and VMM state; device capture/load. | Rust does not spawn/own FC today; Python owns process table, pause/resume, snapshot/load, sockets. |
| Python orchestration | `benchmarks/agent-state/harness.py`, `adapters_fc.py` (~3,898 lines, ~55 knobs), `replay_driver.py`, gates. | Spawn/kill/wait/teardown, sockets, pause/capture, FS prepare, dirty/prefault/split/defer-land/publish/resume, rollback/restore, fork family, warm pool, pidfd_getfd broker, metrics. | Lifecycle logic is duplicated across adapter, driver, gates, daemons; the adapter's serial watcher runs `post_verb`, blocking the next verb. |

**Repository/Authority vs SandboxSession boundaries.** `Repository` alone owns refs/commit/merge/rebase/fan-in/remote/GC semantics. `Authority` exposes it and registers only Api/Host sessions; no sandbox lifecycle requests. `WorkspaceSession` adapters (`workspace.rs`, `host_workspace.rs`, `vfs.rs`) provide prepare→publish→adopt→recover for API/host/sandbox with durable `PublishIntent` and GC pins. `SandboxSession::new` takes an existing `Arc<AgentVfs>` (`vfs.rs:2601-2745`), a publication adapter, not lifecycle owner. `Commit` records optional `runtime_snapshot_ref`/`RuntimeCompat`; `Repository` validates runtime pairing (closure, `manifest.fs_root == tree`, durability, expected-old CAS) before ref publication; Runtime reuses it.

**Threading and locking baseline.** Components use std threads/sync primitives: `poll` authority acceptor + fixed worker pool (no per-connection thread), `Condvar` watch, AgentVfs flush/checkpoint/builder threads, memsnap parse/hasher/writer/landers, memserve per-stream/per-child loops; no async runtime. Lock orders: Repository control → workspaces → tree; PackStore pending → ref_mutation → append → read; AgentVfs Control → InodeTable → WorkingTree → ObjectStore; HostSession → repository control. `writer.lock` (nydusd or authority) enforces single writer; recovery truncation requires it. Runtime preserves these orders, never holding a global lock across wait/I/O.

**Configuration and hidden coupling.** Adapter config omits `agentvfs.fc_api_sock`, so DAX commits use conservative scratch ingest despite `AgentVfs` `/vm/dax-window-dirty` support; typed config passes it. Stale dirty-tracking comments in `adapters_fc.py` conflict with the default KVM∪`LOG_SHMFD` union and are not design input. Repeated `MemStore::open` (`repository.rs`, `authority.rs`, `memsnap.rs`, `vfs.rs`, `bin/memsnap.rs`) is a measured fixed cost; share read-only handles or manifest-head where possible.

### 18.3 Complexity verdict: prefer a thin host-level Runtime

Intrinsic complexity is justified: durable single-writer CAS/pack recovery, MemStore manifests/sparse inheritance, KVM∪`LOG_SHMFD` dirty union, prefault safety, UFFD restore, DAX coherence, quiescence, fail-closed versions. Accidental complexity is split lifecycle ownership: process tables, sockets, pause/resume, capture/land/publish watermarks, restore envelopes, fork families, pool policy, and knobs across Python adapter, driver, daemon, authority, gates. A large unified daemon or Repository semantics in Runtime would compound it.

Three composition options:

| Option | Approach | Coupling and risk | Verdict |
|---|---|---|---|
| A. Extend `agentvfs-repo` | Put sandbox/VM/nydusd/memsnap lifecycle inside Authority. | High: single-store single-writer authority holds `writer.lock`, registry gates, optional HTTP; VM supervision, UFFD/pid/fd brokers, pause/resume, per-sandbox stores enlarge fault/security domain and entangle locks; multi-sandbox/pool need a manager. | Not recommended. |
| B. New thin host-level Runtime | One host-level Runtime process/module owning lifecycle/process/state, calling existing nydusd, memsnap/memserve, authority, library APIs. | Controllable: one line-JSON UDS component, strict state machine, supervision, rebuildable state file; reuses std threads/UDS/sync storage and CAS/merge/pack formats; replaces Python orchestration incrementally. | Recommended. |
| C. Embed in nydusd or embed nydusd in Runtime | Let vendored nydusd own FC/memsnap/multi-sandbox/pool, or embed FUSE/vhost in Runtime. | High: `nydusd` embeds AgentVfs already; coupling VMM lifetime to FUSE startup/exit complicates ordering (`AGENTVFS_MEMSERVE_SOCK` bridge); embedding adds vhost/FUSE threads, vendor patches, weaker isolation; pool/fork need a host manager. | Not recommended. |

**Complexity budget (design acceptance):**

- One host-level Runtime process/state machine for multiple sandboxes; no per-sandbox supervisor; keep nydusd/FC/memsnap process model.
- Reuse `std::thread`, `mpsc`, `Mutex`, `Condvar`, `UnixListener`/`UnixStream`, `poll`, `Command`, `wait`/pidfd, `serde_json`; prohibit tokio/async, new databases/storage formats.
- Runtime calls Repository semantics only via existing APIs/authority/nydusd verbs; no merge/rebase/fan-in/remote/auth/GC/plugin/RAM-merge policy and no on-disk format changes.
- One live writer per store; one backend per workspace; no new C++; no per-connection threads or blocking work in acceptor.
- nydusd/FC/memsnap/authority wire/CLI stay compatible until versioned; gate scripts stay valid drivers through migration.

**Evidence baseline for the measured bottlenecks.** Numbers are scoped; none is universal or marks a future phase passed.

| Bottleneck | Retained evidence and caveat | Code anchor | Target change and metric |
|---|---|---|---|
| Prepare/restore fixed overhead | Pando warm prepare 11.95–13.70 s includes daemon/VM boot, legacy prepare-time Full baseline (~1.77–1.86 s), and memsnap split (~1.34–1.42 s); AgentENV warm prepare 0.73–0.98 s is cold-create to a running server with server/ublk outside timer. Restore-mode rollback 502–724 ms vs AgentENV 220–303 ms; default drained in-place rollback 56.8–66.7 ms on the same replay cell. Evidence: `pando-cells-restore/`, `run/prepare-baseline.json`, `warm-restore-comparison.json`, `warm-comparison.json`. | `adapters_fc.py` prepare/restore; `bin/memsnap.rs`; `vfs.rs` restore/attach. | Remove duplicated orchestration/repeated opens; decompose root/prepare (boot, baseline, split) with ABBA equal-scope metrics. |
| Repeated `MemStore::open` on hot paths | Each open re-validates index/tail (`pack_store.rs:4934-5051`); called across repository, authority, memsnap, vfs, CLI; `AGENTVFS_MEM_OPEN_TIMING` exposes cost. | `pack_store.rs:4893-5051`; callers `repository.rs`, `memsnap.rs`, `authority.rs`, `vfs.rs`, `bin/memsnap.rs`. | Share read-only handles or manifest-head fast path; never open a second writable MemStore. Metric: opens per checkpoint/restore/fork, open time; compression separate. |
| Serial Python watcher | Watcher parses guest log and runs `post_verb` synchronously, blocking next verb and serializing lifecycle/metrics. | `benchmarks/agent-state/harness.py:541-565`; `adapters_fc.py:1474-1601,1506-1562`. | Event-driven supervision, per-sandbox locks, fixed workers; metric: verb-to-GO latency, queue depth, no cross-sandbox blocking. |
| Parent VM full materialization / root capture | Legacy prepare-time Full baseline dumps full 512 MiB guest RAM before incremental checkpoints; shared-page strategy is separate later design. | `adapters_fc.py:1422-1472`; FC snapshot/create state-only vs Full. | Phase 2 replaces the file baseline with a parentless live root; Phase 4 optimizes established root capture/prefault/materialization; metric: root/restore time, faulted pages with correctness gates. |
| Child private pages and PSS accounting | Pando 2/4/8-child live fanout peaks 5.77/6.87/9.37 GB total PSS (decimal; 50 ms samples; includes nydusd/memsnap; 4/6/10 FC processes). AgentENV 1.61/2.79/5.18 GB is Firecracker-only, omitting server/uvm-ublk-daemon; ratios 3.59x/2.46x/1.81x are not same-scope totals. Evidence: `pando-density-pool2-summary.json`, `p162-density-pool2-n*/`, `agentenv-density-pool2-summary.json`, `live_pss_monitor.py`. | `memserve_fc.rs`; `memsnap_fc.rs`; FC memory backend. | Phase 0 defines full process-tree accounting (server/ublk/nydusd/memsnap/FC); later work reduces child private pages/materialization while keeping restore/dirty-log/DAX/GC green. Metric: per-role/total PSS at equal scope. |
| p162 capture dedup | 131.38→56.55 ms (-57.0%) is uncompressed (store v2) synthetic 512 MiB memfd deferred split ABBA; compressed stores unmeasured. All-unique 128 MiB costs 3.6% more; real-KVM 256 MiB reset reduces `live_hash` 4.7%/8.0%/6.7%, no end-to-end rollback improvement. 389/532 ms baseline has no retained raw sample and is retired. Evidence: `p162-ab2/`, `p162-unique-ab/`, `p162-mem-big-ab/`, `p162-baseline-live3/`. | `memsnap.rs:2027-2076,2501-2504`; `pack_store.rs:10-11,5128`. | Keep behind evidence scope; decide compressed path by measurement. Metric: capture/hash_walk by compression/workload, ABBA raw samples. |
| Shared pages between parent/children | Not solved by lifecycle orchestration; remains a VMM/UFFD/memory-service problem. | `memserve_fc.rs`; FC memfd/UFFD; `memsnap.rs`. | Separate later design after Phase 4; Runtime provides fork/restore timing/ownership only. Metric: PSS for real 2/4/8 fanout, correctness unchanged. |

### 18.4 Target architecture

**Boundary and dependency direction.** Runtime depends on `agentvfs` APIs, nydusd HTTP, memsnap CLI/UDS, agentvfs-repo UDS; none depends on Runtime. Packaging may be module/bin or crate; dependency direction and one state machine dominate. One host process serves multiple sandboxes; legacy file/QEMU/sync/block stays outside these ownership rules.

**Minimal typed configuration.** Typed config replaces scattered adapter JSON/env reads. Runtime v1 fields: `sandbox_dir`, `store`, optional `parent_store`, `branch`, `rafs`/`bootstrap`, `nydusd` settings, `vmm: firecracker` only, `mem` policy (`capture: fs_only | live_deferred`; **fixed `land: deferred`** for live; `dirty: union | mincore`; `prefault: required | opt_out`; **mandatory live-root `root_guard: swap_clean`**; sparse; flatten cadence; DAX window), `socket_dir` short `SUN_LEN`-safe, `pool.fc_warm`, timeouts, kill escalation. `agentvfs.fc_api_sock` passes through for exact DAX dirty queries. The v1 parser/state machine reject `file`, QEMU, `land: sync`, block; only a named legacy compatibility config may express them for legacy/shadow runs. Legacy env knobs map at the compatibility edge; product code never reads them.

**Control API and data types.** Runtime exposes a Unix socket (0600, stale probe, newline JSON) with fixed small worker pool, reusing authority UDS/accept patterns; no HTTP in v1. Requests carry an operation `id` and typed body; responses return a receipt or structured error. A `SandboxHandle` identifies a sandbox and generation. Operations: `create`, `start`, `status`, `checkpoint`, `land`, `rollback`, `restore`, `fork`, `stop`, `kill`, `recover` (destroy covered by stop/kill plus removal). Receipts include:

- `CheckpointReceipt`: operation id, state, commit/tree root, manifest hash/depth, `runtime_snapshot_ref`/`runtime_compat`, watermark, timings, lineage-advanced flag.
- `RollbackReceipt`/`RestoreReceipt`: target commit/manifest, mode (`inplace | restore`), generation, resume token, timings.
- `ForkReceipt`: parent checkpoint, child handles/generations, per-child outcome, family serve identity, timings.

Structured errors include `Busy(state)`, `InvalidState`, `WriterLeaseHeld`, `GuestQuiesceFailed`, `DirtyTrackingUnavailable`, `PrefaultUnsafe`, `SwapProofUnavailable`, `PostFetchUncertain`, `LandFailed{store_consistent:true}`, `PublishConflict`, `UffdRegistrationFailed`, `ChildExited`, `Timeout`, `NotImplemented` for excluded scope. Each error has defined cleanup, never reporting partial publication as committed.

**Ownership and concurrency table:**

| Resource / concern | Owner | Rules |
|---|---|---|
| Sandbox table, state machine, ops/receipts | Runtime | Per-sandbox operation mutex; busy returns `Busy(state)`; no global lock across waits/I/O. |
| Child processes (`nydusd`, Firecracker, `memsnap serve`, optional authority helper) | Runtime | Spawned via `Command`; Child/pid/pidfd/logs/sockets owned; single reaper or `wait` loop; readiness by connect/poll; kill escalation SIGTERM→wait→SIGKILL; idempotent teardown. |
| Directories, sockets, fds, UFFD handshakes | Runtime | Short sandbox socket dirs; stale probe; as FC ancestor Runtime may use `pidfd_open`/`pidfd_getfd` memfd, pagemap/smaps, mincore brokers; serve binds both sockets before load; clean close on failure. |
| Store writer lease / single writer | Runtime coordinates; nydusd or authority holds `writer.lock` | Confirm old writer dead/flock released before new writer; serialize authority↔nydusd switches; pool only pre-warmed FC without FS state; never pool nydusd/serve with store state. |
| FS mount, WorkingTree, inode/handle/DAX/notify, FS verbs | nydusd + AgentVfs | Runtime invokes checkpoint/rollback/branch/merge-back/status and FS state load/save; AgentVfs owns mounted view and pack lock. |
| Memory manifest/chunks/mtail/thint, FC live split/defer-land, UFFD, family serve, pool slot | memsnap/memserve | Runtime sequences live-deferred calls, passes manifest hashes/paths/fds/sockets; memory services keep wire protocols/fail-loud semantics. |
| Refs, commit DAG, merge/rebase/fan-in/remote/GC, publication intent | Repository/Authority (and `WorkspaceSession`) | Runtime calls existing semantics; Repository validates closure, `fs_root == tree`, durability, expected-old CAS, `RuntimeCompat`; Runtime never writes refs as a second writer. |
| Guest CPU/RAM | Firecracker (v1 only) | Runtime owns process handle, invokes VMM API for pause/resume/snapshot/load/dirty/fault; truth remains CAS commit+manifest; legacy QEMU outside v1. |
| State file/checkpoint cache | Runtime | tmp+rename+fsync cache of ids/spec/paths/pid/starttime/op/last receipt; rebuildable only—CAS refs/commit/manifest are truth. |

**Store access rules.** Runtime may hold read-only/shared store handles or call manifest-head fast paths; writable MemStore stays single-writer with append-epoch rules; avoid repeated `MemStore::open` when a shared handle suffices. No new ref/merge/GC semantics; temporary pins/layers use existing pin/lease mechanisms.

### 18.5 State machine and transactions

**States:** `Created`, `Preparing`, `Running`, `Checkpointing`, `CapturedPending`, `CapturedLanded`, `Restoring`, `Forking`, `Stopping`, `Failed`, `Stopped`. `Created → Preparing → Running` covers validation, dirs/sockets/config, startup, readiness, lease acquisition. `Running → Checkpointing` covers quiesce through capture, ending in `CapturedPending` when capture/land/publish is incomplete/deferred, or `CapturedLanded` once land and publication commit (then `Running`). `Running → Restoring` (in-place or restore), `Running → Forking`, `Running → Stopping → Stopped`, and busy → `Failed` with cleanup/recover are explicit; cross-state operations are rejected.

**Operation id and idempotency.** Mutating requests carry an operation id; retries return recorded receipt/status while state matches, not repeating side effects. Per-sandbox locks serialize mutations; concurrent operations return `Busy(state)`. Restart reconciles CAS truth and process liveness, classifies operations committed/orphaned/retryable, never fabricating publication.

**Checkpoint transaction order — Runtime v1 FC live deferred (must be exact):**

1. **Quiesce:** guest at quiescent boundary with no in-flight step/write; in-place rollback also requires drain acknowledgement.
2. **Pause + state-only device capture:** Firecracker pause; state-only snapshot without memory file captures device state, disables/drains vhost-user-fs vrings, flushes/saves backend state.
3. **Prepare filesystem:** in the same paused instant `runtime_prepare` flushes/harvests DAX and serializes tree → tree root + `expected_old`.
4. **Dirty union + prefault:** when tracking dirty, fetch-and-clear KVM∪`LOG_SHMFD` union after backend drain; live diff runs prefault-plan + pre-fault; unsafe/unavailable prefault/dirty fails closed (mincore only when explicitly configured).
5. **Memory capture:** broker FC guest memfd via `pidfd_getfd`; live incremental split with `--defer-land` against parent manifest (dirty bitmap/fs_root) yields captured manifest hash; no `--mem-file`/eager File in v1. Landing follows resume in step 7.
6. **Resume/fence:** resume VM; pre-fetch failures while paused perform best-effort resume fence and report original error; post-fetch failures follow dirty-safety (retain same capture and block boundaries, or stop/restore), never invalidate-and-continue; never strand paused or report success.
7. **Land:** wait for `landed == captured`; store mutation and memory fsync precede metadata/commit publication; verify manifest depth/closure and fsync/anchor durability.
8. **Publish:** call `runtime_publish` with tree, `expected_old`, manifest hash, `RuntimeCompat`; Repository verifies closure, `manifest.fs_root == tree`, durability order, CAS, writes commit/ref and marks committed.
9. **Commit record:** update in-memory/rebuildable checkpoint catalog and lineage watermark only after publish succeeds.

**Fresh-boot root manifest (live_deferred first checkpoint).** A fresh FC sandbox has no parent. Root transaction: quiesce → pause + state-only device capture → `runtime_prepare` → verify pre-capture fresh swap-clean proof bound to paused FC pid/starttime and capture instant (Phase 0 freezes source/validity and validity interval: exact global `/proc/meminfo` swap-used clean or per-VM guest_mem smaps `Swap:` clean, floor 0; stale/outside-pause proof invalid) → parentless live full capture (`--live --incremental --defer-land`, no `--parent-manifest`/dirty bitmap; mincore-resident present superset; absent slots zero only within the verified pre+post proof interval; dense depth-0 full because sparse requires a parent) → immediately re-read and verify the same swap-clean proof while still in the same paused FC pid/starttime, before resume/land/publish (post-capture proof) → only if pre- and post-capture proofs are both valid and bracket the capture interval: still paused fetch-and-clear KVM∪`LOG_SHMFD` to settle the dirty baseline for later Diffs → resume → land root (`captured`→`landed`) → `runtime_publish` root (tree/`expected_old`/`fs_root`, `RuntimeCompat`) → parented live Diffs follow the order above. Missing/invalid/swap-in-use proof at either point, changed pid/starttime/resume between proofs, or failed post-proof discards/invalidates the deferred capture with no root manifest, land, or publish; if before dirty fetch is issued, best-effort resume fence/cleanup applies and root must be retried. The deferred capture already copied present pages into its owned artifact and dropped mappings (`memsnap_fc.rs:1385-1386`), so host reclaim after the post-proof cannot change that artifact; bit-62-only prefault plan alone is insufficient (EPT-dirtied pages may be PTE-unmapped; parentless root has no parent-non-zero union); full absent-set fault-read+recensus is a later enhancement outside v1. CLI accepts parentless `--live --incremental --defer-land` (`bin/memsnap.rs:461-481`); `--defer-land` capture mutates no store and drops mappings before returning (`memsnap_fc.rs:1347-1359`). Runtime gate14 linear/reset drivers replace legacy file `_baseline_full` (`adapters_fc.py:1410-1457`, Full `mem_file_path` + `--mem-file`) with this transaction and never call file in Runtime cells.

Explicit **fs-only** v1 mode performs no memory capture/land/UFFD and uses existing FS prepare/publish/rollback for one Firecracker sandbox; all Runtime-path memory evidence is FC live deferred.

**Dirty fetch-and-clear safety (v1).** Failures before fetch-and-clear is issued may best-effort resume. Once issued (including failed/uncertain response), the dirty set is consumed: capture/land/publish failure or invalidated/lost/uncertain capture permits only (a) retrying the same operation id/captured manifest through land/publish to committed, or (b) stopping that generation and restoring the last published checkpoint or a new swap-safe root. Resuming or starting an N+1 parented Diff from the old parent is forbidden (cleared dirty pages become holes); no invalidate-and-continue. Pending/in-flight state only decides retryability; CAS refs/commit/manifest remain committed truth. Post-fetch failures while paused may resume only with same-capture retention and blocked subsequent boundaries; otherwise stop/restore.

**Legacy compatibility paths (outside the v1 contract).** File snapshot/restore (`--mem-file`, eager File), synchronous land-before-resume (`land: sync`), QEMU/QMP, and block arm are legacy compatibility paths for migration/differential validation only; they exist only in the named legacy config and are rejected by the v1 parser/state machine. Their gates are regression-only, never Runtime-path evidence.

**Failure and pending semantics.** Failed land/publish does not advance lineage: old commit/head and memory base remain recoverable; appended objects may be orphaned/GC-eligible. `CapturedPending` must resolve before rollback, fork, next checkpoint, or stop by committing the same captured manifest (retry); invalidation/loss/uncertainty never permits continue—stop/restore last published checkpoint or new swap-safe root. `Paused` failures use the resume fence (pre-fetch may resume; post-fetch only with same-capture retention and blocked boundaries, else stop/restore), reporting both without masking the first error.

**Rollback and restore.** Target must be committed; resolve pending per dirty-safety first. In-place rollback drains guest, swaps/pins ref via rollback API after quiescence ack, resumes with token. Restore (FC live deferred only) stops/reaps old FC/nydusd/serve, confirms lease release, starts sole-writer nydusd (open recovers/truncates torn tails), pins target ref, binds/claims memserve, loads FC snapshot with UFFD after both streams are ready, restores memory base/depth from manifest, resumes. Backend UFFD registration precedes vring enable/device-state load; missing registration fails loud.

**Fork.** Target must be landed/committed FC live deferred checkpoint (fs-only, file, QEMU not forkable in v1). Resolve pending; create per-child layered stores (parent read-only), configs/daemons/VMs, optionally one family memserve bound to all child socket pairs; load children in parallel with per-child failure isolation; parent keeps running, Runtime reaps children/logs.

**Recovery truth.** Truth is `refs` + `commit` + `manifest`/`vmstate` in CAS. A journal/state file may cache handles, pids/starttimes, sockets, operations, labels, but is rebuildable and never overrides CAS; on mismatch CAS wins and cache rebuilds. `recover` acquires writer lease (or `WriterLeaseHeld`), opens store writer-lock-safely, rebuilds checkpoint catalog from `runtime_snapshot_ref`/`runtime_compat` and manifest/vmstate tails, classifies an unlanded/unpublished capture as retryable only when same operation id/captured manifest is recoverable, else requires stop/restore last committed checkpoint or new swap-safe root (never continue the same generation); pins/verifies head closure, then accepts operations.

### 18.6 Phased implementation plan (Phase 0–5)

Each phase is independently mergeable/revertible with raw evidence; future phases are not claimed as passed. Runtime-path evidence means Firecracker live deferred (or explicit fs-only) execution through Runtime; legacy file/QEMU/sync/block and legacy fork gates are regression-only unless a phase explicitly defines an FC live deferred Runtime equivalent.

**Phase 0 — Contracts and measurement baseline.** *Scope:* freeze Runtime v1 API/state machine/ownership table, v1 typed config (Firecracker-only; `capture=fs_only|live_deferred`; deferred land fixed for live; `file`/`sync`/QEMU/block rejected), parentless live root with verifiable swap-clean proof source and pre+post validity interval (same paused FC pid/starttime) plus post-fetch dirty retry/no-invalidate contract, structured errors, named legacy config; record golden nydusd/FC/memsnap/authority/layout fixtures; define full process-tree PSS (server/ublk) and prepare decomposition; lock restore-vs-in-place/compression labels; retire 389/532 ms baseline and rerun clippy (117-warning caveat). *Reuse:* authority UDS/stale-probe, timing hooks, census/PSS monitors, harness, p162 bench. *Exit:* frozen contract/reproducible baseline samples; behavior unchanged; recorded `cargo test -p agentvfs` and `cargo clippy --workspace --locked -- -D warnings`; current gates green. *Tests:* legacy baseline runs (regression-only, not Runtime-path evidence; cover file/QEMU/fork/fanout/nested): Rust/clippy, `gate31-mixed-sandbox`, `gate35-live-merge-back`, `gate38-real-sandbox-scale`, `gate9c-firecracker`, `gate9d-fc-memcow`, `gate9e-fc-crosshost`, `gate14` cell, `fc_checkpoint_test.py`, ABBA harness; contract fixtures for swap-clean proof grammar, pre+post interval invalidation, and post-fetch failure-matrix outcomes. *Metrics:* decomposed prepare/checkpoint/rollback/fork timings, PSS per role, store-open count/time, watcher dispatch latency, test counts; no improvement claim.

**Phase 0 baseline execution record (`baseline0`, 2026-12-16).** `scripts/gate49-sandbox-runtime-phase0.sh` is the single staged runner (`preflight`/`contract`/`rust`/`clippy`/`build`/`host`/`gates`/`measure`/`abba`/`summary`) writing all targets, TMPDIR, P0/fc-fixture copies, sandboxes, sockets, logs and raw evidence under `/mnt/disk/pando-sandbox-runtime-phase0/baseline0/` (summary `evidence/phase0-baseline-summary.{json,md}`, provenance hashes in `evidence/{binary,fixture}-hashes.txt`, source base `b92ecbf`). Recorded: contract `cargo test -p agentvfs --test sandbox_runtime --locked` 40 passed; `cargo test -p agentvfs --locked` fails 2 `/dev/userfaultfd` lib tests (438 passed/2 failed/4 ignored; `--no-fail-fast` 1303 passed/3 failed/6 ignored, the third failure `authority_process::runtime_bundle_fetch_pull_push_and_gc_preserve_exact_pairing` is the UNIX-socket SUN_LEN limit of the mandated long TMPDIR); clean-target `cargo clippy --workspace --locked -- -D warnings` rc 0 with 3 warning diagnostics (fuse-backend-rs 1, nydusd 2); host phase0_measure 13/13, fc_checkpoint 27/27, fork_suffix 2/2, wedge_scan 10/10, rbapply 14/14 and bash -n clean (fixture_freshness blocked by missing gitignored automationbench-gen frozen data in the worktree). Legacy KVM gates gate31 28/28, gate35 27/27 and gate38 2/2 pass; gate9c/gate9d/gate9e/gate14 are BLOCKED (`/dev/userfaultfd` 0600 root, `vm.unprivileged_userfaultfd=0`, no sudo; gate9e also lacks three docker images) and no pass is claimed. Real legacy cell `p162__mem.agentvfs-fc.linear` (`AGENTVFS_FC_RESTORE=file`, `dax=0`, release profile; the `fsdig8__pytest-5631` fixture rootfs lacks `/bin` so guest init cannot exec) verified prepare phases (1.836 s), four checkpoint pause windows (3.37–3.65 s), watcher 32 events/4 records, 12 store opens (nydusd 8, memsnap 4) and 316×50 ms PSS samples (observed firecracker/nydusd/memsnap; total peak 4.42 GB); instrumentation off/on ABBA (A1/B1/B2/A2) all rc 0 with unchanged perop header and no phase0 artifacts on off runs (wall median 27.15 s off/26.30 s on; measurements only, no improvement claim). The runner returns nonzero when any requested stage fails or is unknown while continuing the remaining requested stages and summary generation; explicit BLOCKED/PARTIAL statuses stay distinct and are never promoted to PASS (the recorded baseline therefore exits nonzero because of the Rust FAIL; the `selftest` stage checks invalid-stage, FAIL and mixed FAIL/BLOCKED exit propagation). These are `legacy_baseline` regression evidence, not Runtime-path evidence; the UFFD/docker/fixture blockers remain open and Phases 1–5 are not claimed.

**Phase 0 final acceptance record (`final0`, 2026-12-17).** In worktree `wt-18` (base `11faa71`), with `/dev/userfaultfd` rw and the three pinned Docker images pulled without sudo (`dragonflyoss/scheduler:v2.5.1`, `dragonflyoss/client:v1.4.5`, `nginx:1.27-alpine`; image IDs in `evidence/gate9e-docker-images.txt`), the full serial runner `scripts/gate49-sandbox-runtime-phase0.sh` (`preflight contract rust clippy build host gates measure abba selftest summary`) exited 0 with every stage PASS and zero summary blockers. All targets, fixtures, logs and raw evidence are under `/mnt/disk/pando-sandbox-runtime-phase0/final0/` (summary `evidence/phase0-baseline-summary.{json,md}`, provenance `evidence/{preflight.env,binary-hashes.txt,fixture-hashes.txt,rust-summary.txt,clippy-summary.txt,host-tests.tsv,selftest.tsv,gate9e-docker-images.txt}`, run log `logs/final-run.log`); TMPDIR/socket root is the short SUN_LEN-safe `/mnt/disk/p0t/9fea99e2` as in M17. Recorded: contract `sandbox_runtime` 40 passed; `cargo test -p agentvfs --locked` 1306 passed/0 failed/6 ignored; clean-target `cargo clippy --workspace --locked -- -D warnings` rc 0 (3 warning diagnostics: fuse-backend-rs 1, nydusd 2; 0 errors); all host tests pass — phase0_measure 13/13, fc_checkpoint 27/27, fork_suffix, wedge_scan, rbapply 14/14, bash -n, and self-contained `fixture_freshness_test` (synthetic temp inputs; stale/missing digest rebuilds despite newer mtime, matching digest reuses; no repo frozen data dependency); legacy gates gate31 28/28, gate35 27/27, gate38 2/2, gate9c 44/44, gate9d 43/43, gate9e 20/20 (`GATE9E_PASS (20 checks; split=889ms artifact=91823134B; cold resume=8806ms fetched=7624rec/15263815B origin=18; warm=128rec; xpeer origin=18)`) including the full nested regression r1 gate9d 43/43, r2 gate9c 44/44, r3 cargo test 1306, r4 clippy, r5 FC vmm fs/vhost_user/transport green with persist stage-3 green and only the 5 named tap-EPERM environmental failures, and gate14 PASS (UFFD cell). Measure ok (29 checks; observed PSS roles firecracker/memsnap/nydusd); instrumentation off/on ABBA ok (`mode=uffd`, medians recorded, no improvement claim); runner selftest 6/6. Runner updates: `gate9e` nested regression defaults on (`PHASE0_GATE9E_REGRESS=1`), missing pinned Docker images are pulled with logged failures classified BLOCKED, and summary checks live Docker images and lists every BLOCKED/PARTIAL/FAIL stage in blockers. Unmet Phase 0 exit items: none; retained caveats are the recorded environmental failures/warnings and that these gates are `legacy_baseline` regression-only, not Runtime-path evidence (Phases 1–5 not claimed).

**Phase 1 — fs-only process ownership.** *Scope:* introduce the single host-level Runtime module/bin; UDS newline-JSON control (0600, stale probe), v1 typed config (Firecracker-only; `fs_only`/`live_deferred`; rejects `file`/`sync`/QEMU/block) with compatibility shim, state machine create/start/status/stop/kill/destroy/recover, process supervision/reaping/pidfd, short socket dirs, lease enforcement, minimal rebuildable state file, guest serial control, explicit FC `fs_only` checkpoint/rollback via nydusd/authority verbs (no memsnap/UFFD), and a dedicated FC `fs_only` Runtime driver/equivalents where Runtime itself does create/start/fs-checkpoint/in-place-rollback/stop/recover and asserts content/head/ancestry, lease refusal, process/socket/fd cleanup. *Reuse:* authority UDS/worker/poll, vendored nydusd CLI/HTTP, Repository/`WorkspaceSession` publication, fixtures. *Exit:* driver/equivalents pass with no leaked processes/fds/sockets; stale socket, PID reuse, kill -9, double-writer refusal, restart recovery pass; complexity budget checked; shadow is differential aid only, never Runtime evidence. *Tests:* dedicated FC `fs_only` Runtime driver/equivalents (create/start/checkpoint/rollback/stop/recover + assertions), dummy-process, stale socket/pidfd/reap and double-writer tests, Rust/clippy, create/start/stop fault injection. Legacy regression-only: standalone `gate31-mixed-sandbox` (28/28), `gate31-repository-process`, `gate35-live-merge-back` (27/27) (own processes or non-VM authority); multi-sandbox `gate38` and memory/file/QEMU/fork gates likewise. *Metrics:* leaked process/fd/socket count (target zero), start/ready latency, prepare decomposition, PSS by role, store-open counts; ABBA versus Phase 0.

**Phase 1 acceptance record (`accept1`, 2026-12-17).** In worktree `wt-23` (branch `feat/phase1-acceptance-runner-and-record-acce`, source base `cad344f`), `scripts/gate50-sandbox-runtime-phase1.sh` ran its full staged suite (`preflight build contract process service fc rust clippy driver gate31 gate35 gate31-process abba selftest summary`) and exited 0 with every stage PASS and zero summary blockers. All artifacts, targets, fixture/tool copies, logs, raw evidence and real-FC test directories are under `/mnt/disk/pando-sandbox-runtime-phase1/accept1/` (summary `evidence/phase1-acceptance-summary.{json,md}`, metrics `evidence/phase1-metrics.json`, driver `evidence/runtime-fs-only-driver.json`, ABBA `evidence/abba.json`, run log `run-all.log`, per-stage tests `evidence/*-tests.tsv`, provenance `evidence/{preflight.env,binary-hashes.txt,binary-copies.tsv,driver-exec-hashes.txt,abba-*-exec-hashes.txt,fixture-hashes.txt,runner-hashes.txt}`; short SUN_LEN-safe TMPDIR `/mnt/disk/p1t/2312b460`). Driver and ABBA execute immutable independent copies (non-hardlinked, link count 1, mode 0555) of the worktree runtime binaries plus Firecracker under `tools/bin`; hashes are recomputed immediately before execution and the summary rehashes the current executed files (`provenance.ok=true`, `sha256sum -c` passes) and must FAIL on any mismatch (rework refreshed driver/ABBA/provenance/selftest evidence). Recorded: `sandbox_runtime` 40 passed; `sandbox_runtime_process` 31 passed/2 ignored; `sandbox_runtime_service` 42 passed; `sandbox_runtime_fc` 30 passed/0 failed including 4 real-KVM tests (`fc/real-life`, `fc/real-kill`, `fc/real-persist-create`, `fc/real-persist-start`, all `result=pass`, 0 leaked processes/sockets); full `cargo test -p agentvfs --locked` 1409 passed/0 failed/8 ignored; clean-target `cargo clippy --workspace --locked -- -D warnings` rc 0 with 3 warning diagnostics (fuse-backend-rs 1, nydusd 2); selftest 8/8 (includes driver/FC execution-success + verification-failure rc selection, provenance-mismatch FAIL, and execution-rc0/insufficient-count FAIL rc normalization cases). The `driver` stage drives the real Runtime binary `agentvfs-sandbox serve --backend fc` over its UDS control socket with real Firecracker, nydusd and guest serial control: create→start/guest-ready→guest writes→checkpoint A→writes→checkpoint B→in-place rollback to A→checkpoint C→stop→recover→graceful shutdown→stale-socket takeover restart; all 98 checks pass, including guest content/rewind, nydusd status/head, CAS lineage C→A with orphaned B, fs_only restore/land/fork/rollback(restore) `not_implemented`, second-runtime lease and second-sandbox `writer_lock` double-writer refusal, zero leaked processes/fds/sockets, and restart CAS recovery. Driver metrics (refreshed run, debug profile, measurements only): create 40.9 ms, start/ready 1.462 s, checkpoint totals 7.48/9.65/6.35 ms (prepare_fs 5.65/7.42/4.77 ms, pause 0.64/0.65/0.53 ms, resume 0.54/0.70/0.44 ms), rollback A drain/fs/resume/total 21.14/9.83/20.51/51.50 ms, recover 76.5 ms; PSS 107 samples at 50 ms — peaks runtime 6.03 MB, nydusd 32.48 MB, firecracker 155.31 MB (total peak 193.14 MB); store opens 37 (nydusd 29, runtime 8; 3 failed excluded; data.pack 16, meta.log 2, writer.lock 4, plus idx/snap/version files). Instrumentation off/on ABBA (A1/B1/B2/A2) refreshed and passed with medians only (create 40.64/43.44 ms, start/ready 0.827/1.700 s, checkpoint total median 5.68/7.36 ms, rollback total 49.69/48.62 ms); commit hashes were not identical across cells (recorded), and this is not an equal-scope Phase 0 comparison — no performance improvement is claimed. Legacy gates ran as `legacy_regression_only` (`runtime_path_evidence=false`), never Runtime-path evidence: `gate31-mixed-sandbox` 28/28, `gate35-live-merge-back` 27/27, `gate31-repository-process` 3/3 (authority_process 13 passed + fusedev smoke + no stray authorities; evidence `evidence/gate{31,35,31-process}-summary.txt`). Unmet Phase 1 exit items: none. Retained caveats: debug-profile worktree binaries with the pinned release Firecracker; ABBA covers external instrumentation off/on only; legacy gate results are regression-only; Phase 2 is not claimed.

**Phase 2 — single-sandbox FC live deferred capture, restore, and rollback transactions.** *Scope:* implement the §18.5 Runtime v1 FC live deferred order; fresh-boot parentless live root with mandatory pre+post swap-clean proofs bracketing capture in one paused FC pid/starttime (mincore present superset, no parent/dirty bitmap, depth-0 dense full, dirty-union settle while paused; post-proof failure discards capture, forbids publish) before any parented Diff; post-fetch dirty safety (same-op/same-artifact retry or stop/restore/new safe root; no invalidate-and-continue); pidfd_getfd/memfd/pagemap brokers; deferred land with force-land and stop/restore abandonment (no invalidate-and-continue); resume fence; in-place drained rollback; dual-UFFD restore with lease resequencing/ref pinning; typed `fc_api_sock`/DAX path; receipts/errors. File/sync/QEMU/block stay legacy; warm pool is Phase 3. *Reuse:* memsnap/memserve_fc live protocols, AgentVfs checkpoint/prepare/publish/rollback, Repository pairing validation, adapter as shadow oracle, authority JSON. *Exit:* single-sandbox FC live deferred Runtime equivalents pass fresh-boot→root→Diff→lazy UFFD restore→in-place rollback; root guard rejects missing/invalid/swap-in-use proof or failed pre/post validity interval (post-proof failure discards capture, no root/publish); failure matrix passes (unsafe N+1 refused; same-artifact retry or stop/restore/new root; UFFD exact); fs-only retains Phase 1 checks; no paused-strand, torn-lineage, or double-writer failure; pending resolved; compatibility preserved. *Tests:* Rust/clippy; FC live deferred Runtime equivalents for fresh-boot root, parented Diff, lazy UFFD restore, in-place rollback, dirty union/prefault, resume fence, fail-closed (`fc_checkpoint_test.py` equivalents adapted from legacy sync-split); `gate14` linear/reset via Runtime-backed FC live deferred driver bypassing/replacing file `_baseline_full` (`GATE14_SHAPES=linear,reset`, `GATE14_SKIP_REGRESSION=1`; no file call in same cell), perop/CSV compatible; FC live deferred fault injection and failure matrix: N writes→dirty fetch→capture/land/publish failure or invalidation→unsafe N+1 parented Diff from old parent refused→same-artifact retry succeeds or stop/restore/new swap-safe root→UFFD content exact; post-fetch capture failure, crash with uncertain post-fetch state, pre- vs post-fetch resume fence, capture-to-land/pre-publish kill, pending resolution, dirty union, prefault, double-writer refusal; root guard rejection/precise recovery with non-zero swapped-out pages (bit-62-only plan cannot bypass, stale/missing proof fails closed); post-capture interval fault test: first proof passes → inject host swap before/during capture (mincore-absent non-zero page) → post-capture proof rejects → capture discarded, no root manifest/land/publish, valid resume-fence/cleanup; pid/starttime change or missing/stale post-proof fails identically. Legacy regression-only (not Runtime-path evidence): `gate9c` (C1–C4/F1–F3), `gate9d` (file D1–D4, QEMU D4, fork D5), `gate9e`, `gate10`/`gate12`, `gate31`/`gate35`, `gate38`. *Metrics:* root capture/settle, pause window, hash_walk/capture, land/resume/rollback/restore latency, store opens, PSS; ABBA versus Phase 0/legacy adapter, compression labels and p162 caveat retained.

**Phase 2 acceptance record (`accept2`, 2026-12-17).** In worktree `wt-29` (branch `feat/phase2-acceptance-record-accept2-correct`, source base `7887f58` (latest review-fix runner commit; rebased on explore merge `649f0c1` containing reviewed M28 through `4ab4865`)), `scripts/gate51-sandbox-runtime-phase2.sh` ran its full staged suite (`preflight build focused rust clippy driver fault gate14 legacy fs_only abba selftest summary`) under `/mnt/disk/pando-sandbox-runtime-phase2/accept2` with short TMPDIR `/mnt/disk/p2t/36bd3c1d`; every stage ends PASS and `evidence/phase2-acceptance-summary.json` reports zero blockers, all 10 coverage items ok, `provenance.ok=true`, `metrics_ok=true`, `abba_ok=true`, `phase2_claimed=true`, `phase3_claimed=false`. All artifacts and immutable tool copies (`tools/bin`, mode 0555 non-hardlinked, hashes rechecked at summary) are under `accept2`; after independent review, `stage_summary` rehashes every `fixture-hashes.txt` digest and parses/verifies `binary-copies.tsv` exact membership, destinations, sha256, exact mode 0555 via `stat.S_IMODE` (setuid/setgid/sticky rejected), link count 1 and independent non-symlink copies without consulting mutable build-target sources. Evidence: `evidence/{phase2-acceptance-summary.json,phase2-acceptance-summary.md,phase2-metrics.json,runtime-phase2-driver.json,runtime-phase2-fault.json,swapproof.json,gate14-check.json,abba.json,legacy-gates.json,fs-only-summary.txt,selftest.tsv,preflight.env,binary-hashes.txt,binary-copies.tsv,runner-hashes.txt,fixture-hashes.txt,*-exec-hashes.txt}`. Focused suites: `sandbox_runtime` 43, `sandbox_runtime_process` 31 (+2 ignored), `sandbox_runtime_capture` 28 (+1 ignored), `sandbox_runtime_service` 52, `sandbox_runtime_fc` 45 including 14 real-KVM tests (live root/Diff/dual-UFFD restore/rollback, p162 reset replay open-inode/`/dev/null`/Python/ticker, fresh-backend retry, fence/GO and parked-boundary cases, fs_only lifecycle); full `cargo test -p agentvfs --locked` 1476 passed/0 failed/9 ignored; clean-target `cargo clippy --workspace --locked -- -D warnings` rc 0 with 3 pre-existing warning diagnostics (fuse-backend-rs 1, nydusd 2); the explicit `fs_only` stage re-runs 4 real-KVM fs_only tests and 11 fs_only-filtered tests PASS; legacy regression-only (`runtime_path_evidence=false`): gate31 28/28, gate35 27/27, gate31-process 3/3, gate38 2/2 scale. The `driver` stage (145 checks PASS) drives the real `agentvfs-sandbox serve --backend fc` Runtime UDS service in `live_deferred` mode against real Firecracker/nydusd/memsnap and a real 512 MiB guest: parentless dense root (v3, depth 0) and parented sparse Diff (v4, depth 1, 8 N-writes + dirty/prefault), real guest DRAIN/GO checkpoint quiesce markers, drained in-place rollback, dual-UFFD restore handshake ordering, rollback mode=restore to the sparse Diff, exact guest RAM tmpfs md5/FS/CAS/branch-head/process checks (old pids gone, new FC/nydusd/serve records, zero leaked processes/sockets/fds, writer lock free), stop/recover/status-burst and stale-socket restart recovery; debug-profile measurements only (driver/ABBA regenerated from real runs after the unit-label fix) — root checkpoint total 1.757 s (quiesce 20.7 ms, pause 0.74 ms, capture 153 ms, land 873 ms, publish 641 ms), Diff total 1.839 s (prefault 49.9 ms, capture 248 ms, land 683 ms, publish 687 ms), in-place rollback 44.9 ms, restore root 1.179 s, rollback-restore Diff 1.269 s; PSS 875×50 ms samples peaks runtime 48.7 MB, nydusd 49.2 MB, firecracker 230.1 MB, memsnap 150.9 MB (total peak 388.3 MB); 201 store opens (runtime 75, nydusd 96, memsnap 25, other 5; 72 failed excluded); split-leg `hash_walk_ms` root 124.585 ms / Diff 48.899 ms via the immutable memsnap instrumentation shim (producer logs elapsed×1e3 ms; exported driver metrics and ABBA raw/median fields are `_ms`); compression label `runtime-live-deferred-store-v3-format3-compressed` with the p162 caveat retained. The `fault` stage (48 checks PASS, `evidence/swapproof.json`) uses an actually swapped `/memfd:guest_mem` mapping (`MADV_PAGEOUT`, guest smaps `Swap` 0→65536 KiB; host-global swap 4,200,708 KiB recorded as context only) observed through production `observe_guest_smaps_swap_proof`: pre/post clean controls pass, nonzero-swap post/pre reject with `SwapProofUnavailable`/`NotClean`, identity mismatch and zero pause-seq reject; SIGKILL during capture yields `post_capture` rejection with no root publish/vmstate/mem manifest; missing-UFFD restore yields `uffd_registration_failed` with no lineage advance and clean lock/process cleanup; hidden-vmstate restore abort keeps the running generation and retry succeeds. Runtime-backed `gate14` passes `linear` (4 checkpoints, 28 probes) and `reset` (3 checkpoints/3 rollbacks, 45 probes all ok including ticker-verify and open-inode/`/dev/null`/Python checks) with `legacy_file_baseline=false` and no `mem_file_path`/`--mem-file`/`_baseline_full` in runtime transcripts. Instrumentation off/on ABBA (A1/B1/B2/A2) passes with identical binary hash sets; medians recorded only, no improvement claim. `selftest` 11/11 (invalid stage, FAIL rc propagation, BLOCKED prerequisite, driver verification failure, insufficient test count, provenance mismatch, opt-in adapter hook, corrupted fixture digest, binary-copy manifest mismatch including setuid/setgid/sticky copy modes, malformed binary-copy manifest; negative cases assert nonzero summary, provenance failure and no Phase 2 claim). Retained limitations: debug-profile worktree binaries with pinned release Firecracker; legacy gates are regression-only and gate9c/9d/9e/10/12 were not run (uninitialized submodules/QEMU fabric); ABBA toggles external instrumentation only and is not an equal-scope performance comparison; the p162 uncompressed RefCache dedup result is not extrapolated to compressed stores; on the first full pass, the fail-fast rust stage failed `memserve::serve_loop_live_stats_are_exact_per_fault` (stats assertion 0 == 1 at `memserve.rs:1068`); the automatic `--no-fail-fast` rerun passed that test and then hit a zombie `/proc` ESRCH helper race in `zombie::real_service_pid_reused_leader_with_group_descendants_not_signalled`, and legacy gate35 hit a kept-open read-only-fd timing check. Those three intermittent out-of-scope failures are preserved under `/mnt/disk/pando-sandbox-runtime-phase2/accept2/transient-fail/` (`rust.log`, `rust-nofailfast.log`, `legacy-gate35*.log`); no source/script change masked them, and on the same merged source and immutable binaries the rust and legacy stages reran to green (final Rust 1476 passed/0 failed/9 ignored; gate35 27/27). No Phase 3 work or claim is made.

**Phase 3 — FC live deferred fork, family serve, recovery, and pool.** *Scope:* fork from landed FC live deferred root/Diff checkpoints with layered stores, optional family memserve, parallel spawn/load, per-child failure isolation/cleanup; cold recovery rebuilds catalog from CAS, lease recovery/orphan classification; FC-only warm pool without FS state; multi-sandbox concurrency/backpressure; fs-only non-forkable; inherits swap-clean root interval/post-fetch contracts (no fork from pending/uncertain capture). *Reuse:* family serve/pool-slot protocols, layered parent stores, Repository closure validation, memserve family/pool, gate drivers. *Exit:* FC live deferred fork/family/restore/recovery Runtime equivalents idempotent/leak-free; parent continues; child failure isolated; CAS truth after crash/restart; fs-only/legacy gates unchanged. *Tests:* Rust/clippy; FC live deferred Runtime fork/family equivalents (fork from landed root/Diff checkpoints, family serve, parallel load, lazy UFFD restore, per-child failure isolation, recovery/pool, fault injection on parent/child death, authority kill, socket/lease loss); pending/uncertain post-fetch capture refuses fork; Phase 1 fs-only regressions remain. Legacy regression-only, not Runtime fork evidence: `gate9d` (file/QEMU D1–D4, D5 fork), `gate9c` C4/full, `gate14` fanout/full matrix, `gate9e` cross-host child/fork, `gate10`/`gate12`, `gate38` 2/4/8, `gate31`/`gate35`. *Metrics:* fork latency, per-child/total PSS full accounting, restore readiness, orphan/leak count (target zero), store-open count; ABBA versus baseline/legacy orchestration.
**Phase 3 acceptance record (`accept3`, 2026-12-18).** In worktree `wt-35` (branch `feat/phase3-acceptance-record-accept3`, source base `4f4d95f` on the merged explore tip `4e7b314` (M34 `feat/phase3-runtime-fork-recovery-integration` through clean-reviewed `a86276c`, on M37 `c6d3d90`)), `scripts/gate52-sandbox-runtime-phase3.sh all` ran the full staged suite (`preflight build focused rust clippy driver fault recovery gate14 legacy fs_only abba selftest summary`) from a clean worktree (`worktree_dirty_files=0`) with every stage PASS and exited 0; `evidence/phase3-acceptance-summary.json` reports zero blockers, all 12 coverage items ok, `provenance.ok=true`, `metrics_ok=true`, `abba_ok=true`, `recovery_ok=true`, `phase3_claimed=true`, `phase4_claimed=false`. All artifacts, targets, fixture/tool copies, logs, raw evidence and test roots are under `/mnt/disk/pando-sandbox-runtime-phase3/accept3/` with short SUN_LEN-safe TMPDIR `/mnt/disk/p3t/0db4ceea` (summary `evidence/phase3-acceptance-summary.{json,md}`, metrics `evidence/phase3-metrics.json`, driver/fault/recovery `evidence/runtime-phase3-{driver,fault,recovery}.json`, gate14 `evidence/gate14-check.json`, legacy `evidence/legacy-gates.json`, ABBA `evidence/abba.json`, per-stage tests `evidence/*-tests.tsv`, provenance `evidence/{preflight.env,binary-hashes.txt,binary-copies.tsv,runner-hashes.txt,fixture-hashes.txt,driver-exec-hashes.txt,fault-exec-hashes.txt,recovery-exec-hashes.txt,gate14-exec-hashes.txt,abba-*-exec-hashes.txt}`, run log `run-all.log`). The worktree binaries (`agentvfs-sandbox`, `agentvfs-repo`, `store_dump`, `memsnap`, `nydusd`) were rebuilt from the merged source (build log compiles `agentvfs` and `nydusd`, including M37 layered VFS parent stores) and published as immutable independent mode-0555 link-count-1 copies under `tools/bin` with the pinned release Firecracker; `binary-copies.tsv` verifies all 6 copies, `binary-hashes.txt` 9 entries, each stage execution manifest 7–10 entries, `fixture-hashes.txt` all 16 digests rehashed and the 3 runner/adapter files rehashed at summary. Focused suites: `sandbox_runtime` 45, `sandbox_runtime_process` 31 (+2 ignored), `sandbox_runtime_capture` 30 (+1 ignored), `sandbox_runtime_service` 57, `sandbox_runtime_fc` 60 (+4 ignored) including 28 real-KVM tests and 14 real `fork_live` tests (root/Diff family layered fork, per-child serve, nested layers, fork before intermediate checkpoint, warm pool claim/replenish/cold fallback, active pooled FC API socket through checkpoint/pending-land, parent/child recovery, pre-readiness cold-FC and family-serve crashes, stop-mid rollback GC pin refusal and last-family pin barrier/sidecar recovery), `sandbox_runtime_family` 20, `sandbox_runtime_pool` 18 (including `real_claim_handoff_*` retention/crash regressions), `memserve_fc` 48; full `cargo test -p agentvfs --locked` 1570 passed/0 failed/13 ignored across 65 test binaries (including `retained_partial_final_child_direct_timeout_{stop,recover}_retry`, `retained_partial_runtime_absent_{stop,recover}_releases_family_after_persisted_reap`, `family_spawn_{post_spawn,readiness}_kill_timeout_retains_pins_gc_and_stop_retry`, `incomplete_target_pin_owner_temp_is_removed_but_malformed_and_unknown_fail_closed`, `kill_timeout_retains_live_pins_sidecar_and_gc_refusal_until_retry_clears`, and `real_kvm_live_family_last_child_pin_barrier_and_gc_reclaim`); clean-target `cargo clippy --workspace --locked -- -D warnings` rc 0 with 3 pre-existing warning diagnostics (fuse-backend-rs 1, nydusd 2); explicit `fs_only` stage re-runs 4 real-KVM fs_only tests and 14 fs_only-filtered tests PASS with 2 `fs_only_nonforkable_tests`. The `driver` stage (1475 checks PASS) drives real `agentvfs-sandbox serve --backend fc` live_deferred with real Firecracker/nydusd/memsnap/guest: Phase 2 core root/Diff/rollback/dual-UFFD restore/rollback-restore/stop/recover/restart, plus family fork from root and Diff at scale 2/4/8 (root2 1.449 s wall, 74.8/71.1 ms loads, child restores 1.229/1.718 s; diff2 1.579 s, 73.7/73.2 ms; diff4 1.638 s, 70–80 ms; diff8 2.080 s, 99–119 ms; total child store bytes 11.39/11.42/22.77/45.97 MB), nested depth-3 fork from a child checkpoint (1.740 s, load 68.8 ms, layers [child,parent]), fresh intermediate nested fork with no mid checkpoint (`fn-mid`/`fn-grand` primary mem.pack absent before fork, 1.429 s, load 67.0 ms, grandchild depth 1, layers [mid,root], root FS/RAM inherited, unlanded mid live write absent, child checkpoint/restore exact), mid-stop-first then parent rollback making the required Diff target non-head-reachable and root GC refused/blocked by the live leaf pin (`runtime-fork-3807234-38`, manifest alive, leaf FS/RAM exact) followed by leaf stop/recover/cold layered restore exact, restored root pins re-acquired, pins/all owners cleaned and post-stop GC succeeding, per-child serve fork (1.034 s, loads 206.6/208.5 ms) with parent continuation checkpoint depth 2, and pure preboot-FC warm pool (fc_warm=2; restore claimed warm slot pooled=true 1.198 s, replenish; killed warm slots -> explicit `spawn_cold` fallback new pid pooled=true + replenish; pooled child fork + checkpoint/restore/reclaim; pool dirs/roots/processes removed); zero orphan/leak/pin counts (driver process/socket/fd/stale-fd counts 0, 9 phase3 cleanup checks, 28 store roots); debug-profile measurements only — PSS 50 ms samples peaks runtime 86.2 MB, nydusd 49.5 MB, firecracker 230.4 MB, memsnap 190.6 MB, full-tree snapshots 412.8/414.9/629.0/1069.4 MB (root2/diff2/diff4/diff8) and per-child 657.7 MB; 4921 store opens (memsnap 545, nydusd 1901, runtime 2382, other 93) across 28 store roots; 33 split legs with `hash_walk_ms` root 169.368/Diff 48.519; compression label `runtime-live-deferred-store-v3-format3-compressed`. The `fault` stage (257 checks PASS, `evidence/swapproof.json`) retains the Phase 2 swap-clean proof (guested `/memfd:guest_mem` smaps `Swap` 0→65536 KiB via real `MADV_PAGEOUT`; host-global swap 3,674,832 KiB context-only), crash-during-capture, missing-UFFD and restore-abort cases and adds fs_only/pool/invalid-child fork refusals, per-child failure isolation, child FC/nydusd/socket-loss isolation and parent nydusd authority-loss recovery. The `recovery` stage (303 checks PASS) covers SIGKILL crash/restart layered parent+children CAS recovery, crash mid-fork, stale socket/lease refusal, pool crash recovery/FC socket loss, and the new `kill_before_readiness` scenario (102 `krf/kfc/krs` checks): SIGKILL in family-serve, child-FC and cold-restore-FC pre-readiness spawn windows leaves the persisted wrapper/service orphan, then restart/recover reaps it with CAS truth intact, zero sockets/locks/orphan/pin leaks and exact restore/guest RAM/FS. Runtime-backed `gate14` passes `linear` (4 checkpoints, 28 probes), `reset` (3 checkpoints/3 rollbacks, 45 probes) and `fanout` (2 fork rows × 4 loaded children, 8 child logs, A4 store bound) with `runtime_adapter=true`, `parentless_live_root=true`, `legacy_file_baseline=false`, no file memory calls and teardown zero leaks. Legacy gates are regression-only (`runtime_path_evidence=false`) and never Runtime-path evidence: gate9e 15/15 (`GATE9E_REGRESS=0`; nested regressions are separate stages), gate31 28/28, gate35 27/27, gate31-process 3/3 and gate38 2/2 PASS; prerequisite-BLOCKED (with exact `why` in `evidence/legacy-gates.json`, never promoted to PASS): gate9c/gate9d (linked worktree's `thirdparty/firecracker` submodule uninitialized, required by their unconditional nested FC vmm unit tests), gate10 (missing benchmark venv, C++ daemon build and writable `/sys/fs/cgroup/chess-det`) and gate12 (hardcoded worktree `ROOT/target` debug binaries and vendored Firecracker debug build absent; QEMU11 absent would internally SKIP t1). Instrumentation off/on ABBA (A1 off/B1 on/B2 on/A2 off) passes with identical binary hash sets across all four runs; medians recorded only (off/on root checkpoint 1.293/1.850 s, Diff 1.472/1.974 s, fork wall root2 0.899/1.612 s, diff2 1.068/1.518 s, diff4 1.020/1.679 s, diff8 1.331/2.071 s, pool restore 0.841/1.193 s; on runs sample ~31.7k PSS records, ~4.9k store opens and 32 split legs; off runs omit PSS/store/split/snapshot records), no performance improvement is claimed and it is not an equal-scope Phase 0/legacy or family-vs-per-child/pool performance comparison. `selftest` 13/13 (invalid stage, FAIL rc propagation, blocked prerequisites, driver verification failure, insufficient test count, provenance mismatch, adapter hook, corrupted fixture digest, binary-copy mismatch including special modes, malformed binary-copy manifest, recovery verification failure, adapter fork contract; negative cases assert nonzero summary/provenance failure and no Phase 3 claim). Retained limitations: debug-profile worktree binaries with the pinned release Firecracker; legacy gates are regression-only with four prerequisite-BLOCKED gates recorded honestly; ABBA toggles external instrumentation off/on only; the p162 uncompressed RefCache dedup result is not extrapolated to compressed stores; the repo-authority GC refusal surfaces as `invalid_input` without the detailed CasError text while the live pin file, preserved target manifest and post-pin-release GC reclamation are verified directly; CLI/driver measurements are single run (medians only from ABBA), not an improvement claim; no Phase 4 work or claim is made.

**Phase 4 — optimization of established FC live deferred root preparation and memory density.** *Scope:* optimize the Phase 2 parentless live root path after correctness (capture/settle, daemon/VM startup, pool reuse), remove repeated `MemStore::open` (shared read-only handles/manifest-head), tune prefault policy without weakening fail-closed, reduce root/parent materialization and child private pages, replace serial watcher with event-driven dispatch preserving coalescing/reconnect, evaluate compressed-store capture dedup only with evidence; shared-page design stays separate; never bypass swap-clean pre+post root interval guard, post-fetch retry/no-invalidate contract, or fail-closed bounds for performance. *Reuse:* MemStore/manifest-head, prefault-plan and memserve prefetch/family paths, census/PSS monitors, p162 harness, authority event/poll patterns. *Exit:* reproducible equal-scope improvement on identical host/protocol, raw samples; correctness unchanged; compressed-store behavior explicit; no semantic upgrade from performance alone. *Tests:* after Phase 3, Runtime-path FC live deferred equivalents for root/Diff checkpoint/restore/rollback/fork/family/recovery with dirty/DAX/GC/fault injection and fs-only regression; retain root pre/post interval/post-fetch/resume-fence tests; interleaved ABBA with distinct binary hashes. Legacy full gates (file/QEMU/sync/block/fork) are regression-only, not Runtime-path evidence. *Metrics:* root decomposition (boot, live root capture, dirty settle, prefault, split), restore/rollback/fork latency, full-tree PSS/role (server/ublk/nydusd/memsnap/FC), store opens/time, watcher queue latency, capture/hash_walk by compression/workload.

**Phase 5 — caller migration, standalone-gate adaptation, and retirement of duplicated orchestration.** *Scope:* migrate `FcAgentvfsAdapter` lifecycle/checkpoint/transaction logic to Runtime for v1 FC live deferred/fs-only, including Runtime-aware gate14 driver with parentless live root (no file `_baseline_full`); keep replay/fixtures/scoring/validation/matrices in Python drivers; move guest control-channel host end into Runtime while `replay_driver.py` remains guest workload; collapse env knobs into typed config plus shim; adapt standalone gates (`gate31-mixed-sandbox`, `gate35-live-merge-back`, etc.) to drive Runtime or keep legacy regression with Runtime equivalents; retire duplicate adapter state machines; keep legacy file/QEMU/sync/block compatibility/regression; preserve swap-clean pre+post root interval/post-fetch guards; keep wire/CLI compatibility for gates/SDK. *Reuse:* harness/replay_driver/fixture registry, gate scripts, SDK dogfoods, legacy adapter as differential oracle. *Exit:* no hidden adapter-only state machine; Runtime-path FC live deferred and fs-only driver/equivalents pass, including migrated harness cells and gate14 via parentless live root; legacy full gates never Runtime coverage; §6/§13/§15/§18 synced. *Tests:* full Rust suite/clippy; Runtime-path FC live deferred and fs-only driver/equivalents; gate14 linear/reset/fanout only via Runtime-backed FC live deferred config with parentless root; standalone-gate Runtime adaptations; fault injection and ABBA suite; SDK dogfood. Legacy full gates (`gate9c`/`gate9d`/`gate9e`, `gate10`/`gate12`, `gate31`/`gate35`/`gate38`) and repository gates (`gate47`/`gate48`) are compatibility/regression, not Runtime-path coverage. *Metrics:* no duplicated ownership, reduced env-knob count, lifecycle/prepare/restore/fork/PSS improvement versus Phase 0 with raw evidence, zero runtime-only recovery state.

### 18.7 Compatibility, observability, and guardrails

**Compatibility contract to preserve.** nydusd virtio-fs CLI/HTTP routes, JSON fields, status shapes, `agentvfs checkpoint branch=... root=... objects=...` log lines, `AGENTVFS_MEMSERVE_SOCK` semantics, and SIGTERM/SIGUSR1 behavior; Firecracker API paths, UFFD bare-JSON + `SCM_RIGHTS` handshake, vhost-user-fs protocol features and device-state blobs; memsnap CLI flags/output lines (`captured`, `landed`, `SERVED_PEER`, `SERVED_CHILD`, manifest-head, split/serve arguments); authority line JSON/CLI/SDK and store layouts (`data.pack`, `mem.pack`, `meta.log`, `writer.lock`, store formats 2–5, AVC1–4, AVPA/AVPB, PublishIntent v1). Unknown/foreign versions fail closed before ref publication. An `AGENTVFS_RUNTIME=rust`-style switch runs Runtime and legacy adapter side by side until Phase 5; gate9d grep dependencies need compatible lines or a reviewed gate update. Legacy file/QEMU/sync/block stay in named legacy config/gates, not Runtime v1 coverage.

**Observability.** Runtime emits phase timings, receipt statuses, per-role PSS/process metrics, store-open counts, watcher queue latency, dirty/page/prefault/swap-proof pre/post interval refusal counts, post-fetch retry/stop/restore outcomes, manifest depth, and child exit reasons. Performance evidence uses interleaved ABBA runs, equal scope labels, retained raw samples and binary hashes, and an external `/mnt/disk` retention/repro policy. No unmeasured number is promised as a result.

**Guardrails.** One Runtime process/state machine; std thread/sync primitives; no new database/storage format/async framework; no merge/rebase/fan-in/remote/auth/GC/plugins/RAM merge in Runtime; single writer per store; Rust-only, C++ untouched; block arm excluded; Python replay/fixture/scoring excluded. VMM-in-authority, FUSE/vhost-in-Runtime, or multi-writer packs return to design review.

**Open questions.** Runtime packaging (crate vs in-workspace module/bin); state-file fields/retention; guest control channel (legacy serial vs future vsock/guest-agent); authority↔runtime lease ownership for host/mixed stores; whether metric/log lines are versioned; evidence retention outside git; shared-page design after Phase 4. TLS and per-branch ACLs remain mandatory before untrusted deployment.

## References

Active implementation: `src/agentvfs/`, `src/vendor/nydus/`, `src/vendor/rust-vmm/`, `thirdparty/firecracker/`, and `benchmarks/agent-state/kernel-dax/`. Legacy reference only: `src/cas/`. Design and evidence: `docs/design/agent-state-as-a-file.md`, `docs/roadmap.md`, `docs/superpowers/specs/`, `docs/superpowers/specs/2026-11-26-agentvfs-collaboration-completion-design.md`, `scripts/`, and `out/`.

External references: [virtio-fs specification](https://github.com/oasis-tcs/virtio-spec/blob/master/device-types/fs/description.tex), [Linux virtio-fs documentation](https://www.kernel.org/doc/html/latest/filesystems/virtiofs.html), and [fuse-backend-rs](https://github.com/cloud-hypervisor/fuse-backend-rs).
