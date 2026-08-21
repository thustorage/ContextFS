# Phase 56–58 design: the capture arc — stale-safe live capture, block-arm verb diet, gate isolation

- Date: 2026-08-21
- Status: design approved for spike (Phases 56, 57, 58 — one leg at a time)
- Inputs: three design digests written this session against `explore` @
  `b82b194` (see References) and an audit of the AgentENV baseline
  (kvcache-ai's Firecracker + overlaybd stack)
- Closes (p56): the p49 STALE-PROVEN stale-inherit hole in the live split —
  the recorded residual of §4af
- Feeds (p58): the twice-stamped standing contingency — "If c46 breaches
  THESE the stamped response is gate-environment isolation (cgroup slice/IO),
  never another numeric bump" (`scripts/gate24-block-hybrid.sh:92-94`, also
  `:67-69`)

## Sequencing rule (pre-registered, house rule from the c46 saga)

**Never change two capture variables in one gate run.** The p50/p51/p53 saga
(gate24 STAMPED #2, `scripts/gate24-block-hybrid.sh:36-69`) changed the
capture default and fought an unattributed environment at the same time; it
took three failed verification runs and five instrumented-and-falsified
mechanism hypotheses to unscramble which variable owned the breach. The legs
are therefore strictly ordered, each holding every other variable fixed:

1. **p56** changes capture *correctness* on the fs-arm live path
   (pre-fault in-pause). Its gate: the p49 oracle flip + p47 fs-arm A/B
   regression. Block arm untouched (stock capture).
2. **p57** changes the *shape of the block-arm checkpoint verb* (async
   harvest), default-off knob, stock capture retained. Its validation is
   unit + dedicated digs + A/B; gate24 untouched until p58.
3. **p58** changes the *environment* (cgroup isolation) and only then
   re-baselines gate24 and evaluates the block-arm live flip (the p53
   opt-in). No code delta rides in the p58 gate runs beyond what p56/p57
   already landed.

No leg lands while another leg's gate is in flight. p57's Q4 (does the block
arm also flip to live capture?) is answered by p58, not by p57 — the gate24
budget history says: never both in one re-baseline.

## Problem

Three problems, one per leg, all on the capture path:

1. **The live split inherits stale chunks (p49, STALE-PROVEN).** The live
   split's mincore walk (`walk_live_pages`,
   `src/agentvfs/src/memsnap_fc.rs:576`) reports an absent slot for a page
   that was evicted to swap, and absent slots inherit the parent manifest's
   chunk hash (`memsnap_fc.rs:414-419`) — so a page re-dirtied in the guest,
   then swapped out, then captured at a pause, reads back the *parent's*
   bytes at restore. p49's fault-free oracle
   (`scripts/spike/p49-stale-inherit-oracle.py`) proved it on the same paused
   instant: live **STALE**, stock **STALE** (FC's own mincore-Diff fallback
   carries the same hole), pread-emulation **FRESH** (§4af,
   `benchmarks/agent-state/baselines-config.md:217`). Operating bound:
   needs ~27 GiB competing host anon pressure AND a re-dirtied page held
   swapped through the pause — never observed in any 6-cell A/B, but proven
   reachable. The fix must not cost what the pread fix costs: pread-per-slot
   measured 2.3× on the full-resident 4 GiB shape (1.59→3.70 s) and
   **6.7–12×** on the thin post-restore shape.
2. **The block-arm checkpoint verb is fat.** Recorded walls: checkpoint
   **1114 ms block vs 345 ms fs** (§4p, gate24 run4, pytest-dev scale); the
   same record: rollback 275 vs 393 ms, forks 4.83/17.16 s block vs
   5.35/28.58 s fs. Post-p36 the harvest's in-verb decomposition (§4z,
   dedicated digs) is copy 9–52 ms + parse 129–206 ms + apply 10–59 ms +
   verb proper ~16–31 ms; and the RAM half dominates the wall: stock
   block-arm create+split today is 1.5–3.3 s dedicated (p54 dig, §4af),
   present=diff=1,048,576 pages — every stock checkpoint pays a full ~4 GiB
   file round trip. Live's verb-e2e win measured 2.23–2.59× on the block arm
   (§4ae/p47) vs 1.19–1.72× on the fs arm — the large e2e lever is live
   capture, which the p50–p53 saga scoped to the fs arm only.
