# AgentVFS Phase 4: Boot, Mutate, and the Durability Contract

- Status: proposed
- Date: 2026-07-29
- Implements: `docs/explore.md` revision 3, Phase 4 and Gates 3–4
- Builds on: Phase 3 spec + implementation notes (as-merged), the Phase 2.5
  single-file CAS spec

## Context

Phase 3 delivered a guest that mounts and reads a RAFS base through the
AgentVFS layer (Gate 2), with the full mutation surface implemented and
unit-tested. Phase 4 turns that into a bootable, writable root filesystem and
— the phase's real deliverable — **says exactly what durability means**, then
proves the system behaves that way under crashes.

Current mechanics, verified 2026-07-29:

- Guest `write` → staged per handle → `flush`/`fsync`/`release` →
  `persist_staged` → `write_blob` (pack append, **no fsync**) + WorkingTree
  upsert (in-memory). `fn fsync` is literally `self.flush(...)` today
  (`vfs.rs:2244-2252`): guest fsync currently buys nothing.
- Commit exists only as a test-level composition:
  `serialize_working_tree_v2` + `ObjectStore::write_ref` (the pack backend's
  `write_ref` already enforces the ordering rule: data fsync → head record →
  meta fsync). No `AgentVfs::commit()`, no daemon hook.
- nydusd has a graceful `SIGTERM` path (`main.rs` `sig_exit`), no checkpoint
  hook; `SIGUSR1` is unused.
- Restart rebuilds the WorkingTree from the branch ref (the
  `remount_reads_committed_tree` test proves the mechanics).

## The durability contract

Three tiers. Everything the system does maps to exactly one.

### Tier 1 — Visible

A write that reached the backend and was persisted (blob appended to
`data.pack`, WorkingTree upserted). Happens at `flush`, `fsync`, `release`,
and — because `WRITEBACK_CACHE` is not advertised — effectively at `write`.
The guest and host see it. It is **volatile**: lost on any backend restart
(the tree is memory-only until Tier 3) and on host power loss (no fsync yet).

### Tier 2 — Durable bytes

Guest `fsync`/`fdatasync`/`fsyncdir`, or `O_SYNC` writes: the payload is in
the **fsynced prefix of the pack files** (data before metadata, the pack
ordering rule). It survives host power loss *as a pack record*. It is still
not reachable from the tree: after a restart without a Tier 3 checkpoint, the
file is absent and the blob is unreachable garbage that compaction reclaims.
This is exactly git's `hash-object -w` versus ref update, and it is stated
plainly because databases care: **fsync orders bytes into the store; only a
checkpoint makes the filesystem durable.**

### Tier 3 — Committed

A checkpoint: serialize the WorkingTree (v2), write the tree objects, advance
the branch ref — one `write_ref` call, which is the pack engine's atomic
durable boundary. After a checkpoint returns, restart state equals checkpoint
state, exactly. Checkpoint is atomic with respect to filesystem mutation: a
write lands entirely before or entirely after the serialization boundary
(the WorkingTree lock is held across serialize).

Checkpoint triggers (v1):

1. clean daemon shutdown (SIGTERM — checkpoint before exit);
2. explicit operator/test trigger (SIGUSR1);
3. internally before any Phase 5 branch operation and at Phase 6 fork
   quiesce (those phases call `commit()` themselves);
4. optionally, periodic auto-checkpoint — `checkpoint_interval_secs` in the
   mount config, default 0 (off). It is a tuning knob, not part of the
   contract; Phase 7 numbers decide the shipped default.

### Crash and restart promises

- `kill -9` or power loss at **any** point → the store opens (pack recovery
  truncates to the consistent prefix), the tree is the last committed ref,
  and everything since is **absent, not partial**: no half-written files, no
  size/content skew, no corruption markers.
- `SIGTERM` ⇒ checkpoint ⇒ restart loses nothing acknowledged before the
  shutdown began.
- Guest `fsync` ⇒ Tier 2 only. A restart before the next checkpoint does not
  contain the file. (Tested, not just documented.)
- `O_SYNC` file ⇒ every write is Tier 2 (persist + pack fsync inline). Slow,
  correct, and the strongest per-file guarantee short of checkpointing.

### Why `WRITEBACK_CACHE` stays off

With writeback the guest page cache holds writes the backend has never seen,
so a checkpoint can capture a tree the guest would consider mid-write — the
Phase 0 torn-tree problem recreated at VM scale, plus an unbounded guest-side
loss window the contract cannot even describe. Without it, writes reach the
backend synchronously and "since the last checkpoint" is a precise, testable
window. Revisit only with Phase 7 numbers and a guest-agent flush protocol;
if the metadata latency budget cannot be met without writeback, that is a
Phase 7 finding, not a Phase 4 shortcut.

## Gate 3 — boot from the layer

