# Phase 27 — REDIRECT_DIR widening + cross-host child-image gate (design + pre-registration)

Date: 2026-08-17. Branch: `explore`. Follows Phase 26 (gate24 block-hybrid
comparison, PASS 6/6 — `baselines-config.md` §4p). Owner-approved work items,
three of them, one spec because the second and third share the measurement
surface:

1. **The REDIRECT_DIR owner call** — close the recorded block-arm deficit
   "lower-dir rename is EXDEV on the stock guest kernel" by widening the
   kernel-dax fork.
2. **The fsdig8 fixture refresh** — re-bake the pack post-annotate-fix
   (housekeeping; the bug was arm-independent and gate24 routed around it
   via pytest-dev).
3. **The cross-host child-image gate (gate25)** — exercise the fabric
   story's unexercised half: a child host mints `image@root` from the
   fetched CAS store (+ the shared pack) and boots a working fork of the
   parent's lineage.

## 1. REDIRECT_DIR

**Decision (owner call, 2026-08-17):** enable `CONFIG_OVERLAY_FS_REDIRECT_DIR=y`
in the 6.17.13-dax guest kernel and switch the block arm to boot it.

Mechanics, all landed in this phase:

- `kernel-dax/build-guest-kernel.sh`: the flag joins the `scripts/config`
  line (the script re-copies the base config every run — manual `.config`
  edits never persisted). The script now also builds `make modules`: the
  tree historically ran `make bzImage` only, so `Module.symvers` was absent
  and a bare `M=fs/overlayfs` build cannot get modversions CRCs
  (CONFIG_MODVERSIONS=y — a warn-built module would fail `insmod` at
  runtime). bzImage itself is unchanged by the overlayfs-module-local flag.
- `block-overlay-initrd.sh`: `overlay.ko` is sourced from the kbuild tree
  (vermagic pair to vmlinuz-dax; REDIRECT_DIR lives in the module).
  virtiofs is built-in on vmlinuz-dax; the virtiofs.ko copy is vestigial.
  A stock-kernel block boot with this initrd fails loudly at the overlay
  mount (recorded, acceptable: the adapter defaults block runs to
  vmlinuz-dax; `AGENTVFS_FC_KERNEL` override remains for A/Bs).
- `adapters_fc.py`: block runs default to `vmlinuz-dax` when present
  (mirrors the DAX logic).

**The harvest interplay (the load-bearing half):** with redirect_dir on, a
lower-dir rename lands in the upper as `trusted.overlay.redirect` — the
renamed dir's lower-origin children are NOT copied up. The harvest parsed
xattrs already but silently DROPPED unknown `trusted.*` — a redirect xattr
would have produced a committed tree missing the children's content.
Silent corruption, the one house-rule violation. This phase adds the loud
guard: `parse_upper` refuses any entry carrying `trusted.overlay.redirect`
(`upper_harvest.rs`, unit-tested via a debugfs `ea_set` fixture). The
checkpoint fails; the guest's merged view is intact; redirect
reconstruction into CAS renames (cheap in tree-object terms — the renamed
subtree is shared, the rename is a pointer move) is priced as future work,
not funded here.

**Verification (pre-registered):** `scripts/spike/p27-redirect-rename.sh`
— a standalone boot on a probe initrd (block-overlay layout, rename probe
before `switch_root`): rename a LOWER dir (`/etc/alternatives`, guaranteed
lower at initrd time — the upper is freshly minted) and back, verdict
markers `RDPROBE_OK` / `RDPROBE_EXDEV`. PASS bar: RDPROBE_OK. The probe
boot never reaches the workload, so its redirect residue never meets the
harvest — the guard's job is production runs, and it is unit-tested there.
Plus one full block-arm fsdig8 linear cell on the new kernel+initrd (the
regression half: boot, workload, checkpoints, probes all pass; the
workload performs no lower-dir renames, so no redirect xattrs reach the
harvest — if one does, the new guard turns it loud, which is itself the
correct behavior and would be reported).

## 2. fsdig8 fixture refresh (landed)