3. **The gate environment is a recurring confound.** All three c46 breaches
   (STAMPED #1/#2/#3, `scripts/gate24-block-hybrid.sh:19-94`) were
   environment-class confusions: p54's same-hour dedicated dig proved
   2.5–3.5×/4–9× tail/checkpoint inflation with zero code delta. The bench
   device hosts measured tenants right now: docker (`/mnt/disk/docker`, 4
   containers), `openclaw-gateway` at 11.8% CPU, plus this agent session —
   the gate's "Host must be otherwise idle" precondition is routinely
   violated. The stamp's own named remedy is isolation, not another budget
   bump.

## Evidence anchors

- Leg 1 digest: `/tmp/p56-leg1-digest.md` — the kvcache patch's file-by-file
  anatomy, the target fork's divergences, the capture path, host capability
  measurements (all verified this session against `/tmp/kvc-fc` @
  `dcb1186c` and `thirdparty/firecracker` @ `a6d4e8f7`).
- Leg 2 digest: `/tmp/p56-leg2-digest.md` — the checkpoint verb path, the
  harvest decomposition, the ordering/durability surfaces, the async design.
- Leg 3 digest: `/tmp/p56-leg3-digest.md` — gate24's structure/stamps,
  p47-live-ab.sh, host isolation capability (all measured this session).
- Ground-truth records: §4p/§4x/§4z/§4aa/§4ae/§4af in
  `benchmarks/agent-state/baselines-config.md`; the honest-run protocol in
  `docs/explore.md:966-984`.
- AgentENV audit: `thirdparty/AgentENV` @ v0.1.3 (`7f4a9b9`) and the
  kvcache-ai FC fork `/tmp/kvc-fc` @ `dcb1186c`.

## Leg 1 — p56: stale-safe live capture via in-pause `KVM_PRE_FAULT_MEMORY`

### What gets ported, and from where

The source is the kvcache-ai Firecracker fork, clone `/tmp/kvc-fc`, branch
`v1.15.1-patch`, HEAD `dcb1186cf03649783ffafc75fdeb93ffa3f21dbb` "feat: add
KVM pre-fault memory API (#18)" — 13 files, +1241/−4, rebased onto v1.15.1
(`2a6598dc`; `git describe` = `aenv-deps-1-gdcb1186c`). The sibling commit
`90288c39` "expose dirty memory ranges" (GET /vm/dirty-memory-ranges) is an
aenv-deps release that **predates** the pre-fault API and is NOT part of the
port; `8c42a29d` (a guest-memory-regions RPC) had only its `--stat`
inspected — content UNVERIFIED.

The patch's load-bearing facts (leg 1 digest §1, from `git show dcb1186c`):

- New `src/vmm/src/vstate/prefault.rs` (602 lines): the UAPI
  (`KVM_PRE_FAULT_MEMORY_IOCTL = 0xc040_aed5`, `_IOWR(KVMIO 0xAE, 0xd5,
  struct kvm_pre_fault_memory)`; struct `{gpa, size, flags, padding:[u64;5]}`
  with a compile-time `size_of == 64` assert; `KVM_CAP_PRE_FAULT_MEMORY =
  236`), range validation (non-empty, no zero-size, gpa AND size 4096-aligned,
  checked adds), page-balanced splitting across `min(pages, vcpus)` workers,
  and the ioctl loop that reads kernel progress from the mutated
  `request.gpa/size` (EINTR → retry; no progress → error).
- **The ioctl is a vCPU ioctl and must run on the owning vCPU thread**: the
  patch routes it as a `VcpuEvent` through each vCPU's event queue, sends ALL
  work before receiving ANY response (concurrent kernel faults across vCPU
  threads), and drains with a **blocking** recv — no timeout, because a
  timed-out response would sit in the queue for the next Resume/SaveState to
  mis-consume. This structure is load-bearing; do not "simplify" it into a
  VMM-thread ioctl call.
- `Vmm::pre_fault_memory`: paused-only (`VmNotPaused(VmState)` otherwise),
  **DRAM-only RAM validation** — every range must be covered by regions with
  `region_type == GuestRegionType::Dram`; a `Hotpluggable` (virtio-mem)
  region is rejected even when its KVM slot is plugged ("plugged-slot
  coverage is not a safe proxy for guest-owned memory") — and a capability
  gate (`KVM_CAP_PRE_FAULT_MEMORY` via the KVM **system** fd).
- API: `PUT /vm/pre-fault-memory` with body
  `{"ranges":[{"gpa":<int>,"size":<int>}]}`; `204 No Content` empty on
  success, `400` + the standard Error envelope otherwise. The server does
  NOT sort/merge/dedup ranges. Two new seccomp ioctl rules (KVM_CHECK_EXTENSION
  with arg2=236; `0xC040AED5`) in BOTH
  `resources/seccomp/{x86_64,aarch64}-unknown-linux-musl.json`.

### The target fork is v1.16.0-dev — adapt, don't cherry-pick

`thirdparty/firecracker`, branch `virtio-fs-device`, clean tree, HEAD
`a6d4e8f77b62dd23af13a9ab4e8ff2dcfc6af739` (the pinned gitlink), `git
describe` = `v1.16.0-dev-551-ga6d4e8f77`. The kvcache fork is v1.15.1-based;
the Vmm was restructured in between. Confirmed divergences (leg 1 digest §2,
verified in the target tree):

- `Vmm { instance_info, machine_config, vm: Vm, device_manager }`
  (`src/vmm/src/lib.rs:303-315`); `Vm` is an enum, `Vm::Kvm(Arc<KvmVm>)`
  (`src/vmm/src/vstate/vm.rs:117-120`, `as_kvm()` at `:131`). The port
  navigates `self.vm.as_kvm()` and uses `kvm_vm.vcpus_handles()` (MutexGuard,
  `vstate/vm.rs:227`) and `kvm_vm.guest_memory()` (`:568`).
- **fd confusion hazard**: the capability check must use the KVM **system**
  fd (`arch Kvm.fd`, `src/vmm/src/arch/x86_64/kvm.rs:21-25` — reached via
  `kvm_vm.kvm()`); `KvmVm::fd()` (`vstate/vm.rs:563-566`) is the VM fd and is
  the wrong one.
- **kvm-bindings 0.14.1 already carries the UAPI** — target `Cargo.lock`
  resolves 0.14.1 while `src/vmm/Cargo.toml` declares `0.14.0`; the local
  registry's 0.14.1 sources contain `kvm_pre_fault_memory` (x86_64, arm64,
  riscv64) and `KVM_CAP_PRE_FAULT_MEMORY = 236`. **No dependency bump.**
  aarch64 compiles (the struct is in the arm64 bindings); "aarch64
  unsupported" is a runtime capability error, so BOTH seccomp files must be
  updated.
- `VcpuEvent`/`VcpuResponse` (`src/vmm/src/vstate/vcpu.rs:517-546`) match the
  kvcache pre-patch shape; the `paused()` state machine is at `:301`; the new
  arm slots beside the existing SaveState (`:321`) / DumpCpuConfig (`:338`)
  arms. `memory.rs`'s `GuestRegionType` (`:102`), `region_type` (`:405`),
  `try_for_each_region_in_range` (`:997`) all exist — the DRAM validation
  ports verbatim.
- Route precedent in `src/firecracker/src/api_server/parsed_request.rs`: the
  `(Method::Put, "vm", …)` arm slots beside `(Method::Get, "vm", None)`
  (`:89-96`) and `(Method::Patch, "vm", Some(body))` (`:135`).
- Host capability measured this session: kernel `7.0.0-28-generic`,
  `KVM_CHECK_EXTENSION` for cap 236 returns **1** — the success path is
  exercisable for real here. The introducing upstream kernel version is
  UNVERIFIED (commonly cited v6.11/v6.12; immaterial for this host — the
  capability probe is the authority, not a version string).
- The adapter launches the **debug** binary by default (`AGENTVFS_FC_BIN`
  default `thirdparty/firecracker/build/cargo_target/debug/firecracker`,
  `benchmarks/agent-state/adapters_fc.py:171-172`); the port must rebuild
  debug (and release), commit on `virtio-fs-device`, bump the gitlink, update
  the knob table row and the adapter's unpatched-FC loud-die message
  (`adapters_fc.py:1260-1268` currently names `a6d4e8f7`).

### The scoping decision (the one that keeps the pause window alive)

The raw absent set on the thin post-restore shape is ~4 GiB: ~57k present of
1,048,576 pages (§4af). Naively pre-faulting every mincore-absent page would
materialize ~4 GiB inside the pause — the exact cost p49 measured for pread
there (6.7–12×). The pre-fault set is therefore **scoped and gated**:

- **Scope: pagemap-bit-62-swapped ∩ mincore-absent.** The census reads
  `/proc/<fc-pid>/pagemap` (bit 63 present / bit 62 swapped — p49's own
  fault-free oracle method; reading pagemap faults nothing) and pre-faults
  only pages that are mincore-absent AND pagemap-swapped — the
  once-existed-then-evicted set, typically tiny. Known divergence (recorded
  by p49): the PTE view can MISS page-cache-swapped pages FC never mapped; a
  conservative union with "parent chunk non-zero" (readable from the parent
  manifest via the store, `self.mem_base`) closes that at the price of more
  pre-fault bytes. The spec accepts the residual of the pagemap-only scope
  and records it in the verb metrics (`prefault_pages`, absent-vs-prefault
  delta); the parent-manifest union is the fallback if the p56 spike measures
  a divergence in practice.
- **Size gate: a hard ceiling before the call.** If the scoped set's bytes
  exceed a threshold (a fraction of `mem_size`, frozen in the spike before
  the digs), the adapter skips the pre-fault, records the residual
  (`absent_pages`, `prefault_pages=0`) in the checkpoint record, and
  proceeds with today's behavior + a **loud log line** — the §4af "operating
  bound" posture, never a silent degradation.
- **Parentless (full) live splits skip pre-fault entirely** — no parent
  manifest means no inheritance means no staleness to fix.
- mlock of the brokered mapping for the pause window is an alternative
  (~16 ms/GiB measured, §4af), not a component: RLIMIT_MEMLOCK stands in the
  way (>8 MiB default) and it does not compose with the pre-fault design.

### Census → GPA translation

The census walks the brokered memfd, so its page slots are **memfd-offset
space, not GPAs**. The x86_64 two-region layout for the adapter's VM shape
(`{"vcpu_count": 2, "mem_size_mib": 4096}`, `adapters_fc.py:371`): region 0 =
GPA [0, 3 GiB) at memfd offset 0; region 1 = GPA [4 GiB, 5 GiB) at offset
3 GiB (`MMIO32_MEM_SIZE = 1 GiB` per
`src/vmm/src/arch/x86_64/layout.rs:98`; region assembly
`arch_memory_regions`, `src/vmm/src/arch/x86_64/mod.rs:116-158`). Offset
ranges [0, 3 GiB) and [3 GiB, 4 GiB) translate to GPA [0, 3 GiB) and
[4 GiB, 5 GiB) respectively. The adapter mirrors `arch_memory_regions`
host-side (region i's memfd base = cumulative length sum — the same
arithmetic `memsnap_fc.rs:37-44` documents) and **asserts the translated
ranges tile inside Dram regions — loud, never-guess**. The agentvfs fork has
no `GET /vm/guest-memory-regions` API (verified absent in its
`parsed_request.rs` / `rpc_interface.rs`); porting kvcache `8c42a29d` to
query FC instead is optional and UNVERIFIED beyond its `--stat`.

### Wiring (the in-pause sequence)

The pre-fault rides the adapter's existing curl-unix-socket FC channel
(`fc()`, `adapters_fc.py:393-400` — the same channel `PUT /snapshot/create`
uses). The `_checkpoint` live leg (`adapters_fc.py:1206-1373`) becomes:

```
pause → [block arm: harvest] → state-only snapshot/create → broker memfd
→ census (absent ∩ swapped set, offset→GPA translated)
→ PUT /vm/pre-fault-memory {"ranges": …}   (any non-empty response body is fatal, house style)
→ memsnap split --live --incremental --parent-manifest …
→ resume
```

The split's own `walk_live_pages` mincore IS the re-walk — no memsnap change
is required for the minimal fix: pages the pre-fault faulted in read
present and hash fresh; the swapped page is gone. The census moves from
post-split metrics-only (`_live_present_pages`,
`adapters_fc.py:1187-1204` — currently returns only a count, AFTER the
split) to a pre-split driver. New checkpoint-record fields: `prefault_us`,
`absent_pages`, `prefault_pages` (the `m` dict, `adapters_fc.py:1348-1370`)
so the p47 analyzer can attribute the new leg.

### Negative tests and the capability-absent fallback

- Pre-fault while Running → 400 `VmNotPaused`; empty/zero/unaligned range →
  400; GPA in the MMIO hole (e.g. `0x2000_0000`) or crossing a region
  boundary → 400 `NotGuestRam`; hotpluggable overlap → 400; unpatched FC →
  the adapter's loud die with the message updated to name the new SHA.
- **Capability-absent host (`KVM_CHECK_EXTENSION` 236 == 0): current behavior
  + a loud log line, never silent.** The adapter probes the capability at
  init (or first live+prefault use) and records `prefault=unsupported`; the
  capture proceeds exactly as today. Same posture for an `EOPNOTSUPP` from
  the ioctl on a capable host (kvcache's own integration test tolerates it
  for vCPU-mode restrictions): die loudly with the residual recorded — the
  recommendation is die-loudly, not record-and-continue.
- UFFD interaction, stated for the record: pre-faulted pages become resident
  and mapped in KVM PTs; on a uffd-restored VM the in-pause position (after
  restore, before next split) keeps the pre-fault and uffd-pending regions
  disjoint — pre-fault never runs on a uffd-pending range because the census
  only ever names absent∩swapped pages of the *current* brokered memfd.

### Validation (leg 1)

1. **Oracle flip — the acceptance bar.** Extend
   `scripts/spike/p49-stale-inherit-oracle.py` with an **ARM4 "prefault"** on
   the same paused instant: census (absent set ⊇ {S}) → `PUT
   /vm/pre-fault-memory` (S's GPA range) → pagemap/mincore re-verify S
   PRESENT → `split --live --incremental --parent M0` → join → verdict must
   be **`FRESH-new-bytes`** (control S2 = C1; the fault-in triangle read
   still B). Keep ARM1 (live, expected STALE without the wiring) and ARM3
   (pread) as references.
2. **Fork tests**: `cargo test` in `thirdparty/firecracker` — prefault unit
   tests (incl. the UAPI layout asserts), api_server parse/route tests,
   integration tests (state validation + recovery + repeated calls,
   multi-vCPU split preservation + control-channel reuse, hotplug rejection,
   MMIO-hole `NotGuestRam`). UNVERIFIED: whether the target's `test_utils`
   helper signatures match kvcache's — check during implementation.
3. **A/B regression**: `bash benchmarks/agent-state/p47-live-ab.sh` (fs arm,
   3+3 interleaved, both arms pinned `AGENTVFS_FC_LIVE=1/0` by the script
   `:56-62`) — all standing gates green; live `live_hash_us` inside the p55
   envelope (0.32–1.84 s); `prefault_us` does not inflate `latency_us` (the
   pause window) on the reset dig's full-resident shape (the scope is empty
   there — that is the point); `present_pages` unchanged within noise.
4. **End-to-end**: `bash scripts/gate24-block-hybrid.sh` — c46-off fs-arm
   cells confirm `live:true` with the new metrics; budgets unchanged
   (STAMPED #3: median ≤ 900 / max ≤ 1100 ms).

## Leg 2 — p57: block-arm async harvest (the checkpoint-verb diet)

### The split

Today the block arm's `_checkpoint` (`adapters_fc.py:1206`) runs the ENTIRE
harvest inside the pause+freeze window via the daemon verb
(`src/vendor/nydus/service/src/fs_service.rs:385-428` → `CheckpointHandle::
commit()` `src/agentvfs/src/vfs.rs:1637-1681` → `BlockShared::
harvest_checkpoint` `src/agentvfs/src/image_builder.rs:145-225`: sparse copy
of the live upper → `parse_upper` on the copy → `apply` → serialize +
`write_ref` → `finish_checkpoint` naming + builder kick). p57 splits that:

- **`capture_upper()` — in-verb** (inside the pause+freeze window):
  metadata check + `sparse_copy` to `.copy-<pid>` (the copy already
  `sync_all()`s, `image_builder.rs:422`). Measured cost: **9–52 ms** (§4z).
  The Phase 34 freeze contract (guest `os.sync()` + FIFREEZE before the
  ATVERB post, `replay_driver.py:391-412`) already guarantees the copy
  instant is consistent — jbd2-checkpointed home blocks == fs state.
- **`land_harvest()` — post-verb, while the guest runs**: `parse_upper` +
  `apply` + baseline install + the caller's serialize/`write_ref` +
  `finish_checkpoint`. Runs as a daemon worker with latest-only discipline
  (mirroring the existing `ImageBuilder`/`builder_loop`,
  `image_builder.rs:550-645`) or driven by an explicit adapter POST through
  the existing control mutex — owner open question Q3.
- **Verb protocol**: the checkpoint verb gains a mode (or a verb pair
  `checkpoint/capture` + `checkpoint/land`) returning `{pending_id,
  copy_ms}` in-verb and root+harvest counters at land time;
  **backward-compatible sync mode = today's behavior**, default-off knob
  (`AGENTVFS_FC_ASYNC_HARVEST=1`-style) per house style, like every phase
  gate since 25.
- **Ordering guard**: a pending-land counter under the control mutex; every
  tree-mutating verb (rollback, `rollback_with_delta`, `branch_select`, next
  commit) **force-lands any pending capture first, synchronously** —
  identical cost to today at those boundaries, correctness unchanged.
- **Durability watermark**: per checkpoint k, `CAPTURED` (durable copy
  exists; CAS not advanced) → `LANDED` (root committed, upper named, builder
  kicked). `ckpt_root`/`ckpt_snap`/`ckpt_manifest` are set only at LANDED;
  the verb response carries the watermark. Crash in CAPTURED = the
  checkpoint never existed (`.copy-*` is GC-safe by name). Rollback/fork to
  k requires LANDED → force-land first.

### What improves, and what does not (honest accounting)

- **Improves — the checkpoint verb only**: sheds parse (129–206 ms) + apply
  (10–59 ms) + verb proper (16–31 ms) ≈ **155–295 ms per verb**. The copy
  (9–52 ms) stays in-verb by design — it is the freeze-point capture.
- **Does NOT promise parity with the fs arm**: the 1114 vs 345 ms gap is
  RAM-dominated — stock create+split is 1.5–3.3 s dedicated (p54) and stays
  (until/unless the block arm flips to live capture, which is p58's
  question, not p57's). The large e2e win on the block arm still requires
  combining with the live split (2.23–2.59×, §4ae) — and the p50–p53 saga
  is the recorded caution for that combination in-gate.
- **Rollback walls do NOT improve**: the rollback's tail harvest must land
  synchronously (the delta needs the landed before-tree;
  `adapters_fc.py:1523-1535`, "the block arm's CAS lags the live upper…
  the in-place apply must SEE them [tail writes] to undo them"). Async
  harvest helps the CHECKPOINT verb only. This scope is accepted as
  designed, not as a shortfall.
- **Durability semantics genuinely weaken**: today a checkpoint verb's
  return guarantees the full triple (root committed + upper copy named +
  RAM manifest written — triple-durable-at-return). Under the watermark, a
  returned CAPTURED label is durable-as-a-copy but not rollback-able until
  landed. Practical exposure is host-crash-only (dig steps are ~16 s apart);
  the owner must sign off on the window (Q2).

### Hazards (with handling)

1. **Post-verb parse reads the COPY, not the live upper** — content
   consistency preserved by construction (freeze-point copy). The hazards
   are the ordering ones below and the returned root's meaning.
2. **Rollback racing a pending land**: the in-place tail pre-checkpoint IS a
   harvest; `rollback_with_delta`'s before-map (`vfs.rs:2624`) must see the
   landed tree → force-land under the control mutex at every
   rollback/fork/branch_select. The guest apply (rbapply/rbdrain,
   post-thaw) is unaffected — it runs against the LANDED tree's pack.
3. **Fork while a land is in flight**: `_fork` reads
   `uppers/upper-<proot>.img` and the root (`adapters_fc.py:1769/:1778`) →
   force-land before the per-child copies; the triple artifact is immutable
   once named.
4. **The split's `--fs-root` coupling** (the one hard coupling): the RAM
   split takes `--fs-root fs_root` (`adapters_fc.py:1294/:1332`) and the
   adapter asserts verb-root == store-ref (`:1276-1278`). Under async, the
   only root available at split time is the PRIOR committed root. Options:
   (a) split with the prior root + a watermark link (`pending_root_of`),
   relaxing the equality check to a watermark check (the manifest's fs_root
   is pairing metadata; grep found no restore-path consumer in
   memserve/memsnap — UNVERIFIED beyond those greps); (b) land before the
   split but after RAM create (keeps the pause long); (c) defer the fs_root
   write to manifest v-next. Recommend (a) — owner decision (Q1).
5. **Baseline identity across async lands**: `HarvestBaseline` keys on the
   LIVE upper's (dev,ino) + fs-UUID (`image_builder.rs:198-206`); async does
   not change the live upper's identity, but two captures must not
   interleave (capture k+1 before land k) — latest-only force-land
   discipline, same as the builder's kick.
6. **Image GC vs pending captures**: `.copy-*` staging names are never swept
   by construction (`image_builder.rs:279-333`); still add pending-capture
   roots to the `gc_images` keep set for belt-and-braces, and `ensure_image`
   at generation boundaries force-lands first.
7. **Verb-record consumers**: gate24's c46 checks read `tail_harvest`/
   `harvest` fields from verbs-detail.jsonl — split the fields and keep both
   in the verb record (land metrics stamped post-verb via the `post_verb`
   hook, `adapters_fc.py:891-910`, which already does off-verb pool work).
8. **In-gate environmental sensitivity**: async land adds post-verb host I/O
   (debugfs spawns, store appends) — the same class the p51/p52 spikes
   falsified as live-rollback mechanisms but which stains in-gate walls —
   validate dedicated-first (the p54 protocol).

### Validation (leg 2)

1. Unit/integration (`src/agentvfs/tests/block.rs`): extend
   `two_checkpoint_accumulation` (`:1010`) — async capture/land produces
   byte-identical roots vs the sync path; force-land on rollback/fork paths;
   drop-between-capture-and-land recovery (the next verb lands or fails
   loudly, never fabricates); baseline continuity (reused counts match the
   sync run); `gc_images` with a pending capture (copy kept, landed root
   pinned).
2. Dedicated 26/26 reset digs ×3 (idle host, the §5 command): rc_validation
   0, dead_slots=0 at every checkpoint, harvest counts deterministic,
   trees match normalized vs the sync arm.
3. A/B 3+3 interleaved async on/off, stock capture; metric honesty like the
   live flip (§4ae precedent): document the new semantics, and a
   land-complete timestamp proves the post-verb tail claim.
4. gate24 re-baseline is deferred to p58 — p57's own validation is unit +
   dedicated + A/B, so the verb change and the environment change never ride
   the same gate run (the sequencing rule).
5. Fork/rollback stress: reset dig (forces tail lands) + the fork fanout
   cell + the standing p42 drain battery; one keep-sandbox run inspecting
   `uppers/` staging hygiene (no orphaned `.copy-*` after teardown).
6. Crash drill: kill the daemon between capture and land (SIGKILL at a
   staged delay), restart, verify the adapter surfaces the CAPTURED label
   loudly and the next verb recovers (mirrors the Phase 20
   kill-during-append cells).

## Leg 3 — p58: gate-environment isolation + block-arm live re-baseline

### The isolation shape (primary)

The host: systemd 255, cgroup v2 unified (`/sys/fs/cgroup` cgroup2fs;
cpuset/cpu/io/memory controllers enabled at root and both slices), 24 CPUs,
60 GiB RAM, bench device `/dev/nvme0n1p1` (259:1, NVMe) — everything the
gate touches (store packs, sandboxes, upper images, OUT trees, fixture) is
on that one ext4. Blockers measured: **no user manager for uid 1000**
(`systemctl --user` fails; linger needs root once) and **sudo is
interactive-only** (`sudo -n -v` → password required). So isolation =
root-assisted transient scope, no persistent config:

```
sudo systemd-run --scope --unit=agentvfs-gate-iso \
  -p CPUAccounting=yes -p IOAccounting=yes -p MemoryAccounting=yes \
  -p AllowedCPUs=6-23 \
  -p IOWeight=9000 \
  -p IOReadBandwidthMax=/dev/nvme0n1p1:1200M \
  -p IOWriteBandwidthMax=/dev/nvme0n1p1:1200M \
  -p MemoryHigh=40G -p MemoryMax=48G \
  -- sudo -u zzh env OUT=/mnt/disk/agentstate/gate24-p58-iso \
       bash scripts/gate24-block-hybrid.sh
```

Property-by-property honesty (leg 3 digest §1):

- `AllowedCPUs=6-23` (18 of 24): keeps the observed user-session noise
  (openclaw-gateway 11.8% CPU) in the complement — **reduces collision
  probability, not an enforcement shield**.
- `IOWeight=9000` (range 1–10000, default 100): the gate takes the
  proportional lion's share under contention vs other weighted cgroups;
  does nothing vs unclassified/root writers.
- `IORead/WriteBandwidthMax` (io.max on 259:1): a hard cap on the GATE's own
  I/O — a politeness bound + determinism envelope, **not a shield from other
  tenants**. The value must come from a measured dedicated-dig throughput
  +~50% headroom (measure; do not guess — UNVERIFIED what the p54 dig
  actually saturated). UNVERIFIED until the dry-run: whether systemd accepts
  the partition node `/dev/nvme0n1p1` (confirm io.max shows `259:1 rbps=…`
  in the scope).
- `MemoryHigh=40G`/`MemoryMax=48G` on this 60 GiB host: keeps reclaim off
  the gate's warm packs while bounding the pathological case; incidentally
  shrinks the p49 stale-inherit precondition (competing ~27 GiB anon
  pressure) for in-scope processes. Too-low MemoryHigh evicts the gate's
  page cache (p51 falsified cache pressure as THE mechanism but tails still
  move with it) — 40G/48G is the starting point, not a law.
- Inner `sudo -u zzh`: the outer sudo only creates the scope; all
  OUT/store files stay owned by zzh. sudo being interactive-only means a
  human launches isolated gates — decide who (open, recorded below).
- Evidence capture: snapshot the scope's `{cpu,io,memory}.stat` into the OUT
  tree post-run — doubles as noise telemetry (io.stat per-device bytes,
  cpu.stat throttling, memory.pressure PSI).
- **The measured noise source**: docker on the bench device (Root Dir
  `/mnt/disk/docker`, 4 containers running this session) plus the agent
  session itself (kimi-code, cpptools). ext4/jbd2 has no per-cgroup
  fairness; a metadata-heavy tenant can still stall the gate's fsync paths
  (the 0.4–4.1 s burst class, §4af). IO isolation arbitrates, it does not
  shield — the stamp's job is to shrink and CLASSIFY residual noise, not
  eliminate it.

### The fallback (no root at run time): temporal isolation, honestly labeled

- The p54 protocol as the calibration arm: same-hour dedicated dig of the
  gate's exact c46-on command on an idle host
  (`/mnt/disk/agentstate/p54-dedicated-dig` is the shape).
- A read-only noise preflight extending the existing leftover-process guard
  (`scripts/gate24-block-hybrid.sh:142-145`): `docker ps -q` empty;
  `/proc/loadavg`; ~5 s deltas of `user.slice`/`system.slice` `io.stat`
  under a quiet threshold.
- **Every stamp names its environment class** (dedicated /
  in-gate-shared / in-gate-isolated) — all three c46 breaches were
  environment-class confusions.

### The re-baseline protocol (freeze → isolated control → isolated A/B → isolated live-ON → flip)

- **Step 0 — freeze.** Budgets stay at STAMPED #3 (900/1100 ms,
  `scripts/gate24-block-hybrid.sh:34-35`). The isolation leg changes the
  ENVIRONMENT, never the budget. No new stamp until isolated data exists.
- **Step 1 — isolated control gate** (current defaults: fs-arm live, block
  stock), `OUT=/mnt/disk/agentstate/gate24-p58-iso`. Acceptance: PASS 6/6
  AND c46-on walls converge toward the dedicated band (216–283 ms tails)
  relative to the shared-host envelope (p55 [489, 380, 683]; p54 [713, 818,
  415]). **If isolated walls do NOT converge, isolation is not the lever —
  STOP, re-attribute (p54 pattern), do not touch budgets.**
- **Step 2 — isolated p47 block A/B**: same scope, `P47_ARM=block` — the
  script pins both arms (`p47-live-ab.sh:55-62`). Acceptance: 6/6 cells
  clean AND the live verb-e2e advantage ≥2× reproduced (vs 2.23–2.59×,
  `benchmarks/agent-state/out/p47-live-block-ab/ab-table.txt`: live
  2228/2122/2806 vs stock 3553/7409/4978 ms).
- **Step 3 — isolated gate24 with block-arm live ON** (export
  `AGENTVFS_FC_LIVE=1` through the invocation; the fs cells are already
  live), `OUT=…/gate24-p58-live-iso`, then a verification repeat
  `…-live-iso-v2` (the ×2 pattern).
- **Step 4 — flip criteria (ALL must hold; the honest bar):**
  1. Steps 1–3 PASS under the same isolated environment class; gate runs
     ×2 consecutive (the Phase 44 pattern).
  2. A NEW stamp frozen pre-run for live-ON c46 budgets, calibrated on the
     isolated live-ON distribution, tripwire arithmetic stated in the stamp
     (a 2× dedicated-band regression must still trip); 650/2500 and
     650/5000 never reused.
  3. Net-wall accounting recomputed under isolation (STAMPED #2's frame:
     live saves ~2–2.6 s/checkpoint vs ~1.4–1.7 s rollback inflation).
  4. No new risk class carried over: the §4af/p49 stale-inherit hole is
     shared with stock — and p56, if landed, closes it for live before this
     flip is evaluated (the sequencing pays off here).
  5. Consumer sweep: `AGENTVFS_FC_BLOCK` consumers =
     `scripts/gate24-block-hybrid.sh`, `scripts/gate25-cross-host.sh`,
     `scripts/spike/p27-redirect-rename.sh`,
     `benchmarks/agent-state/{adapters_fc.py,p47-live-ab.sh}` (grep).
     gate25/p27 are believed linear-shape (no rollback verbs, §4aa
     precedent) — VERIFY by reading them before this criterion freezes.
  6. Owner approval; the flip lands in `adapters_fc.py:1042-1046` (block-arm
     fallthrough → True), env-table row, new §4 entry; `AGENTVFS_FC_LIVE=0`
     remains the opt-out on either arm.

### The inversion (the payoff)

Under a CLEAN isolated environment, a c46 breach loses the "environment, not
regression" excuse. Attribution digs still come first — but a confirmed
isolated-environment breach IS regression evidence. The environment excuse
expires the day the scope lands.

### The honest-run rules (restated, binding for every leg)

1. Budgets frozen pre-run, recorded in the gate header before the
   verification run.
2. A failed verify run is stamped verbatim (walls, budget, attribution) in
   the script header AND baselines-config, never retconned; superseded bands
   stay stamped as record, "never reused".
3. Re-freeze arithmetic states the regression tripwire: headroom over worst
   observed AND the failure mode that still trips (STAMPED #3: 900/1100 =
   1.26×/1.34× headroom over worst in-gate median 713 / wall 820 — "a 2x
   dedicated-band regression (~970 ms) still trips").
4. Every breach gets a same-hour dedicated dig with zero code delta BEFORE
   any budget change; when no dig explains it, hypotheses are instrumented
   and falsified via negativa (p51/p52: five mechanisms).
5. Verification = **PASS 6/6 ×2** — two consecutive full-gate passes.
6. Default flips: owner-approved, evidence-backed, consumer-swept, recorded
   in the env table + numbered §4 entry; A/B scripts pin BOTH sides so
   defaults can't corrupt the comparison.
7. Fixture hygiene: re-bake dig fixtures before re-baselines that touch
   guest-visible drivers (Phase 37 lesson); NOT needed when only host-capture
   changes (the §4af live precedent — and p56/p57 are host-capture-only).

## Why not the alternatives (for closing the stale-inherit hole)

- **KVM dirty tracking as the capture filter** — the agentvfs stack ran it
  (v6 checkpoint profile) and paid the NPF-storm tax: write-protect re-arms
  per snapshot epoch on this AMD host plus first-touch population — 797k
  NPF exits vs 1.3k qemu in one 18 s probe (§4a,
  `benchmarks/agent-state/baselines-config.md:149`); the fix package turned
  `track_dirty_pages` OFF (Diffs = mincore-resident) and the knob remains a
  profile opt-in (`AGENTVFS_FC_TRACK`, `baselines-config.md:44`). Re-arming
  it to buy staleness-safety re-buys the workload tax the stack already
  paid down.
- **mincore + pread hybrid** (pre-fault by reading content): correctness-
  complete (p49's ARM3 proved FRESH) but priced: pread-per-slot 2.3×
  full-resident (1.59→3.70 s) and 6.7–12× on the thin shape — measured dead
  end, kept as the oracle's reference arm.
- **mlock across the pause window**: ~16 ms/GiB measured, but needs
  RLIMIT_MEMLOCK above the 8 MiB default for a 4 GiB guest — a host-policy
  dependency the adapter cannot set for itself; recorded alternative, not a
  default.
- **AgentENV's tracking route** — proven-but-taxed: kvcache-ai's stack
  carries dirty-ranges plumbing in the FC fork (`90288c39`; the endpoint
  reads KVM's dirty bitmap, `/tmp/kvc-fc` `src/vmm/src/vstate/vm.rs:329-340`)
  and AgentENV ≥ v0.1.3 defaults `track_dirty_pages: true`
  (`thirdparty/AgentENV/src/sandbox/firecracker/config.rs:186`) — stale-safe
  by default at the price of the tracking tax. Every recorded agentenv-fc
  number (§3b, the 7.41 s frame) describes pin `07933a6` + mincore; a future
  re-baseline against ≥ v0.1.3 measures a different baseline on both axes
  (correctness fixed, tracking tax added). Noted for the comparison record;
  not our route for the same reason as the first bullet.
- **AgentENV-style shared read-only base image + per-child CoW overlay for
  fork fanout**: their ublk refcounted template sharing (one memory device
  shared across sandboxes from the same snapshot,
  `thirdparty/AgentENV/AGENTS.md` "Memory snapshot pipeline") is the one
  axis their design beats ours; our store economics already win (1–16 MB per
  4-child fork vs their 0–581 MB dedup-thermal, §A4
  `baselines-config.md:145`). PARKED, design input only — not this arc.

## Non-goals

- No guest-visible change in any leg: p56 and p57 are host-capture-only (no
  fixture re-bake); the guest driver/freeze/drain are uninvolved.
- No daemon/protocol break: p57's verb change is backward-compatible (sync
  mode = today's behavior, default-off knob).
- No rollback-wall work: the rollback tail lands synchronously by design
  (p57 hazard 8); rollback budgets and drain gates ride unchanged.
- No new standing infrastructure: the isolation scope is transient
  (`systemd-run --scope`), not a persistent slice; making an isolated
  wrapper the standing posture is an owner policy question, not a given.
- No FUSE reducers (io_uring backend / passthrough base reads /
  branch-scoped metadata caching) — unfunded; re-evaluate only if the fs arm
  remains default after p57.
- No AgentENV-style overlay fanout implementation — parked (above).

## Open Questions (owner)

From the leg 2 digest, verbatim:

- **Q1** — fs-root pairing choice (the sketch's item 5): is a manifest
  fs_root that names the PRIOR root (plus a watermark link) acceptable, or
  is the strict triple-at-one-instant contract load-bearing for the fabric
  story (gate25/9e cross-host consumers of the manifest's fs_root field —
  UNVERIFIED whether any read it)?
- **Q2** — is the crash window of hazard 4 acceptable, and should the verb
  return early (CAPTURED) or block until LANDED when a rollback/fork
  follows within N ms?
- **Q3** — daemon-worker land vs adapter-driven land (post_verb POST)? The
  daemon worker keeps the ordering guard local; the adapter-driven one is
  easier to observe/gate.
- **Q4** — does p57 also flip the block arm to live capture (the
  2.23–2.59× lever), or stay stock (per the p53 scoping) and take only the
  harvest win? The gate24 budget history says: never both in one
  re-baseline. (This spec's answer: Q4 belongs to p58, after isolation.)
- **Q5** — should the rollback tail's harvest also become capture-only +
  land-inside-the-rollback-verb (same split, forced synchronous land)? No
  wall win (hazard 8) but metric/consistency symmetry.

From the leg 3 digest:

- Who launches isolated gates (sudo is interactive-only; enabling linger
  for `systemd-run --user` also needs root once)?
- Make the isolated wrapper the standing posture and require every budget
  stamp to name its environment class — cheap insurance against a fourth
  breach.
- Confirm gate25/p27 never run block-arm rollback verbs with the flip
  (§4aa says linear; read the scripts before the flip criterion freezes).

## UNVERIFIED items carried from the digests (verify before/at spike time)

1. The upstream kernel version introducing `KVM_PRE_FAULT_MEMORY` (commonly
   cited v6.11/v6.12) — immaterial on this host (cap 236 reports 1); the
   capability probe is the authority.
2. kvcache `8c42a29d` (guest-memory-regions API) content beyond its
   `--stat`.
3. Target `test_utils` helper parity for the ported integration tests.
4. Whether p49's pagemap-scoped swapped-set size was ever recorded (the §4af
   text gives no number under the 27 GiB pressure run) — re-measure in the
   p56 spike.
5. Restore-path consumers of the manifest's `fs_root` field (greps of
   memserve/memsnap found none; greps are not proof).
6. Whether `IOReadBandwidthMax` accepts the partition node
   `/dev/nvme0n1p1`; whether `--slice=` auto-creates a slice on systemd 255;
   actual NVMe throughput to set the io.max cap (measure, e.g. dd
   oflag=direct).
7. What the p54 dedicated dig actually saturated (for the io.max headroom
   arithmetic).

## References

- Leg 1 digest: `/tmp/p56-leg1-digest.md` — in-pause pre-fault port (p56),
  written this session; every fork fact re-verified against the clones.
- Leg 2 digest: `/tmp/p56-leg2-digest.md` — block-arm async harvest (p57).
- Leg 3 digest: `/tmp/p56-leg3-digest.md` — gate isolation + block-arm live
  re-baseline (p58), 2026-08-21, branch `explore` @ `b82b194`.
- Source fork: `/tmp/kvc-fc` @ `dcb1186cf03649783ffafc75fdeb93ffa3f21dbb`
  ("feat: add KVM pre-fault memory API (#18)", 13 files +1241/−4, base
  v1.15.1 via rebase `2a6598dc`); siblings `90288c39` (dirty-memory-ranges,
  in the aenv-deps release, NOT ported) and `8c42a29d`
  (guest-memory-regions, stat-only).
- Target fork: `thirdparty/firecracker` branch `virtio-fs-device` @
  `a6d4e8f77b62dd23af13a9ab4e8ff2dcfc6af739`
  (`v1.16.0-dev-551-ga6d4e8f77`).
- Style/evidence precedent:
  `docs/superpowers/specs/2026-08-19-agentvfs-phase42-block-drain-design.md`.
- Ground truth: `benchmarks/agent-state/baselines-config.md` §3b (agentenv
  pin `07933a6`), §4a (:149 NPF history), §4p/§4x/§4z/§4aa, §4ae (:215),
  §4af (:217); `docs/explore.md` "What Remains Open" (:918-1010) and the
  honest-run protocol (:966-984).
- AgentENV audit: `thirdparty/AgentENV` @ `7f4a9b9` (tag v0.1.3);
  `thirdparty/AgentENV/AGENTS.md` (memory snapshot pipeline, ublk template
  sharing); `thirdparty/AgentENV/src/sandbox/firecracker/config.rs:186`
  (`track_dirty_pages: true` default).
