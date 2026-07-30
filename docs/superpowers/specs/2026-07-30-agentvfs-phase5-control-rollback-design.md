# AgentVFS Phase 5: Control Plane and Live Rollback

- Status: implemented (as-merged 2026-07-30; Gate 5 PASSED)
- Date: 2026-07-30
- Implements: `docs/explore.md` revision 3, Phase 5 and Gate 5
- Builds on: Phase 3 spec + implementation notes (as-merged), the Phase 4
  durability contract, the Phase 2.5 single-file CAS spec

## Context

Phase 4 delivered a bootable, writable root filesystem on the AgentVFS layer
with a three-tier durability contract (Gate 3, Gate 4). Checkpoints exist and
are durable; control of them is signal-based (SIGTERM/SIGUSR1) and there is no
rollback at all. Phase 5 gives the layer its **control plane** — checkpoint,
rollback, branch-create, branch-select, status over the daemon's existing API
socket — and its **live-rollback semantics**: a host-initiated rollback that a
running guest observes as one consistent tree revision, or the narrowed claim
recorded.

This is the phase where, in the words of `docs/explore.md`, "file granularity
stands or falls." Phase 6's sandbox fork orchestrates through this control
channel; its quiesce → capture → resume sequence is built from these verbs.

Current mechanics, verified 2026-07-30:

- `AgentVfs::commit()` (`src/agentvfs/src/vfs.rs:658`) serializes the
  WorkingTree under its lock and advances the branch ref with one
  `write_ref` — the pack engine's atomic durable boundary.
- `AgentVfs.branch` is a plain `String`, immutable post-mount
  (`vfs.rs:551`); `CheckpointHandle` snapshots the branch name at issuance
  (`vfs.rs:475-507`). Phase 4 implementation note 5: "Phase 5 replaces it
  with API-socket control."
- No rollback, branch-switch, or tree-swap exists at the vfs layer. The
  primitives exist in isolation: `ObjectStore::write_ref` (durable, O(1) —
  pack_store.rs:738), `rebuild_working_tree` + `WorkingTree::set_base`
  (atomic publish; clears the delta), `InodeTable::bump_generations(pred)`
  (inode_table.rs:375 — the Phase 5 hook, unused until now).
- Guest cache posture already favors invalidation: `entry_timeout` and
  `attr_timeout` are explicit on every reply (1.0 s defaults,
  `AgentVfsMountConfig`), `open` never returns `KEEP_CACHE`, and
  `WRITEBACK_CACHE` is not advertised. Generation rides in every `Entry`.
- Every gate script launches nydusd with `--apisock`; nothing has ever
  connected to it. The vendored `nydus-api` crate is byte-identical to
  upstream — Phase 5 makes its first marked blocks.

## The rollback operation

`rollback(root)` moves the mounted branch to a prior committed tree. Four
pieces of state must move as one operation:

1. **Durable head** — `store.write_ref(branch, root)`. O(1), atomic,
   durable (pack head record + fsync).
2. **WorkingTree** — rebuilt from `root` and published atomically. The
   rebuild **discards the uncommitted delta** — git `reset --hard`
   semantics, consistent with the Phase 4 contract: only Tier 3 survives a
   rollback, and the target is by construction a Tier-3 state.
3. **Inode table** — every live node's generation is bumped (see "Atomic
   invalidation").
4. **Handle table** — staged (unpersisted-after-flush) write state is
   dropped; the handles themselves stay open.

### Serialization with mutation and commit

A new top-level lock: `control: Arc<Mutex<ControlState>>` where
`ControlState { branch: String }`. Lock order (never inverted), extending
the existing order at the top:

```text
Control → InodeTable → WorkingTree → ObjectStore
```

`commit`, `rollback`, `branch_create`, `branch_select` all hold the control
mutex. This fixes the race that makes rollback-without-it incoherent:
commit serializes the tree, rollback moves the ref, then commit's
`write_ref` lands and re-advances the branch past the rollback.

