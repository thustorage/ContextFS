# AgentVFS Rust Core: Vendored Nydus + Portable CAS

- Status: proposed
- Date: 2026-07-28
- Scope: `explore.md` revision 2, Phases 1 and 2
- Baseline: `explore` at `7695afe`
- Prerequisite: Phase 0 spike — **complete, 2026-07-28**; two results folded into
  Phase 2 (see Assumptions)

## Context

`docs/explore.md` establishes the architecture: AgentVFS becomes the writable,
branchable layer inside a Nydus virtio-fs daemon, consuming `RafsSuper` directly
as its immutable base, with sandbox fork (memory + filesystem) as the deliverable.

This spec covers only the two phases that produce compilable artifacts with no
guest involved:

- **Phase 1** — vendor Nydus into the AgentVFS tree and make it build.
- **Phase 2** — port the CAS core to Rust and extend the entry format.

`impl FileSystem for AgentVfs` (Phase 3) is deliberately out of scope. Phase 2
delivers a library with no FUSE surface, verifiable entirely by hash equality
against the existing C++ implementation.

## Goals

1. Vendored Nydus sources build in-tree, with provenance and license attribution
   recorded, and re-syncing upstream stays tractable.
2. A Rust `agentvfs` crate reproduces the current CAS format **byte-exactly** —
   same directory tree in, same blake3 root hash out as the C++ implementation.
3. That crate then writes an extended format expressing hardlinks, xattrs, and
   special files, which a Linux rootfs requires and the current format cannot
   represent.
4. The port is verifiable without a VM, a guest kernel, or virtio-fs.

## Non-Goals

- Any `FileSystem` / FUSE / virtio-fs implementation (Phase 3).
- Inode and handle tables (Phase 3).
- Chunk-addressed blobs (Phase 8) — the format reserves space, nothing more.
- Porting the C++ control plane, telemetry, or platform adapters. They stay C++.
- Removing or modifying the C++ CAS implementation. It keeps shipping.

## Assumptions

Phase 0 is complete (2026-07-28, executed — see `docs/explore.md`). Two results
bind this spec:

1. **Hardlinks, FIFOs, and sockets survive RAFS** (`links=2`, `prw-`, `srwx`
   in-guest). The lower layer represents what the upper layer cannot, so the
   format gaps are measured rather than inferred.
2. **Guest cache invalidation is timeout-driven and tears** — data refreshed in
   ~2 s while `stat` still showed the old size. Making invalidation atomic is
   Phase 3/5 work on the inode table, *not* a format field; see "No generation
   counter here".

## Phase 1 — Vendor Nydus

### What to copy

From `thirdparty/nydus` at `e3190057` (2026-07-26) into `src/vendor/nydus/`:

| Crate | Why |
|---|---|
| `rafs` | `RafsSuper`, inode traits, chunk metadata — the immutable base |
| `storage` | `BlobDevice`, `BlobCache`, backends (registry/OSS/S3/http-proxy) |
| `service` | virtiofs backend, `fs_service` composition, `block_device`, `block_uffd` |
| `api` | config types shared by the above |
| `utils` | digest, compress, metrics |

`builder` is **not** vendored. Base-image generation invokes the upstream
`nydus-image` binary from the test harness. Revisit only if in-tree image
generation becomes necessary.

### Layout

```text
src/vendor/nydus/
  README.md          # provenance: commit, date, file list, local changes
  rafs/  storage/  service/  api/  utils/
```

`thirdparty/nydus` stays in place as a reference for diffing. It is not a build
input, and nothing in `src/` may path-depend on it.

### Rules

1. **SPDX headers verbatim.** Every copied file keeps its
   `SPDX-License-Identifier` line and its Ant Group / Alibaba Cloud / Intel
   copyright lines. No reformatting, no header rewriting.
2. **Provenance in `README.md`** — upstream commit, copy date, exact file list,
   and every local modification with its rationale.
3. **Local changes in marked blocks:**
   ```rust
   // === AGENTVFS LOCAL CHANGE BEGIN: <reason> ===
   // === AGENTVFS LOCAL CHANGE END ===
   ```
   A re-sync script greps for these markers and reports them against a fresh
   upstream copy.