`fc_fixture.sh fsdig8__pytest-5631` (+ `--dax`) after removing the
`.injected` marker (the staleness trap: the marker skips the inject step,
re-packing STALE steps — the v5 fix-package lesson). Verified: baked
`steps-reset.jsonl` now 48 lines with checkpoints/rollbacks c1–c3 only
(the fixed `annotate_reset` guard), both packs repacked 13:28. fsdig8wr
checked — already clean (c1–c3), no refresh needed. gate24's cells 4/6
stay on pytest-dev for record continuity with run4; the header comment is
updated. `rootfs.ext4` (the Aug-15 block-spike image) is NOT regenerated —
only retired spikes consume it.

## 3. gate25 — the cross-host child-image gate

**Claim under test** (the Phase 24/25 design's untested premise): a child
host holding only (a) the fetched CAS store and (b) the shared RAFS pack
can mint `image@R` for a committed parent root R and boot a guest whose
filesystem IS R — no parent-local state, no warm cache, no shared images
dir.

**Single-host proxy (pre-registered):** the transport is not under test,
the content is. The "fetch" is a byte copy of the parent's store to a fresh
child location; the child stack is a fresh daemon + fresh images dir + a
freshly booted VM. Everything the child touches is either copied (store),
shared-by-design (the pack — the distributed base image every host holds),
or minted locally (the image, the upper).

- **Cell 1 (parent):** one block-arm fsdig8 linear harness run
  (`AGENTVFS_FC_BLOCK=1`, census armed, KEEP=1) — the lineage donor. R =
  the store's main head at run end (the last checkpoint root: the fabric
  fork point). The run's own probes re-validate the donor.
- **Cell 2 (child):** `scripts/gate25-cross-host.sh`:
  1. copy the parent store (timed; `du` recorded — the fetch price; the
     store also carries memsnap chunks — a fabric fetch selective to fs
     objects would be smaller, recorded as a note);
  2. fresh daemon on the copied store; `ensure_image(R, fresh_upper=true)`
     (timed — the cold-cache build wall, the child's true mint price);
  3. checkpoint verb on the fresh daemon: assert the returned root IS R
     byte-exact (the store-reconstruction oracle: an empty harvest over the
     reconstructed working tree re-derives the same content root);
  4. boot the child VM on `image@R` (RO vda) + fresh upper (vdb) with the
     child-probe initrd: the block-overlay layout, but instead of
     `switch_root` it emits TWO guest-side manifests of `/testbed` —
     `path|type mode uid gid size|sha256(content|link-target)` — once as
     served by the OVERLAY (the child-built image) and once as served by
     the CAS CONTROL PLANE (the side-mounted store view at R), then
     poweroff;
  5. PASS bar: the two manifests are identical (the image serves exactly
     the CAS tree at R — paths, kinds, modes, owners, sizes, contents,
     symlink targets; mtimes excluded by design — mke2fs is sec-exact; no
     inode ids anywhere in the comparison, per the §6 cell-1 rule of the
     Phase 24 spec).

     **Amendment (post-run2, recorded like the §6 cell-1 one):** directory
     i_size is excluded from the manifest — it is a LAYOUT artifact, not
     content: ext4 reports allocation blocks (4096) while the CAS tree
     carries entry-byte sizes for workload-created dirs (POSIX leaves dir
     st_size implementation-defined; the fs arm and the block arm serve
     different values to guests, a pre-existing, semantically inert delta
     gate24 never surfaced because its compare was store-vs-store). File
     and symlink sizes stay exact-compared. The extraction filters manifest
     lines to `^testbed` — run2 showed one kernel printk interleaved into
     the serial stream; boot args now also carry `quiet loglevel=3`.

**Why guest-side dual manifests:** same busybox, same hash, same walk —
no host/guest tool skew, no CAS-hash-vs-sha256 translation. The control
plane is mounted RO (the Phase 25 constraint), which is exactly what the
oracle needs: an unimpeachable read-only reference view of R.

**Non-claims (recorded):** RAM/memory fabric (the child boots cold; a
cross-host memory fork would ride the memsnap manifests — not under test);
transport security/bandwidth; multi-child fanout across hosts (the local
fanout is gate24 cell 5's evidence).

**Outputs:** fetch bytes/wall, cold build wall, boot-to-manifest wall, the
manifest entry count, PASS/FAIL. Recorded in `baselines-config.md` §4p and
the explore.md progression.