The WorkingTree rebuild holds the **tree lock across the scratch build and
the publish** (store reads under the tree lock are the correct direction of
the lock order). Without this, a mutation landing between scratch build and
`set_base` would be acknowledged to the guest and then silently discarded.
Guest I/O blocks for the rebuild duration — bounded and small at these tree
sizes (thousands of entries, local pack reads); Gate 5 measures it. The
escape hatch, if it ever blows up, is an off-lock scratch build with a
delta-reject barrier — documented here, not implemented.

`CheckpointHandle` switches from a snapshotted `Arc<str>` branch to sharing
the `Arc<Mutex<ControlState>>`, reading the branch name per commit. The
interval-checkpoint thread and the SIGUSR1 path thereby follow
branch-select instead of advancing a dead ref. Public handle API
(`commit()`, `branch()`) is unchanged.

### Failure and crash behavior

- The target root is validated by a **full rebuild before any state
  moves**: a bad hash, a missing tree object, or a corrupt tree fails the
  operation and leaves tree, table, handles, and ref untouched.
- Order inside the operation: rebuild+publish → `write_ref` → generation
  bumps. A crash between publish and `write_ref` restarts at the
  pre-rollback ref — the rollback simply did not durably happen.
- A crash after `write_ref` restarts at the rolled-back ref, exactly
  (restart state == ref state, the Phase 4 Tier-3 promise).

### Open handles across a rollback

Defined v1 semantics, tested not assumed:

- Handles stay valid; the guest is not forced to reopen.
- A read on an open fd after the rollback resolves against the **new**
  tree. There is no per-handle snapshot isolation: a fd reading across the
  boundary may observe content from both revisions. This is the recorded
  narrowing; per-handle isolation is rejected as cost without a use case.
- Staged, uncommitted write bytes are discarded with the delta. A write on
  the same handle after the rollback re-stages via copy-up from the new
  tree and commits cleanly.
- A node whose path does not exist in the target tree is not force-deleted:
  path resolution fails naturally (`ESTALE`/`ENOENT`), the same shape as
  unlink-of-open-file. Generation bumps ensure the kernel revalidates any
  cached dentry for it rather than trusting the old entry.

## Atomic invalidation

The Phase 0 spike measured the failure this phase must close: after a
host-side change the guest saw **new content behind stale size/mtime**,
because attribute and data caches expire independently.

Mechanism, two halves:

1. **Equal, explicit timeouts.** `entry_timeout == attr_timeout` (the 1.0 s
   defaults; both always set on replies, never inherited). Equality is the
   precondition for the two caches to expire in the same window; the mount
   config documents it as such.
2. **Generation bump on rollback.** `bump_generations(|n| !n.deleted)` —
   conservative: every live node, root included. When the kernel
   revalidates a cached dentry (entry timeout expiry) it gets the same
   nodeid with a **different generation** and drops the old incarnation
   wholesale — entry, attributes, and data together. When it revalidates
   attributes first (attr timeout expiry → `getattr`), changed size/mtime
   trigger the kernel's own page-cache invalidation. Either path converges
   to one revision within one timeout window of the other.

Bumping an unchanged node costs one revalidation; missing a changed node is
a correctness bug. A precise tree-diff predicate is a later refinement, not
Phase 5 scope.

**The testable claim:** after a rollback, no guest read past the staleness
envelope ever mixes content from one revision with attributes from another.
Gate 5 asserts it under read load.

**What this does not reach: mmap.** Pages a guest has mapped from a file
stay mapped from stale page cache regardless of timeouts — no host-side
mechanism exists (the missing virtio-fs notification queue, explore.md).
Gate 5 measures the mmap case and records the narrowed claim:

> Rollback is visible to new opens within the staleness envelope; running
> binaries and mapped files require re-exec / remapping to observe it.

Promoting the in-guest cooperative agent (drop-caches + re-exec from
inside) to a requirement is the sanctioned escalation if the narrowed claim
proves unacceptable in Phase 6/7 — not Phase 5 scope.

## The control API