4. **No gratuitous edits.** If a change can live in the `agentvfs` crate instead
   of a vendored file, it goes in the crate.

### Licensing

Nydus is `Apache-2.0 OR BSD-3-Clause` (workspace, `rafs`, `storage`, `utils`,
`api`) or `Apache-2.0` (`service`, `upgrade`). AgentVFS is Apache-2.0, so both
are compatible. Required: `NOTICE` gains an attribution section naming the
upstream project, commit, and license terms. This is a hard deliverable, not a
follow-up.

### Build integration

Nydus pins Rust 1.94.0 and the stack `fuse-backend-rs 0.14.0`, `vhost 0.15.0`,
`vhost-user-backend 0.21.0`, `virtio-queue 0.17.0`, `vm-memory =0.17.1`. Pin the
same versions — `vm-memory` is already an exact pin upstream because the
`GuestMemory` traits are not semver-stable across the vm-virt ecosystem.

A Cargo workspace at `src/` (or the repo root) with members `vendor/nydus/*` and
`agentvfs`. The existing CMake build is untouched; Rust is an additive target, so
`cmake --build` keeps working for anyone not building the daemon. CI gains a
`cargo build`/`cargo test` job; the C++ jobs are unchanged.

### Phase 1 exit criteria

- `cargo build` succeeds for all vendored crates plus an empty `agentvfs` crate.
- A smoke test opens a `nydus-image`-built RAFS image via `RafsSuper`, resolves a
  path with `ino_from_path`, and reads a file through `BlobDevice`. No AgentVFS
  code, no FUSE, no guest — this proves the vendored base layer is usable as a
  library.
- `src/vendor/nydus/README.md` and `NOTICE` are complete.
- A re-sync check reports zero unmarked divergence from `thirdparty/nydus`.

## Phase 2 — The `agentvfs` crate: CAS core port

### What is being ported

The C++ core, per `explore.md`'s disposition table (3,674 LOC):

| C++ | Rust | Notes |
|---|---|---|
| `src/cas/hash.h` | `hash.rs` | blake3, 32-byte, hex helpers |
| `src/cas/object_store.{h,cpp}` | `object_store.rs` | content-addressed store |
| `src/cas/working_tree.{h,cpp}` | `working_tree.rs` | two-level COW path map |
| `src/cas/tree_serialize.{h,cpp}` | `tree_serialize.rs` | tree objects |

Everything else stays C++.

### The format, as it exists today

Verified by reading the implementation. The Rust port must reproduce this
byte-exactly before it may change anything.

**Object hash** (`object_store.cpp:147`):
```text
hash = blake3(type_tag || body)          # type_tag is "blob" | "tree" | "commit", no separator
```

**Blob body** (`object_store.cpp:381`):
```text
body = size_le64 || content
hash = blake3("blob" || size_le64 || content)
```

**On-disk object**: 12-byte header (`BlobView::kPayloadOffset`) then payload;
physical size is validated as `12 + payload_size`.

**Object path** (`object_store.cpp:486`): `objects/<hex[0..2]>/<hex>` — 2-char
shard prefix, full 64-char hex filename.

**Tree entry encoding** (`tree_serialize.cpp:11`), children sorted by name,
little-endian, no padding:
```text
count_u32
repeated: name_len_u16 || name_bytes || mode_u32 || kind_u8 || hash_32
```

`EntryKind` is `Blob=0, Tree=1, Symlink=2, Deleted=3` (`working_tree.h:15`).
`WorkingTreeEntry` is `{kind, hash, mode}` — 
**no link identity, no xattrs, no device numbers.**

Blob and Symlink entries whose hash is `ZERO_HASH` are skipped during
serialization (`tree_serialize.cpp:73`) — a deliberate exclusion of
never-materialized entries that the port must preserve, since it affects the root
hash.

### The format gaps, measured

Checked on this host, not reasoned about:

- **Hardlinks** — 54 files under `/usr` have link count > 1, including
  `/usr/bin/git`. The format cannot express "these two paths are one inode," so a
  rootfs round-trip converts them to independent copies: content still dedups via
  CAS, but `st_nlink` is wrong and a write through one path is invisible through
  the other.
