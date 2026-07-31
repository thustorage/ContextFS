# AgentVFS Phase 7.5: readdir/opendir Fast Path — Gate 7 C1 Response

- Status: implemented (as-merged 2026-07-30; Gate 7 re-run **7/7 PASS** —
  3 consecutive runs + 1 independent verification; budgets unchanged since
  the 2026-07-30 pre-run declaration)
- Date: 2026-07-30
- Responds to: Gate 7's C1 finding (`docs/explore.md` Gate 7 result stamp);
  the Phase 7 spec's failure-handling section names this as a new phase with
  its own spec. **Gate 7's budgets are frozen — the code changes, the
  budgets do not.**

## Context

Gate 7 (6/7) failed C1: `readdir` sweep p50 4.4–9.0× stock nydusd (budget
2×), every rep of every run; the A0 attribution row proved it layer cost,
not the 1.0 s timeout policy. lookup/stat/open are within budget.

## Verified facts (checked 2026-07-30, against e08e9c5)

- Hotspot 1: `merged_children` (`src/agentvfs/src/vfs.rs:1804`) iterates the
  **entire** writable tree per call via `wt.for_each_including_deleted`
  (`working_tree.rs:332`), filtering with `direct_child_name` — O(tree)
  (~11.6k entries in Gate 7's run) per `opendir`, and again per
  rmdir/rename emptiness check (`vfs.rs:2610,2665`).
- Hotspot 2: `dir_snapshot` (`vfs.rs:1852`) re-loads every base-child RAFS
  inode (`sb.get_inode(ino).get_attr().mode`) although `merged_children`
  already loaded that same inode in the RAFS child walk
  (`dir.get_child_by_index`, `vfs.rs:1836`) — a double load per base child,
  and Gate 7's corpus dirs are 100% base children.
- The `WorkingTree` is two sorted `BTreeMap<Vec<u8>, Entry>` maps (base +
  delta, `working_tree.rs:66-77`) with a two-pointer merged iteration —
  a `BTreeMap::range` over a path prefix yields exactly a dir's subtree in
  O(subtree) with **no new state and no invalidation surface**.
- Overlay-child attr reads are **not** a hotspot: `read_attrs_opt`
  (`vfs.rs:1392`) returns `empty_attrs()` unless the entry has a side-table
  (`attrs: Option<Hash>` — xattrs/device/link_group only).
- `ChildKind` (`vfs.rs:681`) is private with exactly 3 uses (dir_snapshot +
  two emptiness checks). Plain `readdir` needs only name/type/nodeid per
  child; `readdirplus` legitimately consumes attrs and is out of scope.

## Diagnosis record (corrected 2026-07-30, after Gate 7 re-run 1)

Changes 1–2 below landed and **did not move the number** (Gate 7 re-run 1:
C1 still 4.7–6.6×) — real inefficiencies, but not the dominant cost. The
instrumented in-process bench (`src/agentvfs/tests/bench_readdir.rs`,
`#[ignore]`d, 20 dirs × 100 base children + 10k-entry overlay tree)
decomposed the 831 µs sweep: dir-path lookup 4 µs; `opendir` 830 µs;
`readdir`/`releasedir` ~0. Inside `opendir`: wt range walk ~0 µs, base-child
`get_attr` 13 µs/100, table get-or-alloc loop 74 µs/100 — and
**`get_child_by_index` ×100 = ~685 µs**. Each `get_child_by_index(idx)`
**rescans the dirent array from index 0** (vendored
`direct_v6.rs:1203`), so the `for idx in 0..count` loop is **O(n²) per
directory**. Stock nydusd's `do_readdir` (`rafs/src/fs.rs:280`) uses
`walk_children_inodes` — a single pass with no per-child rescan — which is
why arm B's sweep is ~0.4 ms in-guest.

Change 3 (the single-pass walk) then landed: Gate 7 re-runs improved
2.5 → 1.9 ms but C1 still failed. An **op-count probe** (temporary per-op
counters in the layer + a marker-bracketed probe VM) settled the rest:
**the guest kernel serves getdents via FUSE_READDIRPLUS exclusively**
(1000 `ls` sweeps → 2,002 OPENDIR + 4,002 READDIRPLUS + **2 plain
READDIR**, both at mount) — and the layer's `readdirplus` re-resolved
every child **by name** (`resolve_node` + `entry_for`, ~7 µs/child native,
≈19 µs in-guest), while stock's `readdirplus` does a cheap cached
`get_inode` + `get_inode_entry`. Change 4 (by-nodeid fast path, below)
closes that: in-process readdirplus sweep **878 → 368 µs**.

## Design (three changes, nothing else)

1. **Prefix-range children iteration.** New `WorkingTree` method
   `for_each_child_including_deleted(dir, f)`: under one tree-lock hold
   (identical lock discipline to `for_each_including_deleted` — the
   Control → handles → tree → store order is untouched), range both maps
   over `[dir_prefix, prefix_successor)` and run the existing two-pointer
   merge (delta wins per key, Deleted reported), invoking `f` only for
   *direct* children (`direct_child_name` filter; grandchildren are
   skipped by the filter, not visited). Root dir keeps today's whole-tree
   behavior (its subtree is the tree) — bounded, not a regression.
2. **Kill the double base-child inode load.** `ChildKind::Base(ino)`
   becomes `ChildKind::Base { ino, mode }`: `merged_children` captures
   `mode` from the child inode wrapper the walk already builds, and
   `dir_snapshot` drops its second `get_inode` per base child. Overlay
   branch unchanged (group/base-prefix keys need the block; it's cheap via
   `Option<Hash>`).
3. **Single-pass base-child walk (the dominant fix, per the diagnosis
   record).** `merged_children`'s RAFS child loop switches from
   `for idx in 0..count { get_child_by_index(idx) }` (O(n²) — each call
   rescans from dirent 0) to `walk_children_inodes(0, handler)` — the same
   single-pass dirent walk stock nydusd's own `do_readdir` uses. The
   handler receives the same lightweight inode wrapper, so `get_attr` is
   cheap (measured ~0.1 µs/child); `.`/`..` are filtered; overlay
   precedence and tombstone shadowing are unchanged (walk inserts with
   `or_insert` after the wt pass, exactly as before). In-process bench:
   **831 µs → 171 µs** per 100-child sweep (10k-entry tree).
4. **By-nodeid `readdirplus` (the remaining fix, per the op-count probe).**
   `readdirplus` takes its per-child lookup ref directly on the opendir
   snapshot's nodeid (`table.get` + `add_lookup`) instead of re-resolving
   the child **by name** through `resolve_node`. Ref accounting is
   unchanged — one nlookup ref per returned plus entry, dropped on
   unconsumed/error entries, matching the forget protocol (the
   `open_handle`→`add_lookup` distinction is covered by
   `readdirplus_takes_refs_plain_readdir_does_not` and
   `forget_stress_never_underflows_never_reuses_and_drains`). Staleness
   contract unchanged (stale-by-design snapshot; deleted children skipped
   via the node flag; a renamed child reports under its old name — the
   staleness class the design already sanctions). In-process readdirplus
   sweep: **878 µs → 368 µs**.

Merge-order semantics are preserved exactly: overlay/tombstone entries
insert first, RAFS children `or_insert` after, `Hidden` filtered last;
opaque/deleted early-return unchanged. `readdirplus`, lookup/stat/open,
and the mutation paths are not touched.

## Done conditions

1. `cargo test -p agentvfs --locked` green, including new tests:
   - WorkingTree-level: a 10k-entry tree with one 3-child dir —
     `for_each_child_including_deleted` visits **exactly** the 3 direct
     children (callback count == 3, proving O(children)); lexicographic
     neighbors (`/a/b2`, `/a/b-backup`) and grandchildren are not visited;
     base+delta merge and Deleted reporting match `for_each_including_deleted`
     on the same tree.
   - vfs-level: existing readdir/rename/cookie/tombstone tests stay green
     (readdir_merged_and_cookies, readdirplus_takes_refs_plain_readdir_does_not,
     the rename/base-prefix suite) — semantics unchanged.
2. `cargo clippy --workspace --locked -- -D warnings` (2 known pre-existing
   vendored-nydusd warnings remain, untouched).
3. **Gate 7 re-run** (FORCE, 3 consecutive + 1 independent verification,
   frozen budgets): C1 passes all reps of all runs; C2–C4, E1–E3 still pass.
4. **Gate 5 and Gate 6 re-runs**: unchanged pass (the touched code is on
   the rollback-rebuild and fork-restore paths' directory view).
5. explore.md stamped next to Gate 7's entry with before/after numbers —
   the narrowing and its closure read as one record.


## Implementation notes (as-merged 2026-07-30)

### Gate 7 re-run result — the narrowing is CLOSED

3 consecutive runs + 1 independent verification of the final harness
(warmup boot + in-guest pre-roll + spec-conformant median evaluation),
all **GATE7_PASS (7 checks)**, rc=0; Gate 5 (12/12) and Gate 6 (8/8)
re-passed unchanged on the merge candidate; `cargo test -p agentvfs`
158/158; clippy clean (2 known vendored warnings).

| Check | Before (Gate 7) | After (re-run, medians across 3 runs + verify) |
|-------|-----------------|------------------------------------------------|
| C1 lookup | ≤1.7× warm, rep-1 artifacts | 0.914–1.785× (budget 2×) |
| C1 stat | ≤1.6× warm | 0.693–0.850× |
| C1 open | ≤1.7× warm, rep-1 artifacts | 1.385–1.897× |
| C1 readdir | **4.4–9.0× FAIL** | **0.986–1.502×** |
| C2–C4, E1–E3 | pass | pass (unchanged ranges) |

In-process anchors (`tests/bench_readdir.rs`, 10k-entry tree, 100-child
dirs): plain sweep 831 → 171 µs (4.9×); readdirplus sweep 878 → 368 µs
(2.4×); dir-path lookup 4 µs; `releasedir` ~1 µs.

### What shipped (vs the three-step design above — all four changes)

1. `WorkingTree::for_each_child_including_deleted` — prefix-range,
   subtree-bounded merged iteration (`working_tree.rs`); the full-scan
   `merged_for_each_locked` refactored onto a generic `merged_walk`.
2. `ChildKind::Base { ino, mode }` — mode carried from the walk's inode
   wrapper; `dir_snapshot` no longer re-loads base-child inodes.
3. `merged_children`'s RAFS walk uses `walk_children_inodes` (single
   pass) instead of the O(n²) `get_child_by_index` loop.
4. `readdirplus` takes its per-child lookup ref by nodeid
   (`table.get` + `add_lookup`) instead of re-resolving by name.

Plus the diagnostic bench `src/agentvfs/tests/bench_readdir.rs`
(`#[ignore]`d; ro/rw corpus + opendir/readdir/readdirplus sweep timings).

### Lessons recorded

- **Falsified hypotheses are part of the record**: the opendir-scan
  hypothesis (changes 1–2) landed with tests and did not move Gate 7 at
  all; the O(n²) walk (change 3) moved it 2.5 → 1.9 ms; the op-count
  probe (READDIRPLUS-only guest) found the rest (change 4). Each step
  was verified by a gate re-run, not by reasoning.
- **Ref-kind discipline**: the first by-nodeid draft used
  `table.open_handle` (open-handle refs) where the forget protocol needs
  nlookup refs (`table.add_lookup`) — caught immediately by
  `readdirplus_takes_refs_plain_readdir_does_not` and
  `forget_stress_never_underflows_never_reuses_and_drains`.
- **Measurement environment is part of the gate**: rep-1 lookup/open
  outliers (up to 3.7× in one verify rep) persisted with identical
  daemon CPU per rep (utime 8.4 vs 7.9 s) and across all code changes —
  the host's `powersave` frequency ramp (1.4–1.8 GHz idle → 5.3 GHz).
  Harness responses (Phase 7 spec deviations 8–10): discarded warmup
  boot, in-guest pre-roll, and the spec-conformant median evaluation.
- Overlay-dir sweeps remain ~390 µs/100 native (vs 171 µs base) — the
  `get_or_alloc` path for overlay children; diagnostic only, no budget
  row exercises it; revisit if a future workload shows it.