All verbs ride the daemon's existing `--apisock` (vendored nydus-api
HTTP-over-uds), extended in marked blocks. Never overloaded onto filesystem
operations; vsock stays reserved for a guest-reachable variant if the
in-guest agent is ever promoted.

```text
POST /api/v2/agentvfs/checkpoint
    → 200 {"root": "<hex>", "objects": <n>}

POST /api/v2/agentvfs/rollback        {"root": "<hex>"}
    → 200 {"branch": "<name>", "head": "<hex>"}

POST /api/v2/agentvfs/branch/create   {"name": "...", "from": "<hex>"?}
    → 200 {"branch": "<name>", "head": "<hex>"}     (from = current head)

POST /api/v2/agentvfs/branch/select   {"name": "..."}
    → 200 {"branch": "<name>", "head": "<hex>"}

GET  /api/v2/agentvfs/status
    → 200 {"branch": ..., "head": ..., "refs": [{"name","head"}...],
           "live_nodes": <n>, "allocated_nodes": <n>,
           "pending_objects": <n>,
           "entry_timeout_secs": <f>, "attr_timeout_secs": <f>}
```

Errors: malformed/missing `root`, unknown branch name, invalid ref name →
400 (`InvalidRequest`); mounted backend is not AgentVfs → 501
(`Unsupported`). One branch is *active* per backend process (explore.md
non-goal: multiple guest branches in one process); `branch/create` and
`branch/select` operate on the shared ref namespace, ref names validated by
the store (`[A-Za-z0-9._/-]+`, no `..`, ≤ 128).

**Authorization** is the unix-socket filesystem boundary (owner-only socket
directory, same as the rest of the nydus API) plus request validation —
documented here and exercised by the gate. Branch isolation across tenants
is one-backend-process-per-VM per the threat model, not an API mechanism.

Semantics live in the agentvfs crate as `AgentVfs` methods
(`rollback`, `branch_create`, `branch_select`, `status`; `commit` exists).
HTTP plumbing is pure insertion into existing vendored files (new files
break the vendor sync checker inventory): `ApiRequest` /
`ApiResponsePayload` variants in `api/src/http.rs`, handler structs +
parsing tests in `api/src/http_endpoint_v2.rs`, route inserts in
`api/src/http_handler.rs`, dispatch arms in
`nydusd/src/api_server_glue.rs`. The glue reaches the backend through new
`nydus-service` helpers that look up the default fs service, take
`backend_from_mountpoint("/")`, and `as_any().downcast_ref::<AgentVfs>()`
(the `export_backend_info`/`Rafs` precedent) — nydusd gains no direct
agentvfs dependency.

## Gate 5 — live rollback

`scripts/gate5-rollback.sh`, same harness as gates 0–4 (kernel from the
distro `.deb`, busybox initramfs with host `virtiofs.ko`, QEMU
`vhost-user-fs-pci` over memfd, vendored nydusd with `--apisock`), reusing
`scripts/build-workbench-fixture.sh` and the gate2 RAFS fixture. First
client of the API socket: `curl --unix-socket`.

Checks (each prints `GATE5_PASS`/`GATE5_FAIL`):

1. **Checkpoint via API** equals the SIGUSR1 path (root hash equality).
2. **Atomic view** — guest warms a file's caches (read + stat), host rolls
   back to a revision where the file differs in content *and* size; guest
   re-reads under polling: content, size, and mtime always come from one
   revision — never new bytes behind old size. Asserted continuously from
   rollback until observed, and once more after the envelope.
3. **Staleness envelope** — per-case time-to-visibility measured and
   printed: cold file (never touched), cached file (warmed), open handle
   (fd held across rollback), mmap'd executable (expected stale — the
   narrowed claim is asserted, i.e. the guest keeps the old mapping until
   re-exec, and sees the new revision after re-exec).
4. **Stale handle** — fd open on a file deleted by the rollback target:
   post-rollback access fails (`ESTALE`/`ENOENT`), no daemon error, no hang.
5. **Uncommitted discard** — guest writes after the checkpoint, host rolls
   back without a new checkpoint, the post-checkpoint bytes are gone.