- **xattrs** — `/usr/bin/ping` carries `cap_net_raw=ep`; dropping it means `ping`
  cannot open a raw socket. AgentVFS has zero xattr support
  (`fuse_t_adapter.cpp:484` documents the `ENOSYS`), while RAFS implements
  `getxattr`/`listxattr` — so the upper layer would lose what the lower already
  represents.
- **Special files** — no `mknod`, no `EntryKind` variant. devtmpfs covers `/dev`
  at runtime, but `dpkg`/`rpm` create device nodes during install and ordinary
  software creates unix sockets in-tree.

This is why the port and the format extension are **one change**: doing them
separately means migrating a format twice.

### The extended format (v2)

Three approaches were considered.

**A. Extend the entry record in place.** Add fields to each tree entry: an
optional link-group id, an optional xattr-block hash, and device numbers for
special files. Simple, but it grows every entry — including the overwhelming
majority that need none of it — and every reader must understand every field.

**B. Side-table objects, entries reference them by hash (recommended).** The entry
record grows by one optional `attrs` hash. When present, it names a separate CAS
object holding whatever the entry needs: xattrs, device numbers, link identity.
Entries that need nothing carry `ZERO_HASH` and cost one extra 32-byte field.
Attribute blocks dedup across entries via CAS — and they dedup *hard*, since a
rootfs has few distinct xattr sets.

**C. Version the whole tree object and keep v1 readable.** Orthogonal to A/B,
and required regardless.

Recommendation: **B plus C.** B keeps the common path cheap and makes each new
capability an attrs-block field rather than an entry-record change, which matters
because chunk-addressing (Phase 8) is coming and will want the same treatment. C
is non-negotiable: existing stores must remain readable.

Format v2:

```text
tree object body:
  magic[4] = b"AVT2"          # literal bytes, NOT an integer — no endianness
  version_u32 = 2
  count_u32
  repeated entry:
    name_len_u16 || name_bytes
    mode_u32
    uid_u32                   # see "Ownership" below
    gid_u32
    kind_u8                   # Blob=0 Tree=1 Symlink=2 Deleted=3 Device=4 Fifo=5 Socket=6
    flags_u8                  # bit0: attrs present
    hash_32                   # content hash; ZERO_HASH for special files
    [attrs_hash_32]           # iff flags bit0
```

**Ownership.** `uid`/`gid` go in the entry record, not the attrs block. A rootfs
has many non-root-owned files, so the common-path argument for side-tabling does
not apply — side-tabling would spend a 32-byte hash to save 8 bytes on a majority
of entries.

**No generation counter here.** An earlier draft put a hash-excluded
`generation_u64` in this record to serve Phase 5's atomic invalidation. That is
unsound: `write_object` returns early on a dedup hit and discards the body
(`object_store.cpp:160-176`), so a field excluded from the hash is never
re-written once the hash exists — the counter would silently freeze at its first
value. Including it in the hash instead would break CAS dedup, which Gate 7
measures. A per-branch epoch in the branch ref or commit object would store
correctly, but that is one value per branch, not per entry.

The general rule, since this will recur: **everything inside a CAS object is
content and is hashed.** Generation is per-inode mutation history, not content,
so no field placement inside an immutable object fixes it. **Phase 3's inode
table owns it as runtime state** — FUSE generation guards nodeid reuse and never
needs to survive a restart, since every guest nodeid is invalid after one.

Version detection: v1 bodies begin with `count_u32` little-endian. Reading
`b"AVT2"` as an LE u32 gives 0x32545641 = 843,468,353 entries, which at a 39-byte
minimum per entry would require a 32 GiB tree object — not physically
representable. So the magic is an unambiguous discriminator. Readers dispatch on
the first four bytes; writers emit v2 only.

The magic is defined as **literal bytes**, not an integer, precisely so this check
cannot be broken by an endianness mistake in either implementation. The same rule
applies to the attrs-block magic.

Attrs block (its own CAS object, type tag `attrs`):

```text
magic[4] = b"AVAT"            # literal bytes
count_u32                     # number of records
repeated record:
  tag_u8                      # 1=xattr 2=device 3=link_group
  len_u32
  payload[len]
```

