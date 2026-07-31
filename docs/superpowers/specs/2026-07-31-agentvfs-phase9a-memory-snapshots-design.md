# AgentVFS Phase 9a: CAS-Shaped Memory Snapshots — Recording Guest RAM Like the Filesystem

- Status: proposed 2026-07-31 (pre-implementation; budgets below are frozen
  before the first gate run)
- Date: 2026-07-31
- Parent: `docs/explore.md` "Phase 9a — Optional: CAS-Shaped Memory
  Snapshots (recording)"
- Builds on: Phase 2.5 spec (pack engine), Phase 6 spec (sandbox fork,
  device-state capture), Phase 8.5 spec (chunk records + manifests)

## Context

Sandbox fork captures memory as a **monolithic QEMU migration stream**: one
`migrate file:` per checkpoint, 124.6–128.4 MB for the gate's 512 MiB guest
(Phase 6 spec, implementation note 7), no dedup across checkpoints, none
across children, none across hosts. The filesystem half has had the right
shape since Phase 2.5: append-only chunks, a hash→offset index, checkpoints
as O(1) head records — storage dedup by construction.

This phase records guest RAM the same way. A host-side tool splits the
migration stream into 4 KiB content-addressed page chunks in a separate
append-only `mem.pack`, plus a per-snapshot manifest naming the ramblock
layout, every page's chunk hash, the verbatim non-RAM device tail, and the
paired FS root — sharing the store's `meta.log`. Restore regenerates a valid
QEMU migration stream from manifest + chunks + tail, and stock QEMU
`-incoming` consumes it. **No daemon changes, no vendored-code changes, no
QEMU changes, no wire-visible behavior change for the guest.**

What this buys:

- **Storage dedup** — N checkpoints of one VM, and N children of one
  snapshot, cost the novel pages once, not N full streams.
- **Incremental checkpoints** — a second capture after the guest dirties
  1 MiB appends ~1 MiB, deduplicated through the chunk index. No dirty
  bitmap needed for correctness (and the vhost log is unusable for this —
  see verified facts).
- **Phase 8 transport dedup (future)** — a cross-host fork fetches the
  manifest + tail + only the missing chunks; chunks distribute like blobs.

What this does not buy (the 9b fence): children still restore to **full
private RAM**. Runtime page sharing (copy-up for RAM) needs the VMM-side
machinery recorded in explore.md's Phase 9b section and is out of scope.
Recording is the necessary first half — you cannot uffd-serve an image you
haven't chunked and indexed.

## Verified facts (checked 2026-07-31)

### The capture/restore path today (Phase 6, unchanged by this phase)

- Capture: QMP `stop` → `migrate file:` → poll `completed` → `cont`
  (scripts/gate6-fork.sh:297-323, :503). QEMU streams RAM, then collects the
  nydusd device-state blob: `set_device_state_fd`
  (src/vendor/nydus/nydusd/src/virtiofs.rs:344-380) spawns the transfer
  thread, which holds the backend drain mutex and calls
  `agentvfs_device_state_save` (flush_all_dirty → commit → save_state →
  pipe; src/vendor/nydus/service/src/fs_service.rs:493-503). On the wire the
  blob is `be32 len ‖ bytes` chunks terminated by `be32 0`
  (thirdparty/qemu/hw/virtio/vhost.c:2485-2504).
- Restore: child QEMU `-incoming file: -S` (gate6-fork.sh:484-494) loads RAM
  pages **before** any device section — `ram_load` writes pages into the
  destination's RAMBlock as they are read, device `FULL` sections follow
  (thirdparty/qemu/migration/savevm.c:1772-1798 save order; ram.c:4305+
  load). The fs backend state loads last among them
  (hw/virtio/vhost-user-fs.c:334-353), then `CHECK_DEVICE_STATE`
  (vhost.c:2629), then QMP `cont`.
- The daemon maps guest RAM `MAP_SHARED` (`VhostUserFsBackend.mem`,
  virtiofs.rs:77, `GuestMemoryAtomic<GuestMemoryMmap<BitmapMmapRegion>>`)
  and could read it at SAVE time — but see "why stream-split" below.

### The migration stream is mechanically splittable (QEMU 8.2.2)

The gate runs system QEMU 8.2.2; the in-tree thirdparty/qemu is 11.0.91.
Every load-bearing constant below was cross-checked against the v8.2.2
sources; the wire format is identical for what this phase uses.