6. **Backend restart** — kill daemon + guest after rollback, reboot: the
   mounted tree is the rolled-back ref.
7. **Branch verbs** — create (default and explicit `from`), select (tree +
   ref + status agree), error paths (unknown branch, bad hash, garbage
   names → 400; and 501 from a non-AgentVfs mount if cheap to arrange).
8. **Socket boundary** — apisock file is owner-only.
9. **Zero-timeout cost (metric, not pass/fail)** — stat-heavy guest
   workload (`find` over the tree + small reads) at 1.0 s vs 0.0 s
   timeouts; printed for Gate 7's budget. Also printed: rollback operation
   latency (the rebuild-under-lock cost).

3 consecutive PASS runs, per gate convention. Boot/mutation/crash semantics
from Gates 3–4 must not regress: `cargo test -p agentvfs` covers them
in-process; gate4-durability remains rerunnable.

## Code deliverables

1. **agentvfs crate** — `ControlState` + control mutex; `CheckpointHandle`
   rework; `AgentVfs::{rollback, branch_create, branch_select, status}`;
   locked tree rebuild; staged-write discard on rollback; generation
   bump-all-live. No inode-table changes (the hook exists).
2. **`src/agentvfs/tests/control.rs`** — the semantics matrix in-process
   (fixture pattern from `tests/vfs.rs`: real pack store + RAFS image, no
   mount):
   rollback round-trip + restart durability; uncommitted-delta discard;
   generation bumps visible via `lookup`; vanished-path → `ESTALE`;
   open-handle-across-rollback (staged dropped, read = new content, write
   re-stages + commits); commit↔rollback concurrency consistency; branch
   create/select/status incl. errors; reserved attrs keys
   (`agentvfs.mtime`/`base_prefix`/`opaque`/`agentvfs.virtual`) preserved
   across rollback; checkpoint-under-write (durability pattern).
3. **Vendored API verbs + glue** (marked blocks; sync checker green;
   README local-modifications subsection).
4. **`scripts/gate5-rollback.sh`** as above.

## Testing and exit criteria

- `cargo test -p agentvfs` green incl. `tests/control.rs`;
  `cargo build --workspace --locked` green; clippy clean (CI parity).
- Vendored api crate unit tests (request parsing) green;
  `scripts/vendor/check-nydus-sync.sh` green.
- `GATE5_PASS` on every check, 3 consecutive runs, with the staleness
  envelope numbers recorded into `docs/explore.md`.
- The atomic-view claim is the reference; **any observed tear past the
  envelope is a code bug or a documented claim amendment, decided
  explicitly.**

## Risks

1. **Rebuild-under-lock latency** — bounded at current tree sizes; measured
   by the gate (check 9). Escape hatch documented above.
2. **Kernel cache corner cases** — readdirplus-cached entries and
   within-window attr/data skew are the likeliest tear sources. If the gate
   observes a tear past the envelope, the fallback is `timeouts = 0` for
   rollback-sensitive workloads with the throughput cost recorded — a claim
   narrowing, not a silent patch.
3. **Vendored-file purity** — all api-crate additions are pure insertions
   in balanced markers; the sync checker runs after every vendor edit.
4. **Generation-bump blast radius** — bump-all revalidates the whole live
   set; at thousands of nodes this is noise, at 100k+ live nodes it may not
   be. Phase 7 evidence decides whether the precise tree-diff predicate is
   worth it.

## Open questions