- `xattr`: `name_len_u16 || name || value_len_u32 || value`, records sorted by
  name for hash stability.
- `device`: `major_u32 || minor_u32`.
- `link_group`: `group_id_32` — a stable id shared by all paths of one inode.
  Derived as `blake3("linkgroup" || first_path_in_sort_order)` so it is
  deterministic and independent of scan order.

Hardlink semantics: every path in a link group carries the same `link_group` id
and the same content hash. `st_nlink` is the group's path count. A write through
any path in the group updates all of them — which the crate implements by
resolving to the group before mutating. This is a real behavioural requirement,
not just an encoding one, and it is the part most likely to have bugs.

### Interface

```rust
pub struct ObjectStore { /* root path, size cache, pending set */ }

impl ObjectStore {
    pub fn write_blob(&self, data: &[u8]) -> Result<Hash>;
    pub fn read_blob(&self, hash: &Hash) -> Result<Vec<u8>>;
    pub fn open_blob(&self, hash: &Hash) -> Result<BlobHandle>;   // fd + payload size
    pub fn blob_payload_size(&self, hash: &Hash) -> Result<u64>;  // cached
    pub fn write_tree(&self, body: &[u8]) -> Result<Hash>;
    pub fn read_tree(&self, hash: &Hash) -> Result<Vec<u8>>;
    pub fn write_attrs(&self, body: &[u8]) -> Result<Hash>;
    pub fn read_attrs(&self, hash: &Hash) -> Result<Vec<u8>>;
    pub fn object_exists(&self, hash: &Hash) -> bool;
    pub fn fsync_pending(&self, hashes: &[Hash]) -> Result<()>;
}

pub struct WorkingTree { /* base map + delta map, base_authoritative flag */ }

impl WorkingTree {
    pub fn lookup(&self, path: &Path) -> Option<&Entry>;   // delta, then base
    pub fn upsert(&mut self, path: &Path, entry: Entry);
    pub fn remove(&mut self, path: &Path);                 // tombstone
    pub fn set_base(&mut self, map: BTreeMap<PathBuf, Entry>);
    pub fn for_each_including_deleted(&self, f: impl FnMut(&Path, &Entry));
    pub fn link_group(&self, path: &Path) -> Option<LinkGroupId>;
}

pub struct Entry {
    pub kind: EntryKind,
    pub hash: Hash,
    pub mode: u32,
    pub attrs: Option<Hash>,
}
```

`serialize_working_tree` / `rebuild_working_tree` keep their current contracts,
including the distinction `rebuild` draws between a genuinely missing tree object
(error prefixed `tree object missing`, which rollback maps to
retention-compaction) and a present-but-corrupt one. That distinction is
load-bearing for rollback and must survive the port.

Deliberately **not** in Phase 2: `RafsSuper` base resolution. `WorkingTree`'s
fall-through terminates at its own base map. Phase 3 extends the terminal case to
consult `RafsSuper`. Keeping that out here is what makes Phase 2 testable without
an image.

### Conformance: the central verification device

Two implementations of one format is the accepted cost of this design. The
mitigation has to be mechanical, not aspirational.

**The oracle.** A test binary in each language, `cas-digest`, that takes a
directory path and prints the root tree hash:

```console
$ ./build/cas-digest --v1 /tmp/fixture
a3f1...  (64 hex)
$ cargo run --bin cas-digest -- --v1 /tmp/fixture
a3f1...  (64 hex)
```

**Test 1 — v1 byte-exactness.** Over a fixture corpus, both implementations must
print identical hashes. This is the acceptance gate for the port itself, and it
must pass **before** any v2 code is written. Any divergence means the port
misread the format, and the failure is diagnosed by comparing serialized tree
bodies byte-for-byte, not by inspecting hashes.

Fixture corpus, checked in as a generator script rather than binary blobs:
empty tree; single file; nested dirs; symlink; a name needing UTF-8 multibyte
encoding; a name at the 65535-byte `name_len_u16` boundary; entries whose sort
order differs between byte-order and locale collation; a `ZERO_HASH` blob entry
(exercising the skip rule); a tombstone; 10k-entry directory.

