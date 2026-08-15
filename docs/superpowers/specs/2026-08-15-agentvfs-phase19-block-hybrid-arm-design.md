# Phase 19 — block-hybrid comparison arm (spike + decision cell)

Date: 2026-08-15. Status: SCOPED — pending owner review of this spec
(it reopens a recorded non-goal; see §0). No code yet.

Parent records: baselines-config.md §4k (residual re-attributed: 153k
first-touch FUSE ops/step × transport+guest per-op cost; in-daemon serve
exhausted at 12.7% of wall), §4l (guest-cache TTL lever refuted: re-access
≤3.4k ops/step — the floor is first-touch-bound at every TTL).

## 0. What this reopens, and why that is legitimate

`agent-state-as-a-file.md` §8 lists "block-level COW as a direction" as a
non-goal (forfeits file granularity; occupied by AgentENV), §9 records the
Track-B evaluation as rejected ("kept only as a fallback on VMMs without
virtio-fs"), and explore.md's Track table closed it 2026-07-30 ("Track A
passed; Track B was never needed"). `docs/erofs-analysis.md` (2026-08-02)
rejected a guest-visible RO block image ("Placement A") because the daemon
exports the full merged tree — an image would need a delta-only rewrite.

The new evidence that justifies a **comparison arm** (not a direction
change): every fs-side lever is now measured out (mq §4h, census §4i,
fsync/opendir reducers §4j–k, guest caching §4l), and the 2.19× residual
is first-touch op volume × per-op transport — a cost class that only a
block transport removes. The Placement-A blocker is answered by a
different role for the image: not the live export, but a **per-checkpoint
derived artifact** — CAS stays the source of truth, the image is a
disposable read accelerator built from a committed root, and mutable
state never touches the block device (erofs-analysis's own kept-frame
language). The CAS/checkpoint/fork semantics are unchanged; the block arm
is an option measured against agentvfs-fs, per the owner's instruction.

## Goal

Quantify what a block transport actually buys on the real workload, at
minimal wiring, before funding any semantic build:

1. **19-S0 (host-only spike)**: per-checkpoint image-build cost.
2. **19-S1 (single-boot spike)**: FC virtio-blk + stock-guest mount
   feasibility, with a content oracle against the virtio-fs serve.
3. **19-S2 (decision cell)**: fsdig8 step-wall A/B, block-arm vs the §4k
   best-known fs config. This is the 17-F1/Phase-18 mold: measure first;
   semantic wiring (19-D) is funded only by an S2 ship.

## Scoping verdict (what exists, what's missing)

Exists:

- **FC virtio-blk in the vendored fork**: `File::open` backend,
  `VIRTIO_BLK_F_RO`, and `Block::update_disk_image` — a live base-swap
  hook (erofs-analysis, thirdparty/firecracker …/virtio/block/virtio/device.rs).
  Serving needs NO host kernel block modules (userspace file backend).
- **Image builder**: `mke2fs -d` (host), prior art in
  `build-workbench-fixture.sh:883` (`dd` + `mke2fs -d <tree>`). gate7
  arm D ran exactly this shape (native ext4 + virtio-blk, QEMU) as a
  reference row — "never competed with"; this phase competes with it.
- **Tree walk**: `store_dump.rs` reads a branch ref → committed tree →
  paths/sizes/hashes (the materializer's walk half exists; it prints
  instead of writing).
- **Guest stack is stock**: the agentvfs-fc guest is kernel+initramfs
  (`irfs.cpio.gz`), workspace mounted via guest-init.sh; ext4 + overlayfs
  are in-kernel. A variant initrd rides `AGENTVFS_FC_INITRD` (existing
  env override) — no fixture repack.
- **The workload's write side is tiny**: 1.4 MB/step written vs ~360 MB
  read (§4i) — a tmpfs upper absorbs all in-window writes.

Missing (this phase builds, spike-grade only):

- Any tree→image materializer (no block/image code exists in
  src/agentvfs — flagged gap).
- The adapter drive plumbing (`PUT /drives/<id>`; no drive exists in the
  agentvfs-fc config today — kernel+initrd+fs only, adapters_fc.py:492-521).
- Any write-back/checkpoint wiring on the block arm (19-D, gated on S2).

Host facts re-verified 2026-08-15 (supersede erofs-analysis's 08-02
kernel note): kernel 7.0.0-28 has `CONFIG_BLK_DEV_UBLK=m`,
`CONFIG_EROFS_FS=m` (+ZIP, +BACKED_BY_FILE; ONDEMAND still absent);
`CONFIG_NBD` absent; `mke2fs` present; **`mkfs.erofs` NOT installed** →
the spike format is plain ext4 (EROFS revisit needs only a userspace
tool, but is out of scope unless ext4 ships and compression matters).

## Design

### 1. 19-S0 — image-build cost spike (host-only, kills the phase early)

Materialize the committed fsdig8 fixture tree from the CAS store to a
staging dir (store_dump walk, writing files instead of printing), then
`mke2fs -q -t ext4 -F -d <staging>` (the fixture-script pattern).
Measure: walk time, mke2fs time, image size; 3 reps, cold and warm page
cache. **Kill bar: full build > 10 s** — no placement strategy survives
that (restore budget is ~0.4–1.3 s; async-at-checkpoint must finish
between steps, ~16 s apart in the linear shape). Also record the
incremental question: does a delta-only refresh (rsync-style into the
staging dir + rebuild) change the number materially? (ext4 has no
delta-update; this sizes the rebuild-per-checkpoint reality.)

### 2. 19-S1 — boot/mount spike (single cell, correctness oracle)

Variant initrd (via `AGENTVFS_FC_INITRD`) that: attaches `/dev/vdb`
(ext4, `VIRTIO_BLK_F_RO`, image from S0), mounts it at a probe path,
walks it, and emits the same recursive-listing hash the gate17 oracle
produces over the virtio-fs mount. Adapter: one `PUT /drives/probe`
entry. Ship = boot clean + **hash byte-identical** (the block image
serves exactly the committed tree — xattrs, symlinks, device nodes,
hardlinks, mtimes; mke2fs `-d` fidelity is the risk this cell isolates).

### 3. 19-S2 — decision cell (the number that decides everything)

fsdig8__pytest-5631 linear, 3+3 interleaved, idle-host rules. Guest
stack on the block arm: `overlayfs lower=/dev/vdb (RO ext4),
upper=tmpfs` at the workspace mountpoint — all first-touch metadata
(lookup/getattr/readdir) and the 360 MB read stream resolve in-guest
against the lower; the 1.4 MB/step writes land in tmpfs. Control arm:
agentvfs-fc with both Phase 17 reducers (the §4k on-arm config, step
16.2 s). Readings: **primary = pytest-step wall** (the block arm has no
daemon to census — wall is the reading, perop.csv both arms); secondary
= whole-run wall; record-only = verb latencies (flagged
semantics-incomplete on the block arm: checkpoints commit an unchanged
CAS tree, so they are *faster* than honest — not comparable, and S2 says
so in the record).

**Ship bar (pre-registered): pytest-step median ≤ 10 s** (reclaims ≥70%
of the 8.8 s gap to agentenv's 7.41; null parity is 8.05 s) AND the
in-guest listing hash matches the control oracle. 10–14 s = recorded
judgment call (partial win; the residual would be guest-VFS/CPU, not
transport). >14 s = block arm refuted on this workload — the first-touch
cost is then guest-VFS-bound, and the perf line closes at 2.19× with
every lever measured.

### 4. 19-D — semantic wiring (NOT this phase; scoped only on S2 ship)

The real build, for the record: checkpoint = harvest the upper's delta
into CAS (upper = tmpfs ⇒ a vsock harvest channel; or upper = the
virtio-fs mount itself, which keeps the existing write path but needs
virtio-fs-as-overlay-upper verified) + async image build of the new
root; rollback = `update_disk_image` to root k's image (the FC fork's
hook) + memsnap restore; fork = shared RO image + per-child tmpfs
upper (Topology A, the deltabox-sim shape). Semantic riders needing
gates: harvest fidelity, rollback-across-image-generations, the
file-granular-restore gap (the block arm's known semantic deficit vs
agentvfs-fs — quantifying it is part of the comparison, not a bug).

## Correctness invariants

- CAS remains the sole source of truth; images are derived and
  disposable. S0–S2 change NO committed semantics, no defaults, no
  contracts — hence no sign-off gate for the spikes (17-F1 precedent).
  The owner review gate is THIS SPEC (non-goal reopening, §0).
- S2's oracle is content equality (listing hash), not op-count equality
  (the arms serve through different transports by construction).
- Every number lands in baselines-config.md §4m with the kill/ship bars
  quoted, whichever way the verdict goes (the Phase 15/17-O/18 pattern:
  refutations are records too).

## Non-goals

- No production block mode, no direction change, no Track-B reversal —
  a measured comparison arm only.
- No EROFS/overlaybd/ublk serving in the spikes (tool gaps above; FC's
  file-backend virtio-blk suffices). No custom guest drivers or kernel
  patches (stock initramfs tools only).
- No file-granular restore on the block arm (its absence is part of
  what the comparison quantifies).
- No changes to agentvfs-fs serving, the census, or the Phase 17 knobs.

## Records plan

- baselines-config.md **§4m**: S0 build table, S1 oracle result, S2
  walls vs bar, the verdict, and (on ship) the 19-D scope decision.
- explore.md: SCOPED → LANDED; roadmap line (19).
- §5 reproduce: the spike scripts.
- This spec gains an Outcome section.

## Open questions

- mke2fs `-d` fidelity: does it preserve xattrs (the fixture uses
  user.* — the census marker channel itself is an xattr), hardlink
  groups (Phase 14 identity), and device nodes? S1's hash oracle
  answers; gaps go to the record.
- Does the FC fork's `update_disk_image` work on a *running* guest's
  mounted RO device, or is it boot-time only? (19-D's rollback path
  depends on it; S1 can probe it cheaply with a second image swap.)
- tmpfs-upper memory cost: 1.4 MB/step writes are free, but the
  workload's largest single write (fixture builds?) needs a ceiling
  check — S2's perop.csv store_bytes_delta answers.

## Outcome (landed 2026-08-15; baselines-config.md §4m)

**S2 SHIPS per the pre-registered bar: pytest step 7.01 s median (bar
≤10 s) vs 17.33 s control = −60%; the 2.19× residual closes to ≈1.0× —
the block arm lands AT the agentenv 7.41 / null 8.05 parity frame.**

- **S0: PASS** — full tree→ext4 build 3.6 s warm / ~5.0 s cold-ish vs
  the 10 s kill bar (cp -a 1.0–2.35 s + mke2fs -d 2.6 s; 4 GiB sparse
  image, 2.6 GiB used; zero xattrs on the tree).
- **S1: PASS** — the image is content-identical to the virtio-fs serve:
  METAATTR (modes/sizes/names, 52,831 files), LINKS (15.7k targets) and
  CONTENT hashes all equal; mtimes 0/50 sampled mismatch; sole delta
  `/lost+found`. Bring-up fixes: the only block drive binds as vda;
  busybox find has no -printf; busybox mount's RO fallback is silent
  (a writability probe now guards it).
- **S2: SHIP** — `out/p19-s2-block-ab`, 3+3 interleaved, rc clean, 6/6
  complete both arms. Pytest step 7.01/6.68/6.74 (block) vs
  16.57/18.80/17.33 (control); whole-run 59.6 vs 72.1 s (−17% — the
  four 9–12 s checkpoint verbs are RAM-snapshot-dominated, identical
  across arms). The §4k/§4l attribution is confirmed by removal:
  first-touch op volume × FUSE round trip was the residual.
- Caveats (pre-flagged): block-arm verbs are vacuous (no CAS
  write-back); no rollback/fork wiring; image build on no verb path.
- v1 dig failure (recorded): with no guest mount of the fs, the store
  never materializes and `_baseline_full`'s store_dump dies on empty
  --list — fixed by side-mounting the virtio-fs control plane.

**19-D decision (owner, 2026-08-15): PARKED.** The arm stands as the
recorded comparison point — the residual question is answered
(transport-bound; block arm 7.0 s median, at the parity frame). The
semantic wiring (upper-harvest channel, `update_disk_image` rollback,
shared-image fork, gates) is not funded; revisit if a product need
appears. The structural deficit that motivated the original Track-B
rejection is unchanged: no file-granular restore/branch on a block
transport.
