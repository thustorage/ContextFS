# Phase 24 — block-hybrid: impact analysis, 19-D design, feasibility verdict

Date: 2026-08-17. Status: SCOPED — pending owner review (the fund/kill gate;
this spec reopens the owner's own 2026-08-15 PARK on 19-D, reopened by owner
instruction 2026-08-17: "research and analyze the impact of block-hybrid on
agentvfs; if beneficial, design and implement it as an option and compare").

Parent records: the Phase 19 spec + outcome (19-S0/S1/S2, §4m); §4i–§4l
(attribution chain); §4n/20-F3 (write-heavy dig); the Phase 21/22/23 DAX
line (the fs arm's current frontier).

## 1. Impact analysis — what the block transport buys, and what it cannot touch

**The win is real and structural.** Every fs-side lever is measured out
(§4h mq refuted, §4i census, §4j–k reducers to Σserve 2.2 s = 12.7% of wall,
§4l TTL refuted): the 2.19× residual vs agentenv is 153k first-touch FUSE
ops/step × per-op transport+guest cost. 19-S2 measured the block arm at
**7.01 s vs 17.33 s median pytest step (−60%), AT the 7.41/8.05 parity
frame** — the only lever that closes the residual, because it removes the
op class rather than reducing its per-op cost. The dig's read:write ratio
(~360 MB vs 1.4 MB per step, §4i) means the data plane dominates; on the
write-heavy 20-F3 shape the fs arm paid +8.4% WR copy while a block arm's
writes stay in-guest — the projected win is at least as large there
(Phase 26 measures, does not assert).

**What it cannot touch (measured, §4m):** the checkpoint/rollback verb walls
are RAM-snapshot-dominated (9–12 s on fsdig8) and identical across arms —
whole-run was 59.6 vs 72.1 s (−17%), not −60%. Fork walls, save_state, and
the cross-host fabric are RAM-artifact-dominated and unchanged. The fabric
stays CAS-native: images are LOCAL derived artifacts, never shipped —
a cross-host child builds its image from the fetched CAS store.

**What it costs (new this phase, all measured below):** a 4.9–6.8 s async
image build per generation; a harvest pass on the checkpoint path (tens of
ms at dig scale); and the semantic-deficit ledger in §5. None of it touches
the fs arm — block mode is a daemon option, default off, store format
unchanged.

## 2. The design (19-D, as refined by the spikes)

CAS remains the sole source of truth. The guest's root is
**overlayfs(lower = RO base ext4 image@root on vda, upper = small RW ext4
on vdb)**; the virtio-fs serve stays side-mounted as the control plane
(the S2 v1 lesson). Drives bind through host-side symlinks.

**State triple per checkpoint: (RAM snapshot, CAS root hash, upper-image
copy + base-image key).** The upper copy is a sparse host-side file copy
taken while the VM is paused (uppers are delta-small: 1.4 MB/step writes +
copy-ups). The RAM image contains the guest's fs caches — consistent with
(image@root, upper@k) *by construction at the same instant*, which is what
makes restore correct without any guest-side cache invalidation.

- **Checkpoint (block mode):** VM paused (existing verb flow) → sparse-copy
  the upper → **harvest** the upper image host-side (state-merge: whiteout
  deletes, opaque-dir wipes, upserts; debugfs batch) → apply into the CAS
  working tree → the existing commit path → kick the async builder for
  image@new-root (latest-only queue; a laggard build just serves the older
  image longer). The guest resumes on the SAME base+upper; the upper is
  NOT cleared (image generations advance only at VM boundaries — a live
  lower swap under a mounted overlayfs is unsound; the harvest at k2 diffs
  the upper against root k1, so per-checkpoint cost stays proportional to
  the new delta).
- **Generation boundaries (boot / restore / rollback / fork):** repoint the
  base symlink to image@root(k) (build on demand if absent), fresh empty
  upper, RAM via the existing memsnap machinery. Children share the RO base
  (multiple FC readers of one file); each gets its own upper copy.
- **save_state / RAM pairing:** unchanged — the image key derives from the
  CAS root hash, so the pairing stays structural.

## 3. Feasibility spikes (the load-bearing unknowns — all PASS)

Spike scripts under scripts/spike/ (p24-*), run 2026-08-17 on the fsdig8
fixture + the vendored FC fork, records under /mnt/disk/agentstate/p24-*.

- **S-a harvest fidelity — PASS.** Guest: overlay root over two virtio-blk
  drives, a deterministic battery (copy-up append, whiteout delete, dir
  whiteout+opaque recreate, file rename, dir copy-up+delete, truncate,
  hardlink of a lower file, symlink, xattr, chown 1234:5678, pure-upper
  ops), then a canonical 68,348-entry walk. Host: debugfs state-merge of
  the paused upper, applied to an image-derived reference; same battery on
  a second reference. **Three-way oracle byte-identical** (uid/gid-
  normalized; the metadata sidecar — type/mode/uid/gid/ms-mtime — exact on
  all 24 harvested entries). Mechanics recorded for reuse: debugfs
  `ls -p -l`/`stat`/`dump` are fully scriptable unprivileged; whiteouts are
  char 0:0 (the only char devices an upper can hold); `i_mtime_extra` is
  ns<<2|epoch; empty dir slots print as ino-0 phantoms; workdir keeps
  whiteout-staging residue on a killed guest (excluded, recorded); rdump
  loses symlink mtimes + hardlink groups (p24-rdump-fix.py restores both
  from one batched `-f` stat pass); paths with spaces need quoted commands.
- **S-b snapshot/restore with drives — PASS.** Full snapshot/create with
  both drives attached: **601 ms** (1 GiB guest); snapshot/load on a fresh
  FC: **10 ms** (+ ~1 s resume-to-check). The vendored fork's persist model
  carries block-device state (virtio/block persist.rs). Restore consistency
  verified: the pre-snapshot upper write is present post-restore, base
  reads fine, post-restore writes land. Generation rebinding: a fresh boot
  on the repointed symlink serves the new image (debugfs `-w` sentinel
  oracle). One contract measured: **snapshot/load must be the FIRST config
  call on the restore FC** (any prior config → 400 "not allowed after
  configuring boot-specific resources").
- **S-c builder cost through the real CAS read path — PASS vs the 10 s
  kill bar.** store_materialize (the in-crate walk: serve path minus
  kernel transport) of the fsdig8 merged view (52,958 files / 3.01 GB):
  **3.9 s blobcache-cold / 1.9 s warm**; mke2fs -d 2.8–3.0 s; **full build
  6.8 s cold / 4.9 s warm**. S0's proxy (3.6 s) slightly understated the
  decode cost; the async-at-checkpoint placement still holds (dig steps
  ~16 s apart; dense auto-checkpoint cadence rides the latest-only queue).
  Recorded route change: unprivileged host FUSE mounts need CAP_SYS_ADMIN
  here (no userns either), so the builder is in-daemon by necessity as well
  as by design — the measurement is closer to production for it.

**Fund bar (pre-registered in the approved plan): all three pass — they
pass. Recommendation: FUND Phase 25.**

## 4. Phase 25 — implementation scope (gated, default OFF)

Daemon (src/agentvfs):
- Config: `agentvfs.block = { "images_dir": ..., "upper_mb": N }` — serving
  option; no store-format change (v3/v4 stores untouched).
- `image_builder.rs`: root-hash-keyed async builder on the S-c path
  (in-crate walk → staging → mke2fs -d), latest-only queue, reuse by
  content key across restores.
- `upper_harvest.rs`: the S-a harvest as a module (batched `debugfs -f`,
  `<inode>`-addressed entries for space-named paths, loud failure on any
  unparsable entry — never fabricate).
- Checkpoint verb (fs_service.rs:385 → vfs commit): in block mode,
  harvest-before-commit while the VM is paused; verb result gains harvest
  counters (files/deletes/bytes/wall).
- save_state (vfs.rs:2207): unchanged; the block mode records its
  base-image key alongside (restore rebinding input).
- Tests: harvest-fidelity units (fixture uppers: whiteouts/opaque/hardlinks/
  xattrs), builder round-trip vs store_dump, checkpoint-in-block-mode commit
  == fs-arm commit of the same op battery, two-checkpoint upper
  accumulation; `cargo test -p agentvfs` + house clippy pins green.

Adapter (benchmarks/agent-state/): `AGENTVFS_FC_BLOCK=1` cell mode — prepare
builds the baseline image, attaches vda(symlink)/vdb, block-overlay initrd
(extend s2-block-initrd.sh), side-mounts the control plane; checkpoint/
rollback/fork rebind symlinks and cycle uppers at generation boundaries.

## 5. Semantic-deficit ledger (recorded, measured in Phase 26 — not hidden)

1. **No Gate-5-style in-place live rollback.** Rollback on the block arm is
   a VM restore (~0.4–1.3 s recorded restore envelope) vs the fs arm's
   ms-class in-place rematerialization (Phase 21). The reset-shape cell
   prices it end-to-end.
2. **Lower-dir rename is EXDEV** on the stock guest kernel
   (CONFIG_OVERLAY_FS_REDIRECT_DIR unset — measured by the S-a battery,
   6.17.0-35). Loud, not silent; the trajectory family never cold-renames a
   lower dir (gate14 matrix evidence). Escapes: REDIRECT_DIR=y in the
   kernel-dax build (widens the kernel fork — owner call), or accept.
3. **File-granular restore/branch inspection stays fs-arm-only** (the
   original Track-B structural point; unchanged, and now the ONLY remaining
   one — the S2 residual question is answered).
4. **Guest RAM cost of the in-guest page cache** is unchanged (the elision
   census, 2026-08-17, priced that separately — NOT FUNDED there either).
5. Image GC: images are derived artifacts (regenerable in ≤7 s); retention
   = keep-per-live-checkpoint or rebuild on demand. No store impact.

## 6. Phase 26 — comparison gate (pre-registered; scripts/gate24-block-hybrid.sh)

Cells: (1) harvest-fidelity oracle (battery → harvested root == fs-arm root);
(2) fsdig8 linear 3+3 interleaved A/B, **bar: wired-arm pytest-step median
≤ 10 s** (the S2 bar must survive the wiring) + content oracle; (3) fsdig8wr
write-heavy A/B; (4) rollback-across-generations correctness + wall vs the
fs arm; (5) fork N=2 shared-image isolation + content oracles + walls;
(6) reset-shape dig end-to-end (the rollback deficit priced in situ);
(7) store-bytes + build accounting. Records: baselines-config.md §4n +
explore.md, verdict either way.

## 7. Risks / non-goals

- debugfs subprocess parsing is a host-side trust surface: gates + unit
  tests bound it; anything unparsable fails the checkpoint loudly (the
  daemon never fabricates tree content — the DAX-lineage rule).
- A Rust ext4 reader is explicitly out of scope for the gated option.
- No production default flip, no Track-B direction change: block mode is an
  opt-in serving option; CAS semantics and the fs arm are untouched.
- Re-run contract after Phase 25: cargo test -p agentvfs, gate13/gate21/22
  spots on the fs arm (default path untouched), house clippy.

## 8. Phase 25 implementation record (2026-08-17, landed)

Daemon (src/agentvfs): `upper_harvest.rs` (batched `debugfs -f` walk,
`<inode>`-addressed, loud-failure; the state-merge apply on the fs-arm op
templates) + `image_builder.rs` (latest-only async builder + BlockShared
checkpoint driver); `agentvfs.block = {images_dir, upper_mb}` config key
(default off, no store-format change); checkpoint verb harvests the paused
upper before committing and gains `harvest` counters; new
`POST /api/v2/agentvfs/block/ensure_image {root, fresh_upper}` verb for the
adapter's generation boundaries. `AgentVfs::new_view` pins a read-only view
at a committed root (RO pack open incl. a new layered-RO constructor, wt
rebuilt from the root, no threads/migration/scratch-wipe) — the builder's
walk races nothing. Rejections at mount: block×DAX, block×auto-checkpoint
(the upper must be VM-paused at harvest), block×opendir-cache (the harvest
bumps no tree epoch).

**§6 cell-1 amendment (owner-visible):** the harvest-fidelity oracle is
"committed roots equal with inode ids NORMALIZED", not byte-equal roots.
The fs arm's create/copy-up mint ids from the empty blob / copy-up-time
content; the harvest mints fresh ids from FINAL content (an upper file's
create-time state is unobservable). Ids persist through committed trees and
forks, so this is guest-invisible within a lineage; the parity test
(tests/block.rs) compares normalized trees (id group indices, shared
structure preserved) and the builder oracle checks guest-visible content.
One load-bearing stability rule landed with it: re-harvesting a live path
REUSES its existing inode id (create-over-occupant semantics), so a content
edit never changes st_ino across checkpoints.

Probed-and-recorded mechanics (e2fsprogs 1.47.0): `mke2fs -d` preserves
modes, SECOND-granularity mtimes (ns dropped — image-arm mtimes are
sec-exact; CAS keeps ns), xattrs, and host hardlinks; it copies staging
ownership, so the builder re-stamps i_uid/i_gid via one batched
`debugfs -w -f` sif pass (46k cmd/s measured; fsdig8-scale ≈ 2.3 s, total
build stays under the S-c kill bar). `debugfs -f` echoes commands on stdout
(the -R probes never showed it — the parser strips `debugfs: ` lines).
Binary xattr values print as hex (exact); text values with embedded quotes
and quote-bearing symlink targets fail loudly. Real device nodes can't be
staged unprivileged — an image whose committed view carries one fails the
build loudly (recorded deficit; the agent-state base family has none).

**§2 correction landed in Phase 25 (the reset-shape panic lesson):** the
design said "generation boundaries repoint the base symlink to
image@root(k)". That is UNSOUND for warm-cache restores: the guest's page
cache holds ext4 blocks of the image it was BORN with, and a
same-logical-content/different-layout image under that cache is physical
corruption (the guest reads new-layout metadata blocks while old-layout
blocks sit cached — the smoke's mass dir-csum errors at first rollback).
The physical-stability rule: vda binds the LINEAGE's birth image, set once
at prepare and never repointed mid-run; restores/forks/rollbacks continue
the RAM lineage against it (the upper copy is a byte-content copy, so it
stays cache-consistent). Within a lineage the lower never changes — all
accumulated content rides the upper (deltas are MBs at dig scale);
image@root builds still happen per committed root (async kicks + the
ensure verb) for the FABRIC story (a cross-host child builds its birth
image from the fetched CAS store) and any future fresh-boot re-baselining.
The upper's checkpoint copy pairs with the checkpoint's RAM image by
construction at the same paused instant; the base leg is the lineage
constant. S-b's "rebinding green" remains valid for the case it measured
(fresh boot on a repointed link — no warm cache).

**The sync-point checkpoint contract (the gate24 run-1 oracle find,
measured by scripts/spike/p26-upper-visibility.sh):** on the guest kernel
(6.17.0-35, overlayfs over ext4-on-virtio-blk), an fsync'd in-place
OVERWRITE of an existing upper file does not reliably push its content to
the backing device before a pause (create+fsync lands; overwrite+fsync
lagged until a later guest sync — reproduced both ways in the spike; the
dig's probe file showed up one checkpoint behind). So the block arm's
checkpoint is defined as a SYNC-POINT: the guest driver runs os.sync()
before posting checkpoint/fork verbs, marker-gated on the `asblocksync=1`
cmdline flag (the fs arm's op-synchronous CAS semantics never needed it —
its behavior is byte-identical without the marker). The CAS tree at a
block-arm checkpoint then equals the trajectory-visible state exactly;
without the sync it is crash-consistent-but-bounded-stale (POSIX-honest,
but the §6 oracles compare against the fs arm's op-synchronous commits).
Note the fsync gap never endangered guests: rollbacks restore the RAM
image WITH the dirty pages, so no guest-observed data was ever lost; the
in-run content probes passed on every block cell of run 1.

Adapter (benchmarks/agent-state): `AGENTVFS_FC_BLOCK=1`; drives attach as
adapter-owned symlinks (`base.ext4` RO shared, bound once at prepare;
`upper.img` RW per-VM, repointed per restore/fork to a fresh sparse copy —
a running FC holds its drive inode open, so repointing never disturbs live
VMs); the state-triple upper copies stay immutable; checkpoint = pause →
verb (copy+harvest+commit) → RAM snapshot → resume;
`block-overlay-initrd.sh` boots overlayfs(lower=vda, upper=vdb:/upper) with
the control plane side-mounted READ-ONLY (enforces the no-guest-writes
constraint the harvest's reconciliation assumes).