**Test 2 — v1 read compatibility.** The Rust implementation reads a v1 store
written by C++ and reconstructs an identical `WorkingTree`. Verified by comparing
`for_each_including_deleted` output, not by hash, so that a mismatch localizes to
a path.

**Test 3 — v2 round-trip.** Rust writes v2, reads it back, compares trees. Fixtures
add: a file with three xattrs; a `security.capability` value copied from a real
setcap binary; a hardlink group of three paths; a char device; a block device; a
FIFO; a socket; a hardlink group where one member is later unlinked; an xattr
value at the 64 KiB boundary.

**Test 4 — v2 determinism.** The same logical tree serialized twice, and
serialized from two different insertion orders, produces the same hash. This is
what makes CAS dedup work and is easy to break with `HashMap` iteration.

**Test 5 — rootfs round-trip.** The real acceptance test: ingest an actual
container rootfs, serialize, rebuild, and diff against the source with a
comparison that includes link counts, xattrs, and device numbers — not just
content. `tar --acls --xattrs` output equality is a reasonable oracle. This is the
test that would have caught all three format gaps.

**Test 6 — property tests.** `proptest` over random tree shapes: serialize →
deserialize → serialize is a fixpoint; hash equality iff tree equality.

CI runs 1–4 and 6 on every commit. Test 5 is the one that would have caught all
three format gaps, so run it on every commit against a small fixture rootfs and
nightly against a full downloaded one.

### Error handling

The Rust port uses `Result<T, CasError>` where the C++ uses sentinel returns
(`ZERO_HASH`, `false` + `last_error()`). Mapping:

| C++ | Rust |
|---|---|
| `ZERO_HASH` return + `last_error()` | `Err(CasError::…)` |
| `false` + `error` out-param | `Err` with the message preserved verbatim |
| `int` errno return (`open_blob`) | `Err(CasError::Io(errno))` |

Error *messages* are preserved verbatim where the C++ tests or the control plane
match on their text — specifically the `tree object missing` prefix. Changing that
string silently breaks rollback's retention-compaction path.

Panics are forbidden in any code path reachable from a future FUSE request:
Phase 3 will put guest-controlled bytes through the deserializer, and a panic in a
vhost-user backend takes down the guest's filesystem. Deserialization returns
`Err` on every malformed input — no `unwrap`, no slice indexing without a bounds
check, no `from_utf8` without handling failure. Enforced by `#![deny(clippy::unwrap_used,
clippy::panic, clippy::indexing_slicing)]` on the serialization module, and by a
fuzz target (`cargo-fuzz`) over `deserialize_tree_entries` that must survive a
soak before Phase 3 begins. Non-UTF-8 filenames are legal on Linux, so paths are
`OsStr`/`Vec<u8>`, never `String` — a detail the C++ side gets for free with
`std::string` and which is easy to get wrong in Rust.

### Concurrency

The C++ uses `std::shared_mutex` for the tree and `std::mutex pending_mu_` for the
pending-fsync set, with a documented ordering constraint around blob-size cache
invalidation and GC sweeps. The Rust port mirrors this with `RwLock` and `Mutex`,
and carries the same lock-ordering documentation. Known open issue from the
`fuse-improve` work — `checkpoint_mu` over `open_blob` — is **not** reproduced;
the port takes the corrected ordering, and the spec records that it intentionally
diverges from current C++ behaviour here.

The mtime-refresh-under-lock dedup adoption in `write_object`
(`object_store.cpp:157`) is subtle and load-bearing for GC correctness: it ensures
either the writer refreshes first and removal sees a fresh object, or removal wins
and the write republishes. Port it deliberately, with the comment intact.

### Migration

Existing stores are v1. The rule is simple: **read both, write v2.**

No conversion pass, no store rewrite. A v1 tree object stays valid forever and is
read by the v2 reader via magic detection. The first checkpoint after upgrade
writes v2 tree objects; v1 objects already in the store remain referenced by older
commits and are never rewritten. GC treats both alike.