- File framing: be32 magic `0x5145564d`, be32 version `3`
  (migration/savevm.h:19-21), then a mandatory `0x07` configuration section
  (savevm.c:2832-2844; machine-name prefix-matched at load, savevm.c:379+),
  then sections `{type u8, section_id be32, [u8 len ‖ idstr ‖ instance_id
  be32 ‖ version_id be32] for START/FULL}`, each closed by a required footer
  `0x7e ‖ be32 section_id` (savevm.c:1036-1064, 2637-2672). **No per-section
  lengths, no checksums anywhere** — qemu-file is a raw byte stream.
- RAM: section idstr `ram` (registered first, ram.c:4775). The first ram
  section body opens with the MEM_SIZE record: `be64 total|0x04`, then per
  ramblock `u8 len ‖ idstr ‖ be64 used_length` (idstr is `pc.ram` for the
  gate's machine layout — `default_ram_id`, hw/i386/pc.c:1721), then `be64
  EOS(0x10)` (ram.c:3112-3210). Page records: `be64 offset|flags`, optional
  `u8 len ‖ idstr` (omitted under CONTINUE 0x20), payload per flag: PAGE
  0x08 → 4096 bytes (x86 TARGET_PAGE_BITS=12), ZERO 0x02 → one 0x00 byte;
  zero-page packing is on by default; XBZRLE/compress/multifd are off by
  default (migration/options.c:84-85).
- Placement on load: every record carries (block, offset); the loader
  memcpy/memsets at `block->host + offset` with a bounds check. **No
  ordering requirement; duplicate pages legal (last writer wins); CONTINUE
  optional** (ram.c:4305-4461).
- Split points: with a stopped guest the layout is `magic ‖ config ‖ ram
  sections ‖ device FULL sections ‖ 0x00 EOF ‖ optional vmdesc`. The config
  section is strictly parseable (be32 name_len + name; the only possible
  subsections — target-page-bits, capabilities, uuid — have fixed shapes
  and are all absent under the gate's defaults). Ram section bodies are
  self-delimiting (records until EOS). Device sections are opaque and
  length-less, but they structurally follow the last ram section, so the
  tail is bracketed: first non-`ram` section header … the `0x00` EOF byte
  inclusive. The tail is copied **verbatim, never parsed** (it embeds the
  AVFSST01 blob framing; vhost.c:2485-2504). `0x08` COMMAND records do not
  exist in 8.2.2 (they are QEMU ≥10 switchover-start); the parser fails loud
  on any unexpected byte where a section header is expected.
- `x-ignore-shared` is **inapplicable**: it skips ramblocks only when
  `qemu_ram_is_shared && qemu_ram_is_named_file`, and `RAM_NAMED_FILE` is
  set only by `memory-backend-file`, not `memory-backend-memfd`
  (backends/hostmem-memfd.c:61-65, ram.c:227-235). With the gate's memfd
  backend, QEMU always sends RAM. (This is also why daemon-side RAM walking
  cannot avoid the RAM stream with stock QEMU — stream-split loses nothing.)

### Why not the vhost dirty bitmap

The log memfd is allocated and zeroed by QEMU (vhost.c:337-364), delivered
via SET_LOG_BASE, and consumed by QEMU's own migration sync with
read-and-clear `qatomic_xchg` (vhost.c:86-129). The vendored crate exposes
no reset (`bitmap.rs` fields private; `Bitmap` trait has mark_dirty +
dirty_at only), and the bitmap exists only while QEMU has logging enabled.
Any daemon-side checkpoint arithmetic on it would race or eat QEMU's dirty
data. Chunk-hash dedup through the index makes incremental checkpoints
correct **without** any bitmap; a bitmap would only ever be a speed lever.

### The pack store already absorbs this

- Record tags are arbitrary length-prefixed byte strings; new tags are
  ordinary records (pack_store.rs:1-16). `b"chunk"` (le64(len) ‖ bytes,
  index-deduplicated) and the manifest pattern (`b"bman"`, indexed under
  its own hash) landed in Phase 8.5.
- meta.log envelopes: `kind u8 ‖ len u32 ‖ payload ‖ checksum8`
  (pack_store.rs:18-23); kind 1 = Index (48 B: hash ‖ offset ‖ record_len),
  kind 2 = Head. Recovery scans both files and truncates each to its last
  consistent prefix; the fsync rule is "every data file before meta.log".

## Design

### Two data files, one meta.log

The store gains an optional sibling:

```
<store>/  version    "2\n" (unchanged; data.pack layout unchanged)
          data.pack  magic "avpdata1" — FS objects (unchanged)
          mem.pack   magic "avpmem1\0" — memory page chunks + tails + manifests
          meta.log   magic "avpmeta1" — Index, Head, and IndexMem envelopes
```

New meta.log envelope **kind 3 = IndexMem**, payload identical in shape to
Index (48 B: hash ‖ offset ‖ record_len), semantics: the offset names a
record in `mem.pack`. Kind 1 continues to name `data.pack`. No pack-id field
is needed — the kind discriminates. Pre-9a binaries reject unknown meta
kinds (fail loud, never silent misread); mixed-version stores are not a
supported topology.

`mem.pack` is created lazily on the first memory record. The durability rule
extends verbatim: fsync `mem.pack` before appending its IndexMem records to
`meta.log`, never the reverse; recovery truncates `mem.pack` to its last
consistent prefix and drops IndexMem records naming torn-away extents (same
torn-tail-is-never-an-error rule; corruption inside a fsynced region is
`Corrupt`). Memory snapshots are **named by manifest hash**, not by Head
records — branch heads remain an FS concept.

GC note (recorded, not implemented): memory chunks are disposable once no
live manifest names them, while FS objects are long-lived; keeping them in
separate data files lets compaction drop memory bytes without repacking FS
data. This is the reason for two data files over a single shared data.pack.

### Record formats (mem.pack)

- **Page chunk** — tag `b"chunk"`, body `le64(4096) ‖ page bytes`, identity
  = the store's existing chunk digest rule (dedup through the index). The
  all-zero page is one chunk, stored once per store, named by every zero
  slot in every manifest.
- **Device tail** — tag `b"mtail"`, body `le64(len) ‖ bytes`: the stream
  bytes from the first non-`ram` section header through the `0x00` EOF byte
  inclusive (vmdesc excluded — load treats it as optional, warning-only).
- **Manifest** — tag `b"mman"`, indexed under its own hash. Body (LE
  throughout):

```
le32 version = 1
le32 page_bits = 12
le32 prefix_len ‖ prefix            (stream magic + config section, verbatim)
be32 section_id ‖ be32 instance_id ‖ be32 version_id   (captured ram section)
le32 block_count
per block: u8 name_len ‖ name ‖ le64 used_length ‖ le64 page_count ‖
           page_count × 32B chunk_hash      (slot i = page i; zero slots
           name the shared zero chunk)
32B tail_hash
u8 branch_len ‖ branch ‖ 32B fs_root
```

The manifest is the **single self-describing artifact** for a snapshot: the
ramblock geometry, every page's content hash, the opaque device state, and
the Phase 6 structural pairing (memory image ↔ tree ref) as first-class
fields (`fs_root`, `branch`) rather than bytes buried in the tail. 512 MiB
of RAM costs a 4.2 MiB manifest (131,072 × 32 B) — recorded as acceptable;
run-length compression of repeated hashes is a possible later optimization.

### The tool: `memsnap` (new crate bin, `src/agentvfs/src/bin/memsnap.rs`)

Two subcommands, host-side, offline against a store:

- `memsnap split <vmstate> <store>` → prints the manifest hash.
  Strict sequential parse (no byte scanning): magic+version → config
  section (known subsections only; unknown subsection idstr = hard error) →
  ram sections (MEM_SIZE + block list; page records to EOS per section;
  duplicates resolved last-writer-wins into the slot map; flags restricted
  to MEM_SIZE/EOS/PAGE/ZERO/CONTINUE — anything else = hard error) → tail
  boundary at the first non-`ram` section header; tail must end with the
  `0x00` EOF byte. Then: append each distinct page as a chunk (fsync
  mem.pack), append IndexMem records, write the tail object and manifest,
  append their IndexMem records (fsync meta.log). Parse order and write
  order make a crash anywhere mid-split harmless: a snapshot exists only if
  its manifest's IndexMem record survives recovery.
- `memsnap join <manifest_hash> <store> <out_stream>` → regenerate:
  prefix verbatim; one ram START section (captured ids; MEM_SIZE + block
  list + EOS); one ram END section carrying a PAGE record for every slot
  whose hash ≠ the zero chunk (block-ascending, page-ascending; no
  CONTINUE; EOS; footer); tail verbatim. Zero slots are omitted — the
  destination's fresh memfd is zero-filled, matching what the original
  stream's ZERO records produce. QEMU-start→resume latency is unaffected
  (regenerated stream ≤ original: same non-zero pages, no ZERO records).

The FS daemon never invokes `memsnap`; the orchestrator (gate script today,
the future fork orchestrator) runs it between capture and child boot.

### What 9a is NOT (scope fence)

- No runtime COW: children restore to full private RAM (9b's problem).
- No daemon, vendored-nydus, or QEMU changes; `check-nydus-sync.sh`
  untouched. The `-incoming` side is stock.
- No dirty-bitmap work, no `x-ignore-shared`, no `memory-backend-file`
  switch, no postcopy/multifd/compression parsing (rejected loudly).
- No cross-host fetch of memory chunks (Phase 8 synergy — noted future
  work; the manifest is exactly the fetch plan).
- FS checkpoint semantics unchanged: `commit`/`write_ref`, the AVFSST01
  blob, and Gate 6's consistency claims are untouched.

## Budgets (frozen before the first run)

Anchors from the Phase 6 gate: capture stop→completed 927–945 ms; stream
124.6–128.4 MB; per-child QEMU-start→G6_VERIFY_OK < 1000 ms (gate6 check 5).

- **M1 (split cost)**: `memsnap split` of the gate's 512 MiB-guest stream
  completes in ≤ 2000 ms wall (expected: a few hundred — parse + ~26k
  4 KiB blake3 hashes + appends).
- **M2 (storage dedup)**: (a) first capture's total mem.pack + meta.log
  growth ≤ stream_bytes + 8 MiB (manifest + index overhead is honest); (b)
  second capture after the guest dirties ≤ 1 MiB grows mem.pack + meta.log
  by ≤ 8 MiB total (novel pages + manifest + tail), against the status quo
  of a second full ~125 MB stream.
- **M3 (restore parity)**: 4/4 children boot from the regenerated stream
  and print G6_VERIFY_OK; each child's guest-side sha256 over the pre-fork
  RAM marker file matches the parent's pre-fork value (RAM-fidelity proof
  through content — initramfs/tmpfs files are RAM-resident); per-child
  QEMU-start→G6_VERIFY_OK < 1000 ms (join runs before QEMU starts and is
  measured separately: ≤ 2000 ms).
- **M4 (round-trip property, unit)**: for synthetic streams,
  parse(join(split(s))) yields s's exact page set; the splitter rejects
  bad magic, version ≠ 3, unknown page flags, unknown config subsections,
  and truncated tails (fail loud, no silent corruption).

## Gate plan

New `scripts/gate9-memsnap.sh`, cloning gate6-fork.sh's harness (fixture,
daemon/QEMU helpers, marker protocol) with four changes:

1. Parent workload additionally writes a 64 MiB random RAM marker file
   (tmpfs) and records its guest-side sha256 pre-fork.
2. After capture: `memsnap split` (timed, M1); guest dirties ≤ 1 MiB;
   second capture + split (M2 a/b measured from file sizes).
3. `memsnap join` → `regen.vmstate` (timed, M3 budget); 4 children boot
   with `-incoming file:regen.vmstate` on otherwise identical configs.
4. Checks: M1–M3 budgets, all of gate6's consistency markers
   (G6_BOUNDARY_READY, G6_VERIFY_OK held-fd == fresh-open == $EXPECT,
   G6_WORKLOAD_DONE), plus per-child marker-file sha256 equality.

M4 runs in `cargo test -p agentvfs` (synthetic-stream fixtures built by the
test; no QEMU needed). Regression suite: gate6 itself must stay green
unmodified (the non-CAS path is the fallback), plus gate5/gate4 once.

## Risks

1. **Wire-format drift** — the parser/rebuilder is pinned to the gate's
   QEMU 8.2.2 by strict validation (magic, version 3, flag set, known
   subsections, mandatory footers). Same-binary-both-ends is already the
   fork design's assumption (children run identical machine configs). A
   newer QEMU with switchover-start (`0x08`) or mapped-ram fails loudly at
   split, never silently.
2. **Section-id assumptions** — ids are registration-order, not fixed; the
   manifest carries the captured ids and join reuses them (never hardcoded).
3. **Tail opacity** — device sections are never parsed, only bracketed by
   the ram/device structural boundary (true for precopy) and the EOF byte.
4. **Destination-zero assumption** — join omits zero pages; correct iff the
   destination RAMBlock starts zeroed (fresh memfd: yes; gate boots fresh
   QEMUs only). A future "restore onto a reused/dirty backend" mode must
   emit explicit ZERO records — recorded, not supported.
5. **Duplicate pages in live streams** — resolved last-writer-wins, matching
   the loader (ram.c:4305+); gate captures are stopped-VM anyway.

## Open questions

1. Where `memsnap` lives long-term (crate bin vs. the future fork
   orchestrator from Phase 6 open question 1).
2. Manifest RLE compression (4.2 MiB per 512 MiB RAM) and whether large
   pages (2 MiB chunks with 4 KiB sub-hashing) are worth it for 9b.
3. Checkpoint-discard policy for mem.pack (reference counting from live
   manifests; joins the cross-layer GC question from Phase 6 open
   question 3).
4. The 9b handoff shape: the manifest is the uffd-servable image; whether
   `block_uffd.rs`'s Firecracker protocol consumes it directly or through
   an adapter.

## Implementation notes (as-merged)

(To be stamped when landed.)