`scripts/gate3-boot.sh` (same harness pattern as gate0/gate2): the initramfs
insmods virtiofs, mounts the layer, and **`pivot_root`s into it** — the guest
root *is* the AgentVFS mount; the initramfs only carried the loader. Then it
runs a command via the normal dynamic-loader path (no explicit loader
invocation — that was Gate 2's crutch): `/bin/bash -c 'echo
GATE3_FIRST_COMMAND; ...'`, with `/proc`, `/sys`, `/dev` remounted inside.

Measurement: host timestamps QEMU launch; poll the guest log for the
`GATE3_FIRST_COMMAND` marker; boot-to-first-command = marker time − launch
time. Report 3 consecutive runs. This is the number Phase 7's
boot-to-first-command baseline compares against, so the script must be
idempotent and reusable.

## The mutation ladder

`scripts/gate4-mutate.sh` — each rung runs in-guest against the mounted
layer, then is asserted host-side (payloads in `data.pack`, plus a new
`store_dump` host helper, below, reading the branch tree). Rootfs: the gate2
ubuntu fixture extended ("workbench") with host-built **static** binaries
(sqlite3 from the amalgamation, a small probe) — no guest network, no root
required, reproducible.

1. **Metadata + small files** — burst of creates, stats, renames, unlinks;
   host asserts tree state.
2. **Executable replacement** — run a static binary from the layer, overwrite
   it, run it again; new output observed (copy-up + exec-of-replaced).
3. **Archive extraction** — `tar xf` a prepared archive (~1,000 files with
   hardlinks, symlinks, a fifo); listing and content spot-checks.
4. **Build-like read/write mix** — many-file generate/compile-shaped I/O via
   a static "mini-build" probe (a true in-guest gcc build needs a fatter
   rootfs than no-root assembly allows; the narrowing is documented, and
   Phase 7's build workload uses a full image).
5. **Database** — static sqlite3: table + 10k rows across transactions
   (fsync-heavy), `PRAGMA integrity_check` after; reused by the crash matrix.
6. **Large and sparse** — a 512 MiB `dd` file (staged whole-file: backend RAM
   = file size, documented); sparse-beyond-1 GiB **fails with `EFBIG`** —
   the Phase 3 v1 limit, asserted not discovered.
7. **Random writes** — `dd conv=notrunc` at random offsets; content verified
   host-side.

## Crash / restart matrix (Gate 4)

`scripts/gate4-durability.sh`, asserting the contract tier-by-tier. Rows 1–4
also exist as fast in-process Rust tests (drop-without-commit = crash;
`AgentVfs::new` again = restart) so the semantics regress in CI without QEMU.

1. `kill -9` during write load → restart → tree == last checkpoint; store
   opens clean; no partial files.
2. `kill -9` immediately after an acknowledged guest `fsync` → restart →
   file absent from the tree (Tier 2 ≠ Tier 3); payload present in the
   durable pack prefix (`store_dump --orphans`-style check).
3. `SIGTERM` during write load → daemon checkpoints and exits → restart →
   everything acknowledged before the signal is present.
4. `SIGUSR1` mid-load → more writes → `kill -9` → restart → tree == the
   SIGUSR1 boundary.
5. Checkpoint-loop crash (kill during repeated checkpoints) → restart → ref
   at a consistent previous value, store opens (pack crash-case 6 at system
   scale).
6. sqlite integrity after rows 1–4: the DB opens and
   `PRAGMA integrity_check` passes at the checkpoint state.

## Code deliverables

1. **`AgentVfs::commit(&self) -> io::Result<Hash>`** — serialize WT v2 +
   `write_ref(branch)`; atomic at the WT lock; callable while mounted.
2. **Tier-2 fsync** — `fsync`/`fdatasync`/`fsyncdir` persist then fsync the
   pack files (whole-pending fsync; subset precision is not needed, the
   fsync covers everything appended so far). `flush` stays Tier 1.
   `O_SYNC` handles persist+fsync per write.
3. **nydusd hooks (marked blocks)** — checkpoint on SIGTERM before shutdown;
   SIGUSR1 → checkpoint. Log line per checkpoint (branch, root hash, object
   count) — the guest-log greps depend on it.
4. **`src/bin/store_dump.rs`** — open a pack store, print the branch tree
   (paths/hashes/sizes), stat one path, and list orphaned objects (durable
   blobs no tree references). Host-side assertions for the ladder and the
   matrix; Phase 5 will reuse it.
5. Rust restart-matrix tests (rows 1–4 in-process) in `tests/vfs.rs` or a new
   `tests/durability.rs`.

## Pseudo-filesystem path list

The guest mounts these separately; the layer never serves them. Documented
here and echoed in the gate3 initramfs init:

- `/proc` (procfs), `/sys` (sysfs), `/sys/fs/cgroup` (cgroup2),
- `/dev` (devtmpfs), `/dev/pts` (devpts), `/dev/shm` (tmpfs),
  `/dev/mqueue` (mqueue),
- `/run` (tmpfs), `/run/lock` (tmpfs),
- `/tmp` (tmpfs — policy choice; a tmpfs `/tmp` keeps scratch writes off the
  CAS and out of checkpoints).

Consequence, not oversight: device nodes, sockets, and pid files under these
paths never enter the WorkingTree, so checkpoint/rollback never captures
transient kernel state.

## Testing and exit criteria

- `cargo test -p agentvfs` green incl. the in-process restart matrix;
  `cargo build --workspace` green.
- `GATE3_PASS` with boot-to-first-command numbers for 3 runs.
- `GATE4_PASS` for every ladder rung and every matrix row.
- The contract above is the reference; **any test/system disagreement is a
  code bug or a contract amendment, decided explicitly.**

## Risks

1. **Checkpoint latency under write load** — full-tree serialization per
   checkpoint; fine at 3.5k entries, unmeasured at 100k+. Phase 7 bounds it;
   an incremental checkpoint format is the escape hatch, not Phase 4 scope.
2. **SIGTERM-during-checkpoint** — the hook must serialize with in-flight
   FUSE requests (worker threads are still up). The marked block checkpoints
   before workers drain; ordering validated by matrix row 5.
3. **Ladder fidelity** — rungs 4's narrowing (no real gcc) is accepted;
   overstating it is the failure mode, so the script prints exactly what ran.
4. **Static-binary fixture drift** — sqlite3/probe builds are host-toolchain
   outputs; the script rebuilds them when absent and records versions.

## Open questions

1. `checkpoint_interval_secs` default (0) — Phase 7 evidence may justify a
   nonzero shipped default.
2. Should Tier 2 be narrower (fsync only the named file's objects)? The pack
   fsync is whole-file anyway; the only saving would be skipping meta sync —
   measured as noise at this scale; revisit if Phase 7 disagrees.
3. Whether `store_dump` grows into the Phase 5 control client or stays a
   debug tool — Phase 5 decides; nothing here depends on the answer.

## Implementation notes (as-merged, 2026-07-29)

1. **Gate 3 uses busybox `switch_root`, not `pivot_root`** — `pivot_root(2)`
   rejects the initramfs rootfs as old root (`EINVAL`); `switch_root` is the
   tool built for exactly this. Root fstype asserted `virtiofs`.
2. **Chain-complete WorkingTree (bug found by rung 2, fixed).** Sparse
   overlay deltas under base directories were silently dropped at commit —
   the serializer only links directories present as WT entries, and the C++
   never hits this (its trees are always fully materialized). Fixed at
   mutation time: `ensure_ancestors(path)` synthesizes virtual Tree entries
   (attrs from RAFS when the path resolves there) marked with a fourth
   reserved attrs key `agentvfs.virtual`; `getattr`/`getxattr`/`listxattr`
   fall through to live RAFS values for such dirs, preserving pre-commit
   semantics exactly. Call sites include `unlink`/`rmdir` (whiteouts are
   upserts too). Empty virtual dirs may linger until the next commit
   (documented, harmless). Regression tests carry a negative proof
   (neutering synthesis fails exactly the base-dir commit tests).
3. **Bounded daemon shutdown (bug found by row 3, fixed).** Upstream
   `VirtiofsDaemon::wait()` hangs on SIGTERM — forever with no frontend
   (listener thread holds the daemon mutex in `accept()`), and until VMM
   disconnect with a live one. Evidence: `/proc/<pid>/task/*/wchan`. The
   Phase 4 SIGUSR1 thread was exonerated. Marked-block fix: shutdown runs on
   a worker thread; the main thread waits 2 s, then forces `exit(0)` — sound
   because the shutdown checkpoint has already committed by then.
4. **Serializer atomicity:** `serialize_working_tree_impl` was restructured
   to read one locked snapshot (the two-pass version could serialize a state
   that never existed under a racing type-swap mutation).
5. **`CheckpointHandle`** (Arc wt/store + branch) is the v1 control-plane
   form instead of `Arc<AgentVfs>` — fuse-backend-rs 0.14 has no
   `BackendFileSystem for Arc<T>` impl. Phase 5 replaces it with API-socket
   control.
6. **Measured v1 cost:** staged whole-file writes — nydusd VmHWM 2.66 GB for
   one 512 MiB `dd` (~5× file size); sparse beyond 1 GiB correctly fails
   `EFBIG` and leaves a size-0 tree entry. Motivates Phase 8 chunk
   addressing.
7. Gate-3 fixture init mounts devtmpfs **before** any `/dev/null` redirect —
   the layer returns `ENXIO` for device-node opens (Phase 3's pure-metadata
   special files), which otherwise aborts the mount command.
8. Test (e) of the in-process matrix accepts the empty blob as a consistent
   boundary state: `create`/`ATOMIC_O_TRUNC` persist an empty file before
   the first flush — a "before the write" state, not a tear.
9. Boot-to-first-command on this host: ~1.7 s (1,799/1,745/1,689 ms),
   including ~50 ms poll overhead — the Phase 7 baseline compares against
   this fixture, not an absolute number.