Consequence to accept explicitly: a store written by the Rust implementation is
**not** readable by the current C++ implementation, because C++ has no v2 reader.
Options considered — backport a v2 reader to C++, or version-gate the store. The
recommendation is to **backport read-only v2 support to the C++ implementation** as
part of this phase, because the C++ control plane and telemetry paths still open
these stores and a one-way format fork would strand them. That is a small, bounded
addition (one branch in `deserialize_tree_entries`, one attrs-block parser) and it
keeps the two implementations mutually intelligible, which is the same property the
conformance tests depend on.

### Repository layout

```text
src/
  agentvfs/                 # new Rust crate
    Cargo.toml
    src/
      lib.rs
      hash.rs
      object_store.rs
      working_tree.rs
      tree_serialize.rs      # v1 read, v2 read+write
      attrs.rs               # attrs-block encode/decode
    tests/
      conformance.rs
      roundtrip.rs
      proptest.rs
    fuzz/
      fuzz_targets/deserialize_tree.rs
    bin/
      cas_digest.rs
  vendor/nydus/{rafs,storage,service,api,utils}
  cas/                      # unchanged C++, gains a v2 reader
tests/
  fixtures/gen_corpus.sh    # generates the conformance corpus
```

### Phase 2 exit criteria

1. Conformance tests 1, 2, 4, 6 pass in CI.
2. Test 3 passes.
3. Test 5 passes against at least one real container rootfs, with link counts,
   xattrs, and device numbers preserved.
4. The fuzz target survives a soak with no panic and no OOM.
5. C++ reads v2 stores.
6. **Mutation changes the tree hash**: mutating any entry — content, mode, owner,
   or attrs — produces a different root hash, and an unchanged tree re-serializes
   to the same hash. No field is excluded from the hash.
7. `#![deny(...)]` lints hold on the serialization module with no
   `#[allow]` escapes.
8. `cargo test`, `cargo clippy -- -D warnings`, and the existing C++ suite all
   pass.

Not required to exit: any FUSE surface, any `RafsSuper` integration, any guest.

## Sequencing and risk

Phase 1 and Phase 2 are independent and can proceed in parallel — Phase 2 has no
dependency on vendored Nydus, since it terminates at `WorkingTree`'s own base map.
Phase 1's exit criterion (read a RAFS image as a library) is what Phase 3 needs.

Ordered by risk:

1. **Hardlink write semantics** — the highest-risk item, because it is a
   behavioural change, not an encoding change. Write-through-any-path-updates-all
   interacts with tombstones and with copy-up. Mitigate with the
   unlink-one-member-of-a-group fixture and explicit tests for write visibility
   across a group.
2. **v1 byte-exactness** — mechanical but unforgiving. The `ZERO_HASH` skip rule
   and byte-wise name sorting are the two most likely misses. Diagnosed by
   comparing bodies, not hashes.
3. **Mutable state in immutable objects** — the trap the generation counter fell
   into, and it will recur. `write_object` discards the body on a dedup hit, so
   any field not covered by the hash can never be updated once the hash exists.
   Rule: everything in a CAS object is content and is hashed; per-inode or
   per-session state lives in the inode table or the branch ref.
4. **Non-UTF-8 paths** — a Rust-specific hazard with no C++ counterpart. Choosing
   `Vec<u8>`/`OsStr` at the interface boundary on day one avoids a painful later
   refactor.
5. **Vendored-crate build friction** — Nydus crates have feature flags
   (`virtiofs`, `block-device`, `block-nbd`, `fusedev`) whose interactions are not
   all exercised upstream. Budget time for feature-flag archaeology.
6. **Two-implementation drift** — bounded by conformance tests running on every
   commit, plus the C++ v2 reader keeping both sides honest.

## Open questions

**`link_group` derivation.** The spec derives it as
`blake3("linkgroup" || first_path_in_sort_order)`, which is deterministic but
*unstable*: adding a lexicographically-earlier path to a group changes the id.
Decide before implementing — a content-hash-plus-disambiguator or a recorded
random id both avoid this.

**xattr survival through RAFS is inferred, not measured** — the Phase 0 fixture
could not plant `security.capability` without root. Cheap to close, and should be
closed before the v2 encoding is frozen, since it is the one gap whose
representation is unverified.