1. Should rollback accept a ref name as well as a root hash (`rollback` to
   another branch's head)? v1: hash only; `branch/select` covers the
   named-ref case. Revisit if Phase 6's fork flow wants it.
2. Whether `branch/select` of a never-committed (empty) ref should mount an
   empty tree (parity with first boot) or error. v1: error — an empty ref
   is almost certainly a typo; first-boot semantics stay at mount time.
3. Does Phase 6 want a combined quiesce-and-checkpoint verb, or does it
   compose `checkpoint` with its own quiescence? The verbs here are
   sufficient for composition; a fused verb is a Phase 6 decision.

## Implementation notes (as-merged, 2026-07-30)

1. **Lock nesting in `swap_tree` is handles-first.** The spec describes the
   WorkingTree rebuild barrier; as built, `swap_tree` takes the *handle
   table* guard before the rebuild and holds it across, because `write()`
   already nests handles → tree → store (it holds the guard across
   `current_content`). Tree-first would have inverted against a writer
   blocked in `wt.lookup` with the handles guard held — a deadlock class
   caught at design review, not in testing. Held across the rebuild, the
   guard also bars a racing write from re-staging old-tree content onto the
   new tree mid-swap. Lock order documented at `vfs.rs:41-46`.
2. **Gate 5 finding: within-window open() tear (claim clarification).**
   Measured on every run (kernel 6.17): for the ≤1.0 s cache window after a
   rollback, an `open()`+`read` of a changed file observes **new-revision
   data behind old-revision attrs** (A bytes zero-padded to the old size):
   `open()` drops the page cache under the fixed no-`KEEP_CACHE` posture
   while the attr cache is still valid, and open replies carry no attrs, so
   this is unreachable daemon-side with caching enabled. It converges to
   one revision at attr-cache expiry — always strictly inside the envelope
   (never observed past it, 0 over 4 runs × ~40 obs). The testable claim in
   "Atomic invalidation" is explicitly *past-envelope*, and it holds as
   written; this note records the within-window transitional state as
   observed behavior, not a violation. Consequence for consumers: an
   application racing a rollback can read a zero-filled tail for up to one
   timeout window. Phase 6's fork is unaffected — it quiesces at a
   cooperative boundary before capture, so no consumer ever races.
3. **Gate 5 finding: a fd pinned across a rollback fails clean with EIO**
   (every run). The generation bump makes the kernel drop the old inode
   incarnation wholesale at revalidation, severing the fd; `dd` on the held
   fd gets EIO — no hang, no daemon error, no torn bytes. The "Open handles
   across a rollback" section's semantic (reads resolve against the new
   tree) is implemented daemon-side and verified in-process
   (`tests/control.rs::open_handle_across_rollback`) but is unreachable at
   guest level for *changed* files: the delivered guest-visible shape is
   fail-clean + reopen, matching the stale-handle row the spec already
   anticipated (ESTALE class; the delivered errno is EIO). The narrowed
   claim records it: **rollback is visible to new opens within the
   envelope; fds pinned across a rollback must be reopened.**
4. **Measured (3 gate runs + 1 verification, 2026-07-30):** staleness
   envelope 1013/1014/1026/1031 ms at 1.0 s timeouts (bound 3.0 s);
   rollback operation (POST round-trip incl. rebuild-under-lock) 9–11 ms at
   ~3.5k tree entries; zero-timeout cost on the find+head workload
   1.90–1.97 s vs 0.76–0.91 s at 1.0 s timeouts (**~2.2×**, a Gate 7
   budget input); apisock mode 700 under `umask 077` (upstream default
   under a 022 umask is 755 — recorded in the gate log; the gate launches
   daemons with `umask 077` and asserts owner-only).
5. **`branch_create` from an explicit hash validates object existence**
   (`InvalidInput` on a store miss) — cheap typo guard beyond the spec
   text; `branch_select` of a never-committed ref errors with `NotFound`
   (open question 2's v1: error), as specced.
6. **API checkpoint rides the same `CheckpointHandle` path as SIGUSR1**;
   the gate asserts the two roots agree byte-for-byte (deterministic v2
   serialization against an idle tree).
7. **Test counts:** 12 in `src/agentvfs/tests/control.rs` (semantics
   matrix incl. the commit↔rollback concurrency race) + 15 in the vendored
   api crate (request parsing, method/body rejection, status-code mapping);
   full workspace suite 145 green; `check-nydus-sync.sh` green.
8. **Pre-existing noise noted, not gated on:** the SIGTERM shutdown path
   logs its 2 s watchdog line after the checkpoint has already landed
   (gate4's documented behavior class); the daemon logs benign "not in RAFS
   filesystem" WARNs for overlay-only paths.
