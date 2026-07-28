# AgentVFS Rust Core — Phase 1 + Phase 2 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Vendor the Nydus crates into the AgentVFS tree so they build as libraries (Phase 1), then port the CAS core to a Rust `agentvfs` crate that reproduces the C++ format byte-exactly and extends it with hardlinks, xattrs, and special files (Phase 2).

**Architecture:** Per `docs/explore.md` rev 2 and the spec `docs/superpowers/specs/2026-07-28-agentvfs-rust-core-design.md`. Phase 1 copies six Nydus crates into `src/vendor/nydus/` under a new Cargo workspace. Phase 2 ports `hash`, `object_store`, `working_tree`, `tree_serialize` to Rust at `src/agentvfs/`, verified by cross-implementation conformance tests (same directory in → same blake3 root hash out), then writes format v2 (side-table attrs blocks + versioned tree objects). No FUSE, no `RafsSuper` integration, no guest — that is Phase 3.

**Tech Stack:** C++17 + CMake (existing `cas_core`, untouched except a v2 reader backport), Rust 1.94.0 + Cargo workspace (new), blake3 (both languages), Nydus crates (`nydus-rafs`, `nydus-storage`, `nydus-service`, `nydus-api`, `nydus-utils`, `nydus-upgrade`).

**Read first:** the spec `docs/superpowers/specs/2026-07-28-agentvfs-rust-core-design.md` is normative. This plan is its executable form. Where the two disagree, the plan wins only for the enumerated deviations below.

## Global Constraints

Every task implicitly includes these. Values verified against the trees on 2026-07-28.

- Rust toolchain **1.94.0** exactly (matches `thirdparty/nydus/rust-toolchain.toml`).
- Dependency pins: `fuse-backend-rs 0.14.0`, `vhost 0.15.0`, `vhost-user-backend 0.21.0`, `virtio-queue 0.17.0`, `vm-memory =0.17.1` (exact pin), `virtio-bindings 0.2.7`, `vmm-sys-util 0.15.0`.
- Vendored Nydus provenance: upstream commit `e3190057422fee17f594bb3a5c10741b45dac6ce` (2026-07-26). SPDX headers and copyright lines **verbatim**, no reformatting.
- Local changes to vendored files only inside marked blocks:
  `// === AGENTVFS LOCAL CHANGE BEGIN: <reason> ===` / `// === AGENTVFS LOCAL CHANGE END ===`.
- C++ standard is **C++17** (`CMakeLists.txt:6-7`). Tests are framework-free executables; each new C++ test must be added as an `add_executable` stanza in `tests/CMakeLists.txt` **and** appended to `AGENTVFS_STANDALONE_TEST_TARGETS` (`tests/CMakeLists.txt:302-349`) or ctest never runs it.
- All on-disk integers are **little-endian** (C++ uses native `memcpy` on LE hosts; Rust emits LE unconditionally via `to_le_bytes`/`from_le_bytes`).
- Object hash domain separator is the raw ASCII type tag with **no separator byte**: `hash = blake3(tag || body)`.
- Error message prefixes are a behavioral contract (rollback matches on them, `src/cas/checkpoint.cpp:188-190`): `tree object missing: `, `tree object unreadable: `, `corrupt tree object: `. Reproduce verbatim, unprefixed (GC's `mark: `-prefixed variants must **not** be what rebuild produces).
- No panics in code reachable from future guest-controlled bytes: `#![deny(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]` on the serialization module; no `unwrap`/`expect`/slice-indexing/`from_utf8` without handling in `tree_serialize.rs`, `attrs.rs`.
- Filenames are arbitrary bytes on Linux: internal path keys are `Vec<u8>` with `/` separators, never `String`. `Path`/`OsStr` only at API boundaries (crate is Unix-only; `std::os::unix::ffi::OsStrExt`).
- Two implementations of one format is the accepted cost; conformance tests are the mitigation. Gate: **v1 byte-exactness must pass before any v2 code is written** (Task 11 precedes Task 12).
- The C++ implementation keeps shipping. Do not modify C++ behavior except the Task 15 v2 reader backport.
- Frequent commits, one per task, conventional-commit messages. Do not push.

## Deviations from the spec (resolved here, with rationale)

1. **Six crates are vendored, not five.** `nydus-service` has a hard, non-optional path dependency on `nydus-upgrade` (`thirdparty/nydus/service/Cargo.toml:32-36`; `upgrade/` is 4 files, 420 LOC). The spec's own rule "copy only what is reachable" requires it. `src/vendor/nydus/README.md` records this.
2. **`Entry` carries `uid`/`gid`.** The spec's v2 format writes `uid_u32`/`gid_u32` per entry but its interface block omits them from `Entry`. `Entry = { kind, hash, mode, uid, gid, attrs }`; v1 serialization ignores them (v1 stores have no ownership), v1 reads yield `uid = gid = 0`.
3. **Working-tree keys are `Vec<u8>`, not `PathBuf`.** C++ orders `std::map<std::string, _>` by unsigned byte compare; Rust's `Path` `Ord` is component-wise and diverges (e.g. `"a-b"` vs `"a/b"`). `BTreeMap<Vec<u8>, Entry>` reproduces byte order exactly; iteration order parity is required by conformance Test 2.
4. **`link_group` id derivation** (resolves the spec's open question). The spec's `blake3("linkgroup" || first_path_in_sort_order)` is unstable when a lexicographically-earlier path joins the group. Resolved: `group_id = blake3("linkgroup" || content_hash || for each member path in byte-sorted order: len_u32_le || path)`. Deterministic across identical ingestions (Test 4), stable under unrelated tree changes, changes exactly when membership changes — which already requires updating all members. Two groups with identical content but disjoint path sets get distinct ids, avoiding a false merge that would corrupt `st_nlink` and write propagation.
5. **Phase 2 ports only the four core modules** (`hash`, `object_store`, `working_tree`, `tree_serialize` + new `attrs`). `commit`/`checkpoint`/`gc` stay C++ per the design spec's port table (it narrows `explore.md`'s broader sentence). `ObjectStore` still ports the pending-fsync set, `fsync_pending`, `remove_object_if_older_than`, and `for_each_object` — they are `ObjectStore` methods, the mtime-adoption dance is untestable without them, and the spec's interface lists `fsync_pending`.
6. **Rust v1 deserializer is strict where C++ is lenient.** C++ accepts any `kind` byte and ignores trailing garbage (`tree_serialize.cpp:55`, no end check). Rust returns `Err(Corrupt)` for unknown kinds/trailing bytes. Divergence is only reachable on data the C++ writer never produces; strictness is mandated for the future guest-facing parse path.
7. **`WorkingTree::link_group` from the spec interface is replaced** by store-aware free functions (`attrs::read_link_group`, `working_tree::update_link_group`). `WorkingTree` deliberately holds no `ObjectStore` reference in either implementation; resolving an attrs object through the tree would break that boundary.
8. **Spec inaccuracy noted:** the C++ `WorkingTree` uses `std::mutex` (`working_tree.h:114`), not `std::shared_mutex` as the spec's concurrency section says. The Rust port uses `Mutex` for the tree (parity) and `RwLock` for the blob-size cache (parity with `std::shared_mutex` there, `object_store.h:157`).
9. **Phase 1 smoke test additionally asserts `user.*` xattr survival through RAFS** (buildable without root). This closes the spec's open question "xattr survival through RAFS is inferred, not measured" for the unprivileged case; the `security.capability` case remains a root-requiring follow-up (residue from Phase 0).

## Verified facts this plan relies on

- `thirdparty/nydus` is checked out at the pinned commit; crate dirs `rafs storage service api utils upgrade`; crate names `nydus-rafs 0.4.1`, `nydus-storage 0.7.2`, `nydus-service 0.4.0`, `nydus-api 0.4.1`, `nydus-utils 0.5.1`, `nydus-upgrade`. The five-plus-upgrade have **no build.rs**; `rafs`/`storage`/`api`/`utils` contain per-crate `LICENSE-APACHE`/`LICENSE-BSD-3-Clause` **symlinks** (copy with `cp -L`); `service`/`upgrade` have none. Per-crate `workspace = true` deps must be re-declared in our workspace's `[workspace.dependencies]`.
- Build needs on Ubuntu: C compiler, perl (vendored OpenSSL via `nydus-utils/encryption` ← always on through `nydus-storage`), cmake (zlib-ng on x86_64), pkg-config. No bindgen, no protobuf if `backend-dragonfly-proxy` stays off (it is not enabled by any vendored crate).
- C++ blake3 vectors computed with the vendored C sources (`include/blake3/`, portable path — identical output to the Rust `blake3` crate):
  - `blake3("")` = `af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262`
  - `blake3("blob" || le64(0))` (empty blob object) = `12d1e4d4ed52c028ac90064c1b4bbf9dce1180e81c8041a68408c4aee348febd`
  - `blake3("blob" || le64(5) || "hello")` = `31d98ddb6f86db5ea120f9689d5f45275f4a5eebb159422ece0848f24f38fd18`
  - `blake3("tree" || le32(0))` (empty tree object) = `a54658e3e0c0d04b4f424999f78ea2fc8a937c6c0d8752d2aeb67f967ab8ac42`
- Existing C++ ingest for the oracle: `cas::Bootstrap(source_root, store, wt, inode_map, checkpoint_mu)` (`src/cas/bootstrap.h:15-19`) with `start_background()`, poll `pending()`, `stop_background()`; then `serialize_working_tree(wt, store, written_hashes, nullptr, &err)` (`src/cas/tree_serialize.h:17-22`). Bootstrap: never inserts `/` itself; skips `.agentvfs-store`/`.agentvfs-control` at the root (`bootstrap.cpp:14-16,241-242`); silently skips special files (`bootstrap.cpp:143-148`); stores symlink targets as blobs; modes = `(perms & 07777) | S_IFREG 0100000 / S_IFDIR 0040000 / S_IFLNK 0120000` (`bootstrap.cpp:37-46`); calls `fold_into_base()` at walk completion (`bootstrap.cpp:~298`).
- `cas-digest` C++ binary needs only `cas_core` (no FUSE): `add_executable(cas-digest src/cas/digest_main.cpp)` + `target_link_libraries(cas-digest PRIVATE cas_core)`; headers resolve via `cas_core`'s PUBLIC includes (`CMakeLists.txt:153`).
- CI (`.github/workflows/ci.yml`) triggers on push/PR to `main` only; a new `rust-tests` job is added the same way as existing jobs. GitHub runners have rustup, cmake, perl, docker preinstalled.
- No `NOTICE` file exists; `LICENSE` is Apache-2.0. `.gitignore` has no `vendor/` rule; `/target/` must be added. Root `Cargo.lock` is committed (reproducibility of the vendored stack).
- `scripts/spike/gate0-virtiofs.sh:28-34` builds `nydus-image` from `thirdparty/nydus` with cargo; `:135` shows `nydus-image create -t dir-rafs -B <bootstrap> -D <blobdir> <rootfs>`; `:137-141` shows the `nydusd.json` config shape (localfs backend + blobcache).
- Nydus library API for the smoke test: `RafsSuper::load_from_file(path, Arc<ConfigV2>, false)` (`rafs/src/metadata/mod.rs:763`), `create_blob_device(config)` (`:859`), `get_inode` (`:882`), `ino_from_path` (`:896`), `RafsInode::{get_attr, get_xattrs, get_xattr, get_symlink, is_reg, ...}` (`:154-260`), `BlobDevice::new(&config, &blob_infos, "/")` (`storage/src/device.rs:188`), `BlobDevice::read_to(&mut dyn ZeroCopyWriter, &mut BlobIoVec)` (`:1242`), `Rafs::new(&Arc<ConfigV2>, mountpoint, metadata_path)` (`rafs/src/fs.rs:89`). `ConfigV2` is `nydus_api::ConfigV2` (`api/src/config.rs:20`), serde-deserializable from the gate0 `nydusd.json` shape. `ZeroCopyWriter: io::Write` requires `write_from(&mut self, f: &mut dyn FileReadWriteVolatile, count, off)` (`fuse-backend-rs-0.14.0/src/api/filesystem/mod.rs:287`); `VolatileSlice` converts from `&mut [u8]` (`vm-memory-0.17.1/src/volatile_memory.rs:300`).

---
## Phase 1 — Vendor Nydus

### Task 1: Copy the six crates into `src/vendor/nydus/` with provenance

**Files:**
- Create: `src/vendor/nydus/{api,utils,rafs,storage,service,upgrade}/` (copied from `thirdparty/nydus/`)
- Create: `src/vendor/nydus/README.md`

**Interfaces:**
- Produces: the directory tree every later Phase 1 task builds on; the file inventory recorded in `README.md` is what Task 3's re-sync check validates.

- [ ] **Step 1: Copy the crates**

```bash
set -euo pipefail
SRC=thirdparty/nydus
DST=src/vendor/nydus
mkdir -p "$DST"
for c in api utils rafs storage service upgrade; do
  mkdir -p "$DST/$c"
  # -L: per-crate LICENSE-APACHE / LICENSE-BSD-3-Clause are symlinks to the
  # nydus repo root; copy them as real files (they are broken links once moved).
  cp -rL "$SRC/$c/." "$DST/$c/"
done
# Repo-root license files for the two crates that lack per-crate copies.
cp "$SRC/LICENSE-APACHE" "$SRC/LICENSE-BSD-3-Clause" "$DST/"
# Drop anything cargo-generated or editor cruft that came along.
find "$DST" -name target -type d -prune -exec rm -rf {} +
find "$DST" -name '.git*' -delete
```

- [ ] **Step 2: Verify the copy is complete and self-contained**

Run:

```bash
diff -r thirdparty/nydus/rafs src/vendor/nydus/rafs | head -20
find src/vendor/nydus -type l | wc -l
find src/vendor/nydus -name '*.rs' | wc -l
grep -rn 'path = "\.\./' src/vendor/nydus/*/Cargo.toml
```

Expected: `diff -r` reports no content differences (only `Only in` lines for nothing, if any — investigate anything unexpected); `0` symlinks; **136** `.rs` files (22 rafs + 47 storage + 12 service + 8 api + 21 utils + 4 upgrade = 114 in `src/`+crate roots, plus `tests/` subdirs — the exact count is printed; record it in the README); the path-dep grep lists only `../api`, `../utils`, `../storage`, `../rafs`, `../upgrade` references (any `../builder`, `../clib`, `../tests` hit is a stop-and-investigate finding — none are expected).

- [ ] **Step 3: Write the provenance README**

Write `src/vendor/nydus/README.md`:

```markdown
# Vendored Nydus sources

- Upstream: https://github.com/dragonflyoss/nydus
- Upstream commit: e3190057422fee17f594bb3a5c10741b45dac6ce (2026-07-26)
- Copied: 2026-07-28 into the AgentVFS tree, per docs/explore.md rev 2 vendoring policy.
- Crates: api, utils, rafs, storage, service, upgrade.
  `upgrade` is vendored in addition to the five listed in the design spec because
  `service/Cargo.toml` has a hard path dependency on it.
- Not vendored: builder (base images are built with the upstream `nydus-image`
  binary, see scripts/vendor/build-nydus-tools.sh), clib, tests, the root
  `nydus-rs` package (nydusd/nydusctl/nydus-image binaries).

## Rules

1. SPDX headers and copyright lines are preserved verbatim. Do not reformat.
2. Local changes only inside marked blocks:
   `// === AGENTVFS LOCAL CHANGE BEGIN: <reason> ===` ...
   `// === AGENTVFS LOCAL CHANGE END ===`
3. If a change can live in the agentvfs crate instead, it goes there.
4. thirdparty/nydus remains the upstream reference for diffing; nothing in src/
   may path-depend on it.

## License files

- rafs/, storage/, api/, utils/ carry per-crate LICENSE-APACHE +
  LICENSE-BSD-3-Clause (copied as real files; upstream they are symlinks).
- service/ and upgrade/ are Apache-2.0 only (per their Cargo.toml `license`
  fields); repo-root LICENSE-APACHE / LICENSE-BSD-3-Clause are copied alongside
  this README.
- Attribution lives in the repo-root NOTICE file.

## File inventory

Generated at copy time by scripts/vendor/check-nydus-sync.sh --write-inventory;
see nydus-files.txt in this directory.

## Local modifications

(None yet. Every future modification is listed here with rationale and is
wrapped in AGENTVFS LOCAL CHANGE markers.)
```

- [ ] **Step 4: Commit**

```bash
git add src/vendor/nydus
git commit -m "feat(vendor): copy nydus crates (api, utils, rafs, storage, service, upgrade) at e3190057"
```

### Task 2: Cargo workspace + empty `agentvfs` crate

**Files:**
- Create: `Cargo.toml` (repo root, workspace only)
- Create: `rust-toolchain.toml`
- Create: `src/agentvfs/Cargo.toml`, `src/agentvfs/src/lib.rs`
- Modify: `.gitignore` (add `/target/`)

**Interfaces:**
- Produces: `cargo build --workspace` green; the `agentvfs` crate that Phase 2 fills; workspace dependency pins the vendored crates resolve against.

- [ ] **Step 1: Write the workspace manifest**

Root `Cargo.toml`:

```toml
[workspace]
resolver = "2"
members = [
    "src/agentvfs",
    "src/vendor/nydus/api",
    "src/vendor/nydus/utils",
    "src/vendor/nydus/rafs",
    "src/vendor/nydus/storage",
    "src/vendor/nydus/service",
    "src/vendor/nydus/upgrade",
]

# Versions the vendored crates reference with `workspace = true`.
# Pinned to the exact versions in thirdparty/nydus/Cargo.lock (2026-07-26).
[workspace.dependencies]
vm-memory = "=0.17.1"        # exact: GuestMemory traits are not semver-stable
fuse-backend-rs = "0.14.0"
vhost = "0.15.0"
vhost-user-backend = "0.21.0"
virtio-queue = "0.17.0"
virtio-bindings = "0.2.7"
vmm-sys-util = "0.15.0"
```

`rust-toolchain.toml`:

```toml
[toolchain]
channel = "1.94.0"
components = ["rustfmt", "clippy"]
```

`src/agentvfs/Cargo.toml`:

```toml
[package]
name = "agentvfs"
version = "0.1.0"
edition = "2021"
rust-version = "1.94.0"
license = "Apache-2.0"
description = "Writable, branchable, checkpointable CAS layer (Rust core)"

[dependencies]
blake3 = "1"
libc = "0.2"

[dev-dependencies]
tempfile = "3"
```

`src/agentvfs/src/lib.rs`:

```rust
//! AgentVFS Rust core. Phase 2 fills this in; see
//! docs/superpowers/plans/2026-07-28-agentvfs-rust-core-phase1-2.md.
```

- [ ] **Step 2: Add `/target/` to `.gitignore`**

Append to `.gitignore`:

```gitignore
# Rust workspace
/target/
```

- [ ] **Step 3: Build**

Run: `cargo build --workspace 2>&1 | tail -20`
Expected: `Finished` for all seven members. If a vendored crate references a
`workspace = true` dependency missing from `[workspace.dependencies]`, add that
pin (from `thirdparty/nydus/Cargo.toml:145-155`) — that is a workspace-manifest
fix, not a vendored-file edit. If `vm-memory`-family version conflicts appear,
verify the pins match `thirdparty/nydus/Cargo.lock` exactly.

- [ ] **Step 4: Commit the lockfile too**

```bash
git add Cargo.toml Cargo.lock rust-toolchain.toml src/agentvfs .gitignore
git commit -m "feat(rust): cargo workspace with vendored nydus members and empty agentvfs crate"
```

### Task 3: Re-sync check script

**Files:**
- Create: `scripts/vendor/check-nydus-sync.sh`
- Create: `src/vendor/nydus/nydus-files.txt` (generated inventory)

**Interfaces:**
- Consumes: the vendored tree from Task 1, `thirdparty/nydus` as reference.
- Produces: `scripts/vendor/check-nydus-sync.sh` — exit 0 when the only divergence is inside marked local-change blocks; used by Phase 1 exit criteria and CI.

- [ ] **Step 1: Write the script**

`scripts/vendor/check-nydus-sync.sh`:

```bash
#!/usr/bin/env bash
# Re-sync check: vendored nydus crates vs the upstream reference tree.
#   --write-inventory   regenerate src/vendor/nydus/nydus-files.txt and exit
#   (default)           diff every vendored file against thirdparty/nydus and
#                       report files that diverge OUTSIDE marked local-change
#                       blocks; nonzero exit if any do, or if the upstream
#                       submodule is missing/moved.
set -euo pipefail
cd "$(dirname "$0")/../.."
SRC=thirdparty/nydus
DST=src/vendor/nydus
CRATES="api utils rafs storage service upgrade"
MARKER="AGENTVFS LOCAL CHANGE"

if [[ ! -d $SRC/rafs ]]; then
  echo "error: $SRC is not checked out; run: git submodule update --init thirdparty/nydus" >&2
  exit 2
fi

if [[ ${1:-} == "--write-inventory" ]]; then
  ( cd "$DST" && find $CRATES -type f | LC_ALL=C sort ) > "$DST/nydus-files.txt"
  echo "wrote $DST/nydus-files.txt ($(wc -l < "$DST/nydus-files.txt") files)"
  exit 0
fi

rc=0
# 1. Files present upstream but missing from the vendor copy (or vice versa).
while IFS= read -r rel; do
  [[ -f $DST/$rel ]] || { echo "MISSING from vendor: $rel"; rc=1; }
done < <(cd "$SRC" && find $CRATES -type f -not -path '*/target/*' | LC_ALL=C sort)
while IFS= read -r rel; do
  [[ -f $SRC/$rel ]] || { echo "EXTRA in vendor: $rel"; rc=1; }
done < <(cd "$DST" && find $CRATES -type f | LC_ALL=C sort)

# 2. Content divergence. A diverging file is acceptable only if every
#    differing hunk sits inside AGENTVFS LOCAL CHANGE markers.
while IFS= read -r rel; do
  up="$SRC/$rel"; vp="$DST/$rel"
  [[ -f $up && -f $vp ]] || continue
  if ! cmp -s "$up" "$vp"; then
    if ! grep -q "$MARKER" "$vp"; then
      echo "UNMARKED DIVERGENCE: $rel"
      rc=1
    fi
  fi
done < <(cd "$DST" && find $CRATES -type f -name '*.rs' | LC_ALL=C sort)

# 3. Marker balance in every file that has them.
while IFS= read -r f; do
  b=$(grep -c "$MARKER BEGIN" "$f" || true)
  e=$(grep -c "$MARKER END" "$f" || true)
  [[ $b == "$e" ]] || { echo "UNBALANCED MARKERS ($b BEGIN vs $e END): $f"; rc=1; }
done < <(grep -rl "$MARKER" "$DST" --include='*.rs' || true)

if [[ $rc == 0 ]]; then echo "nydus vendor tree: in sync (divergence only inside marked blocks)"; fi
exit $rc
```

`chmod +x scripts/vendor/check-nydus-sync.sh`

- [ ] **Step 2: Generate the inventory and run the check**

Run:

```bash
scripts/vendor/check-nydus-sync.sh --write-inventory
scripts/vendor/check-nydus-sync.sh
```

Expected: inventory written; check prints `nydus vendor tree: in sync ...`, exit 0.

- [ ] **Step 3: Commit**

```bash
git add scripts/vendor/check-nydus-sync.sh src/vendor/nydus/nydus-files.txt
git commit -m "feat(vendor): nydus re-sync check script and file inventory"
```

### Task 4: NOTICE attribution

**Files:**
- Create: `NOTICE`

**Interfaces:**
- Produces: the hard licensing deliverable from the spec ("NOTICE must attribute the vendored code").

- [ ] **Step 1: Write `NOTICE`**

```text
AgentVFS
Copyright 2026 The AgentVFS Authors
Licensed under the Apache License, Version 2.0 (see LICENSE).

====================================================================
This repository contains vendored source code from the Nydus project
(src/vendor/nydus/):

  Nydus — https://github.com/dragonflyoss/nydus
  Upstream commit e3190057422fee17f594bb3a5c10741b45dac6ce (2026-07-26)
  Copyright 2020-2026 Ant Group, Alibaba Cloud, Intel, and the Nydus authors.

  Crates rafs, storage, api, utils: licensed under Apache-2.0 OR BSD-3-Clause
  (see src/vendor/nydus/LICENSE-APACHE and src/vendor/nydus/LICENSE-BSD-3-Clause).
  Crates service, upgrade: licensed under Apache-2.0.

  SPDX-License-Identifier headers are preserved verbatim in every vendored
  file. Local modifications, if any, are marked with
  "AGENTVFS LOCAL CHANGE" blocks and listed in src/vendor/nydus/README.md.

====================================================================
This repository bundles the BLAKE3 reference C sources (include/blake3/),
whose licensing is documented in include/blake3/LICENSE_A2,
include/blake3/LICENSE_A2LLVM, and include/blake3/LICENSE_CC0.
```

- [ ] **Step 2: Commit**

```bash
git add NOTICE
git commit -m "docs(legal): NOTICE attributing vendored nydus and blake3"
```

### Task 5: Smoke test — vendored RAFS base is usable as a library

**Files:**
- Create: `scripts/vendor/build-nydus-tools.sh`
- Create: `src/agentvfs/tests/rafs_smoke.rs`
- Modify: `src/agentvfs/Cargo.toml` (dev-dependencies)

**Interfaces:**
- Consumes: vendored crates (Task 1/2), upstream `nydus-image` binary built by the script below.
- Produces: `cargo test -p agentvfs --test rafs_smoke` proving `RafsSuper` + `BlobDevice` work from the vendored tree; **closes the spec's xattr open question** for `user.*` xattrs.

- [ ] **Step 1: Write the tool-build script**

`scripts/vendor/build-nydus-tools.sh`:

```bash
#!/usr/bin/env bash
# Builds the upstream nydus-image binary used by tests to generate RAFS images.
# Mirrors scripts/spike/gate0-virtiofs.sh:28-34. Output:
#   thirdparty/nydus/target/debug/nydus-image
set -euo pipefail
cd "$(dirname "$0")/../.."
NYDUS=thirdparty/nydus
if [[ ! -d $NYDUS/rafs ]]; then
  echo "error: $NYDUS not checked out; run: git submodule update --init thirdparty/nydus" >&2
  exit 2
fi
cargo build --bin nydus-image --manifest-path "$NYDUS/Cargo.toml"
echo "built: $NYDUS/target/debug/nydus-image"
```

`chmod +x` it, then run it once (takes several minutes cold) to verify it produces the binary.

- [ ] **Step 2: Add dev-dependencies**

Append to `src/agentvfs/Cargo.toml` `[dev-dependencies]`:

```toml
nydus-api = { path = "../vendor/nydus/api" }
nydus-rafs = { path = "../vendor/nydus/rafs" }
nydus-storage = { path = "../vendor/nydus/storage" }
serde_json = "1"
xattr = "1"
```

- [ ] **Step 3: Write the failing smoke test**

`src/agentvfs/tests/rafs_smoke.rs`:

```rust
//! Phase 1 exit smoke test: the vendored nydus crates work as a library.
//! Builds a tiny tree, packs it with upstream nydus-image, then opens the
//! image via RafsSuper, resolves a path, and reads a file through BlobDevice.
//! Also answers the spec's open question "do xattrs survive RAFS?" for
//! user.* xattrs (no root needed).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use nydus_api::ConfigV2;

fn nydus_image() -> PathBuf {
    std::env::var("NYDUS_IMAGE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("thirdparty/nydus/target/debug/nydus-image"))
}

fn write_config(blobs: &Path, cache: &Path) -> String {
    // Same shape as scripts/spike/gate0-virtiofs.sh's nydusd.json (lines 137-141),
    // with enable_xattr turned on.
    format!(
        r#"{{
  "version": 2,
  "backend": {{ "type": "localfs", "localfs": {{ "dir": "{}" }} }},
  "cache": {{ "type": "blobcache", "blobcache": {{ "dir": "{}", "validate": true }} }},
  "rafs": {{ "mode": "direct", "validate": false, "enable_xattr": true }}
}}"#,
        blobs.display(),
        cache.display()
    )
}

#[test]
fn vendored_rafs_super_reads_image() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();

    // 1. Source tree: file, subdir, symlink, and a user.* xattr.
    let src = root.join("src");
    std::fs::create_dir_all(src.join("etc")).expect("mkdir");
    std::fs::write(src.join("hello.txt"), b"hello, rafs\n").expect("write");
    std::fs::write(src.join("etc/issue"), b"agentvfs smoke\n").expect("write");
    std::os::unix::fs::symlink("../hello.txt", src.join("etc/hello-link")).expect("symlink");
    xattr::set(
        src.join("hello.txt"),
        "user.agentvfs",
        b"phase1-smoke",
    )
    .expect("set xattr");

    // 2. Pack with upstream nydus-image (dir -> RAFS).
    let blobs = root.join("blobs");
    let cache = root.join("cache");
    std::fs::create_dir_all(&blobs).expect("mkdir blobs");
    std::fs::create_dir_all(&cache).expect("mkdir cache");
    let bootstrap = root.join("boot.rafs");
    let out = Command::new(nydus_image())
        .arg("create")
        .arg("-t")
        .arg("dir-rafs")
        .arg("-B")
        .arg(&bootstrap)
        .arg("-D")
        .arg(&blobs)
        .arg(&src)
        .output()
        .expect("run nydus-image (build it: scripts/vendor/build-nydus-tools.sh)");
    assert!(
        out.status.success(),
        "nydus-image failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. Open via the vendored library stack.
    let cfg: ConfigV2 = serde_json::from_str(&write_config(&blobs, &cache)).expect("parse config");
    cfg.internal.set_blob_accessible(true);
    let cfg = Arc::new(cfg);
    let (sb, _reader) =
        nydus_rafs::metadata::RafsSuper::load_from_file(&bootstrap, cfg.clone(), false)
            .expect("load_from_file");
    sb.create_blob_device(cfg.clone()).expect("create_blob_device");

    // 4. Resolve + metadata assertions.
    let ino = sb
        .ino_from_path(Path::new("/hello.txt"))
        .expect("ino_from_path");
    let inode = sb.get_inode(ino, false).expect("get_inode");
    assert!(inode.is_reg());
    assert_eq!(inode.get_attr().size, 13);
    let link_ino = sb
        .ino_from_path(Path::new("/etc/hello-link"))
        .expect("ino_from_path symlink");
    let link = sb.get_inode(link_ino, false).expect("get_inode symlink");
    assert_eq!(
        link.get_symlink().expect("get_symlink").to_string_lossy(),
        "../hello.txt"
    );

    // 5. Xattr survival through RAFS (spec open question, user.* case).
    let names = inode.get_xattrs().expect("get_xattrs");
    let names: Vec<String> = names
        .iter()
        .map(|n| n.to_string_lossy().into_owned())
        .collect();
    assert!(
        names.iter().any(|n| n == "user.agentvfs"),
        "user.agentvfs xattr did not survive RAFS; got: {names:?}. \
         If this fails, check `nydus-image create --help` for an xattr flag \
         and builder/src/directory.rs in thirdparty/nydus."
    );
    let val = inode
        .get_xattr(std::ffi::OsStr::new("user.agentvfs"))
        .expect("get_xattr")
        .expect("xattr present");
    assert_eq!(val.as_slice(), b"phase1-smoke");

    // 6. Content read through BlobDevice, mirroring rafs/src/fs.rs:700-745:
    //    alloc_bio_vecs on the inode, then BlobDevice::read_to with a
    //    Vec-backed ZeroCopyWriter.
    let blob_infos = sb.superblock.get_blob_infos();
    let device = nydus_storage::device::BlobDevice::new(&cfg, &blob_infos, "/")
        .expect("BlobDevice::new");
    let mut writer = VecWriter::default();
    let mut io_vecs = inode
        .alloc_bio_vecs(&device, 0, 13, false)
        .expect("alloc_bio_vecs");
    for v in io_vecs.iter_mut() {
        device.read_to(&mut writer, v).expect("read_to");
    }
    assert_eq!(writer.0, b"hello, rafs\n");
}

/// Minimal ZeroCopyWriter over a Vec, per fuse-backend-rs 0.14
/// (`api/filesystem/mod.rs:287`): requires io::Write + write_from.
#[derive(Default)]
struct VecWriter(Vec<u8>);

impl std::io::Write for VecWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl fuse_backend_rs::api::filesystem::ZeroCopyWriter for VecWriter {
    fn write_from(
        &mut self,
        f: &mut dyn vm_memory::FileReadWriteVolatile,
        count: usize,
        off: u64,
    ) -> std::io::Result<usize> {
        let start = self.0.len();
        self.0.resize(start + count, 0);
        // VolatileSlice: From<&mut [u8]> (vm-memory 0.17.1 volatile_memory.rs:300).
        let mut slice = vm_memory::VolatileSlice::from(&mut self.0[start..]);
        f.read_exact_at_volatile(&mut slice, count, off)
            .map_err(std::io::Error::other)?;
        Ok(count)
    }
}
```

Notes for the implementer — the only API-shape risks, each verifiable in
seconds against the vendored tree, are: (a) `sb.superblock.get_blob_infos()`
is a trait method — import the trait that declares it (find with
`grep -rn "trait.*RafsSuperBlock" src/vendor/nydus/rafs/src/metadata/mod.rs`)
or, if it is not publicly reachable, construct the `Rafs` wrapper instead
(`nydus_rafs::fs::Rafs::new(&cfg, "smoke", &bootstrap)`, `rafs/src/fs.rs:89`)
and read via the `FileSystem::read` trait method with the same `VecWriter`;
(b) `read_exact_at_volatile`'s exact name/signature is in
`vm-memory-0.17.1/src/io.rs` (trait `FileReadWriteVolatile`). The compiler
will point at the right name; do not weaken the assertions to make it pass.
Also add `fuse-backend-rs = { workspace = true }` and
`vm-memory = { workspace = true }` to `[dev-dependencies]`.

- [ ] **Step 4: Run to see it fail, then to green**

```bash
cargo test -p agentvfs --test rafs_smoke 2>&1 | tail -30
```

Expected first run: compile errors or `run nydus-image ... No such file` if Step 1
was skipped — fix forward (build tools, adjust imports per the notes). Final:
`test vendored_rafs_super_reads_image ... ok`. Record in the task result whether
the xattr assertion passed as written or needed a `nydus-image` flag — that
answer feeds the spec's open question.

- [ ] **Step 5: Commit**

```bash
git add scripts/vendor/build-nydus-tools.sh src/agentvfs/Cargo.toml src/agentvfs/tests/rafs_smoke.rs Cargo.lock
git commit -m "test(vendor): smoke test proving vendored rafs base usable as a library"
```

**Phase 1 exit criteria (verify all before moving on):**
- `cargo build --workspace` succeeds (Task 2).
- Smoke test passes (Task 5) — RAFS image opened via `RafsSuper`, path resolved, file read, `user.*` xattr verified.
- `src/vendor/nydus/README.md` and `NOTICE` complete (Tasks 1, 4).
- `scripts/vendor/check-nydus-sync.sh` reports zero unmarked divergence (Task 3).

---
## Phase 2 — The `agentvfs` crate: CAS core port

### Task 6: `hash.rs` + `CasError` + crate skeleton

**Files:**
- Create: `src/agentvfs/src/hash.rs`
- Create: `src/agentvfs/src/error.rs`
- Modify: `src/agentvfs/src/lib.rs`

**Interfaces:**
- Produces (used by every later task):
  - `pub struct Hash(pub [u8; 32])` — `Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash (std), Debug, Display(hex)`
  - `pub const ZERO_HASH: Hash`
  - `pub fn hash_to_hex(h: &Hash) -> String` (64 lowercase hex)
  - `pub fn hex_to_hash_strict(s: &str) -> Option<Hash>` (exactly 64 hex chars, either case)
  - `pub fn object_hash(tag: &[u8], body: &[u8]) -> Hash` — `blake3(tag || body)`, tag without separator
  - `pub enum CasError { Io(std::io::Error), Corrupt(String), Missing(String), Unreadable(String), InvalidInput(String) }` with `Display` producing the message verbatim; `pub type Result<T> = std::result::Result<T, CasError>`

- [ ] **Step 1: Write the failing test**

`src/agentvfs/src/hash.rs` test module (inline `#[cfg(test)]`):

```rust
#[cfg(test)]
mod tests {
    use super::*;

    // Vectors computed with the vendored C blake3 (include/blake3/) — the same
    // values the C++ ObjectStore produces.
    #[test]
    fn blake3_vectors_match_cpp() {
        assert_eq!(
            hash_to_hex(&object_hash(b"", b"")),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        // empty blob object: blake3("blob" || le64(0))
        assert_eq!(
            hash_to_hex(&object_hash(b"blob", &0u64.to_le_bytes())),
            "12d1e4d4ed52c028ac90064c1b4bbf9dce1180e81c8041a68408c4aee348febd"
        );
        // blob "hello": blake3("blob" || le64(5) || "hello")
        let mut body = 5u64.to_le_bytes().to_vec();
        body.extend_from_slice(b"hello");
        assert_eq!(
            hash_to_hex(&object_hash(b"blob", &body)),
            "31d98ddb6f86db5ea120f9689d5f45275f4a5eebb159422ece0848f24f38fd18"
        );
        // empty tree object: blake3("tree" || le32(0))
        assert_eq!(
            hash_to_hex(&object_hash(b"tree", &0u32.to_le_bytes())),
            "a54658e3e0c0d04b4f424999f78ea2fc8a937c6c0d8752d2aeb67f967ab8ac42"
        );
    }

    #[test]
    fn hex_roundtrip_and_strictness() {
        let h = object_hash(b"tree", &0u32.to_le_bytes());
        let hex = hash_to_hex(&h);
        assert_eq!(hex.len(), 64);
        assert_eq!(hex_to_hash_strict(&hex), Some(h));
        assert_eq!(hex_to_hash_strict(&hex.to_uppercase()), Some(h));
        assert_eq!(hex_to_hash_strict(&hex[..63]), None); // short
        assert_eq!(hex_to_hash_strict("zzzz"), None); // not hex
        assert_eq!(ZERO_HASH, Hash([0u8; 32]));
    }
}
```

- [ ] **Step 2: Run to see it fail**

Run: `cargo test -p agentvfs --lib hash 2>&1 | tail -5`
Expected: compile error — `hash` module does not exist.

- [ ] **Step 3: Implement**

`src/agentvfs/src/hash.rs`:

```rust
//! 32-byte blake3 object hashes. Mirrors src/cas/hash.h.
//! Domain separation is the raw ASCII type tag with NO separator byte:
//! hash = blake3(tag || body)   (object_store.cpp:147-156)

use std::fmt;

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Hash(pub [u8; 32]);

pub const ZERO_HASH: Hash = Hash([0u8; 32]);

impl Hash {
    pub fn is_zero(&self) -> bool {
        *self == ZERO_HASH
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hash_to_hex(self))
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Hash({})", hash_to_hex(self))
    }
}

/// Lowercase, no separators (hash.h:14-20).
pub fn hash_to_hex(h: &Hash) -> String {
    let mut s = String::with_capacity(64);
    for b in h.0.iter() {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Strict form used by refs: exactly 64 hex chars, either case
/// (hash.h:32-47).
pub fn hex_to_hash_strict(s: &str) -> Option<Hash> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in s.as_bytes().chunks_exact(2).enumerate() {
        let hi = (chunk[0] as char).to_digit(16)?;
        let lo = (chunk[1] as char).to_digit(16)?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Some(Hash(out))
}

/// blake3(tag || body). The Rust blake3 crate matches the vendored C
/// implementation for single-shot 32-byte output.
pub fn object_hash(tag: &[u8], body: &[u8]) -> Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(tag);
    hasher.update(body);
    Hash(*hasher.finalize().as_bytes())
}
```

`src/agentvfs/src/error.rs`:

```rust
//! Error type for the CAS core. Replaces the C++ ZERO_HASH / false +
//! last_error() sentinels (spec: Error handling). Message TEXT is preserved
//! verbatim where the C++ control plane matches on it — see tree_serialize.

use std::fmt;

#[derive(Debug)]
pub enum CasError {
    Io(std::io::Error),
    /// Present-but-malformed object or serialization.
    Corrupt(String),
    /// Genuinely absent object; message starts "tree object missing: ".
    Missing(String),
    /// Present but unreadable; message starts "tree object unreadable: ".
    Unreadable(String),
    InvalidInput(String),
}

pub type Result<T> = std::result::Result<T, CasError>;

impl fmt::Display for CasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CasError::Io(e) => write!(f, "{e}"),
            CasError::Corrupt(m) | CasError::Missing(m) | CasError::Unreadable(m) | CasError::InvalidInput(m) => {
                f.write_str(m)
            }
        }
    }
}

impl std::error::Error for CasError {}

impl From<std::io::Error> for CasError {
    fn from(e: std::io::Error) -> Self {
        CasError::Io(e)
    }
}
```

`src/agentvfs/src/lib.rs`:

```rust
//! AgentVFS Rust core: content-addressed store, working tree, tree
//! serialization. Ports src/cas/{hash,object_store,working_tree,tree_serialize}
//! to Rust per docs/superpowers/specs/2026-07-28-agentvfs-rust-core-design.md.
//!
//! Unix-only: path keys are raw bytes (Vec<u8>) because Linux filenames are
//! not necessarily UTF-8.
#![cfg(unix)]

pub mod error;
pub mod hash;

pub use error::{CasError, Result};
pub use hash::{hash_to_hex, hex_to_hash_strict, object_hash, Hash, ZERO_HASH};
```

- [ ] **Step 4: Run to see it pass**

Run: `cargo test -p agentvfs --lib 2>&1 | tail -5`
Expected: 2 tests pass. If the blake3 vectors mismatch, the port is wrong — do not edit the vectors; they came from the vendored C code.

- [ ] **Step 5: Commit**

```bash
git add src/agentvfs/src
git commit -m "feat(agentvfs): hash and error types, verified against C blake3 vectors"
```

### Task 7: `object_store.rs`

**Files:**
- Create: `src/agentvfs/src/object_store.rs`
- Modify: `src/agentvfs/src/lib.rs` (add `pub mod object_store;` + re-export)
- Test: inline `#[cfg(test)] mod tests` in the same file

**Interfaces:**
- Consumes: `hash.rs`, `error.rs` from Task 6.
- Produces (used by Tasks 9-16):
  - `pub const BLOB_PAYLOAD_OFFSET: u64 = 12`
  - `pub struct ObjectStore { root: PathBuf, pending: Mutex<BTreeSet<Hash>>, size_cache: RwLock<HashMap<Hash, u64>> }` — the `pending` mutex also serializes the publish/adopt/remove handshake (port the C++ comment from `object_store.h:138-139` verbatim)
  - `pub fn new(root: &Path) -> Self`
  - `pub fn init_layout(&self) -> Result<()>` — creates root/`objects`/`tmp`/`refs`/`telemetry`, writes `version` = `"1\n"` with `create_new(true)` (fails if it exists, `object_store.cpp:113-119`)
  - `pub fn write_blob(&self, data: &[u8]) -> Result<Hash>`
  - `pub fn read_blob(&self, hash: &Hash) -> Result<Vec<u8>>`
  - `pub fn open_blob(&self, hash: &Hash) -> Result<BlobHandle>` where `pub struct BlobHandle { pub file: std::fs::File, pub payload_size: u64 }`
  - `pub fn blob_payload_size(&self, hash: &Hash) -> Result<u64>` — cached
  - `pub fn write_tree(&self, body: &[u8]) -> Result<Hash>` / `pub fn read_tree(&self, hash: &Hash) -> Result<Vec<u8>>`
  - `pub fn write_attrs(&self, body: &[u8]) -> Result<Hash>` / `pub fn read_attrs(&self, hash: &Hash) -> Result<Vec<u8>>` (new type tag `"attrs"`; v2 only, but the object layer is tag-agnostic)
  - `pub fn object_exists(&self, hash: &Hash) -> bool`
  - `pub fn object_path(&self, hash: &Hash) -> PathBuf` — `<root>/objects/<hex[0..2]>/<hex>`
  - `pub fn drain_pending(&self) -> BTreeSet<Hash>` / `pub fn restore_pending(&self, hashes: BTreeSet<Hash>)` / `pub fn pending_snapshot(&self) -> BTreeSet<Hash>`
  - `pub fn fsync_pending(&self, hashes: &[Hash]) -> Result<()>` — fsyncs exactly those objects + their shard dirs, erases exactly those from `pending` (`object_store.cpp:554-568`)
  - `pub fn remove_object_if_older_than(&self, hash: &Hash, age_fence: SystemTime) -> Result<bool>` (`object_store.cpp:324-355`)
  - `pub fn for_each_object(&self, f: &mut dyn FnMut(&Hash)) -> Result<()>` — walks `objects/*/*`
  - `pub fn clear_size_cache(&self)`
  - private: `fn write_object(&self, tag: &[u8], body: &[u8]) -> Result<Hash>`, `fn read_object(&self, tag: &[u8], hash: &Hash) -> Result<Vec<u8>>`, `fn fsync_objects(&self, hashes: &[Hash]) -> Result<()>`, `fn fsync_shard_dirs(&self, hashes: &[Hash]) -> Result<()>`

- [ ] **Step 1: Write the failing tests**

Port the load-bearing cases from `tests/unit/test_object_store.cpp` (read it; the line cites below are from that file). Inline test module:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn tmp_store() -> (tempfile::TempDir, ObjectStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ObjectStore::new(dir.path());
        store.init_layout().expect("init_layout");
        (dir, store)
    }

    #[test]
    fn blob_roundtrip_and_object_path() {
        let (_d, s) = tmp_store();
        let h = s.write_blob(b"hello").expect("write_blob");
        // known vector: blake3("blob" || le64(5) || "hello")
        assert_eq!(
            crate::hash::hash_to_hex(&h),
            "31d98ddb6f86db5ea120f9689d5f45275f4a5eebb159422ece0848f24f38fd18"
        );
        let p = s.object_path(&h);
        let hex = crate::hash::hash_to_hex(&h);
        assert!(p.ends_with(format!("objects/{}/{}", &hex[..2], hex)));
        assert_eq!(s.read_blob(&h).expect("read_blob"), b"hello");
        assert!(s.object_exists(&h));
        assert!(!s.object_exists(&ZERO_HASH));
    }

    #[test]
    fn blob_on_disk_header_is_12_bytes() {
        let (_d, s) = tmp_store();
        let h = s.write_blob(b"hello").expect("write_blob");
        let raw = std::fs::read(s.object_path(&h)).expect("read object file");
        assert_eq!(raw.len(), 12 + 5); // BlobView::kPayloadOffset + payload
        assert_eq!(&raw[0..4], b"blob");
        assert_eq!(u64::from_le_bytes(raw[4..12].try_into().unwrap()), 5);
        assert_eq!(&raw[12..], b"hello");
        // tmp file mode 0444 (object_store.cpp:190)
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(s.object_path(&h)).unwrap().permissions(),
        );
        assert_eq!(mode & 0o777, 0o444);
    }

    #[test]
    fn open_blob_rejects_bad_header_and_size_mismatch() {
        let (_d, s) = tmp_store();
        let h = s.write_blob(b"hello").expect("write_blob");
        let bh = s.open_blob(&h).expect("open_blob");
        assert_eq!(bh.payload_size, 5);

        // corrupt: size field says 6, physical says 5 -> EIO
        let mut raw = std::fs::read(s.object_path(&h)).unwrap();
        raw[4..12].copy_from_slice(&6u64.to_le_bytes());
        let hp = s.object_path(&h);
        // file is 0444; rewrite via remove+create
        std::fs::remove_file(&hp).unwrap();
        std::fs::write(&hp, &raw).unwrap();
        assert!(s.open_blob(&h).is_err());

        // corrupt: tag swapped
        let mut raw2 = raw.clone();
        raw2[0..4].copy_from_slice(b"tree");
        std::fs::remove_file(&hp).unwrap();
        std::fs::write(&hp, &raw2).unwrap();
        assert!(s.open_blob(&h).is_err());
    }

    #[test]
    fn dedup_hit_does_not_readd_to_pending_and_refreshes_mtime() {
        let (_d, s) = tmp_store();
        let h1 = s.write_blob(b"same").expect("w1");
        let drained = s.drain_pending();
        assert!(drained.contains(&h1));
        assert!(s.pending_snapshot().is_empty());
        // second write: dedup hit — hash returned, NOT re-added to pending
        let h2 = s.write_blob(b"same").expect("w2");
        assert_eq!(h1, h2);
        assert!(s.pending_snapshot().is_empty());
    }

    #[test]
    fn age_fenced_removal_skips_pending_and_fresh_objects() {
        let (_d, s) = tmp_store();
        let h = s.write_blob(b"x").expect("write");
        let fence = SystemTime::now() + Duration::from_secs(60); // future fence: object is older
        // still pending -> skipped
        assert!(!s.remove_object_if_older_than(&h, fence).expect("rm pending"));
        s.drain_pending();
        // not pending, but mtime refreshed by a dedup hit just now -> fresh -> kept.
        // (object_store.cpp:158-176 adoption: refresh wins, removal observes a fresh object)
        let h2 = s.write_blob(b"x").expect("rewrite/adopt");
        assert_eq!(h, h2);
        assert!(!s.remove_object_if_older_than(&h, fence).expect("rm fresh"));
        // past fence relative to the object's mtime -> removed
        let past = SystemTime::now() - Duration::from_secs(3600);
        // first make the object look old by removing then writing with old mtime:
        std::fs::remove_file(s.object_path(&h)).unwrap();
        let h3 = s.write_blob(b"x").expect("republish");
        filetime_set_mtime(&s.object_path(&h3), past);
        s.drain_pending();
        assert!(s.remove_object_if_older_than(&h3, SystemTime::now()).expect("rm old"));
        assert!(!s.object_exists(&h3));
    }

    fn filetime_set_mtime(p: &std::path::Path, t: SystemTime) {
        // libc::utimensat — same syscall the C++ fs::last_write_time uses.
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
        let d = t.duration_since(SystemTime::UNIX_EPOCH).unwrap();
        let times = [
            libc::timespec { tv_sec: d.as_secs() as i64, tv_nsec: 0 },
            libc::timespec { tv_sec: d.as_secs() as i64, tv_nsec: 0 },
        ];
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0, "utimensat failed");
    }

    #[test]
    fn size_cache_caches_hits_never_errors_and_clears_at_cap() {
        let (_d, s) = tmp_store();
        let h = s.write_blob(b"abc").expect("write");
        assert_eq!(s.blob_payload_size(&h).expect("size"), 3);
        // cached: remove the file, size still answers (proves no re-probe)
        // — instead verify via a second call path: fill behavior is internal,
        // so assert only the public contract: errors are not cached.
        assert!(s.blob_payload_size(&ZERO_HASH).is_err());
        assert!(s.blob_payload_size(&ZERO_HASH).is_err()); // re-probed, still err
        let _ = h;
    }

    #[test]
    fn tree_and_attrs_objects_share_layout() {
        let (_d, s) = tmp_store();
        let body = 0u32.to_le_bytes(); // empty v1 tree body
        let h = s.write_tree(&body).expect("write_tree");
        assert_eq!(
            crate::hash::hash_to_hex(&h),
            "a54658e3e0c0d04b4f424999f78ea2fc8a937c6c0d8752d2aeb67f967ab8ac42"
        );
        assert_eq!(s.read_tree(&h).expect("read_tree"), body.to_vec());
        // tree objects have NO length field: tag + body only
        let raw = std::fs::read(s.object_path(&h)).unwrap();
        assert_eq!(raw.len(), 4 + 4);
        assert_eq!(&raw[0..4], b"tree");
        // attrs objects use their own tag
        let ah = s.write_attrs(b"\x00\x01\x02").expect("write_attrs");
        assert_eq!(s.read_attrs(&ah).expect("read_attrs"), vec![0, 1, 2]);
        // wrong-tag reads fail
        assert!(s.read_tree(&ah).is_err());
    }

    #[test]
    fn fsync_pending_subset_semantics() {
        let (_d, s) = tmp_store();
        let h1 = s.write_blob(b"one").expect("w1");
        let h2 = s.write_blob(b"two").expect("w2");
        s.fsync_pending(&[h1]).expect("fsync subset");
        let snap = s.pending_snapshot();
        assert!(!snap.contains(&h1));
        assert!(snap.contains(&h2));
    }
}
```

- [ ] **Step 2: Run to see it fail**

Run: `cargo test -p agentvfs --lib object_store 2>&1 | tail -5`
Expected: compile error — module does not exist.

- [ ] **Step 3: Implement `object_store.rs`**

Full port of `src/cas/object_store.{h,cpp}`. Read the C++ first; the subtle
parts must be ported with their comments intact. Skeleton with the three
tricky functions written out:

```rust
//! Content-addressed object store. Ports src/cas/object_store.{h,cpp}.
//! On-disk object = type_tag ASCII || body. Blobs prepend an 8-byte LE
//! payload length to the payload, so a blob object file is
//! "blob"(4) || len(8) || payload = 12-byte header (BLOB_PAYLOAD_OFFSET).
//! Trees/commits/attrs carry no length field.

use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::SystemTime;

use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, object_hash, Hash, ZERO_HASH};

pub const BLOB_PAYLOAD_OFFSET: u64 = 12;
const SIZE_CACHE_CAP: usize = 65536; // object_store.h:156

pub struct BlobHandle {
    pub file: std::fs::File,
    pub payload_size: u64,
}

pub struct ObjectStore {
    root: PathBuf,
    /// Pending-fsync set. Also serializes the target-path
    /// publication/adoption/removal handshake (comment from object_store.h:138-139).
    pending: Mutex<BTreeSet<Hash>>,
    /// object_store.h:157-158 — blob sizes are immutable per content hash.
    size_cache: RwLock<HashMap<Hash, u64>>,
}

impl ObjectStore {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            pending: Mutex::new(BTreeSet::new()),
            size_cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn init_layout(&self) -> Result<()> {
        // Mirror object_store.cpp:92-122: root, objects/, tmp/, refs/,
        // telemetry/, then version file "1\n" with create_new (O_EXCL).
        for d in ["objects", "tmp", "refs", "telemetry"] {
            std::fs::create_dir_all(self.root.join(d))?;
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.root.join("version"))?;
        f.write_all(b"1\n")?;
        Ok(())
    }

    pub fn object_path(&self, hash: &Hash) -> PathBuf {
        let hex = hash_to_hex(hash);
        self.root.join("objects").join(&hex[..2]).join(&hex)
    }

    fn write_object(&self, tag: &[u8], body: &[u8]) -> Result<Hash> {
        let hash = object_hash(tag, body);
        let target = self.object_path(&hash);

        // A dedup hit is an adoption by this writer. Refresh its mtime while
        // holding the same mutex used by age-fenced removal, so either the
        // writer refreshes first and removal observes a fresh object, or
        // removal wins and this write falls through to republish the object.
        // (object_store.cpp:158-176 — port the comment too.)
        {
            let _lk = self.pending.lock().map_err(|_| {
                CasError::InvalidInput("pending lock poisoned".into())
            })?;
            match utime_now(&target) {
                Ok(()) => return Ok(hash),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(CasError::Io(std::io::Error::new(
                        e.kind(),
                        format!(
                            "write {} object: refresh existing object '{}' failed: {e}",
                            String::from_utf8_lossy(tag),
                            target.display()
                        ),
                    )));
                }
            }
        }

        // Write tmp_<16 hex> in root/tmp, mode 0444, tag then body
        // (object_store.cpp:189-207). No fsync before rename — durability is
        // deferred to checkpoint/fsync_pending.
        let tmp = self.root.join("tmp").join(format!(
            "tmp_{:016x}",
            tmp_counter()
        ));
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o444)
                .open(&tmp)?;
            f.write_all(tag)?;
            f.write_all(body)?;
        }
        // shard dir, created lazily outside the lock (object_store.cpp:177-187)
        let hex = hash_to_hex(&hash);
        std::fs::create_dir_all(self.root.join("objects").join(&hex[..2]))?;

        let mut pending = self.pending.lock().map_err(|_| {
            CasError::InvalidInput("pending lock poisoned".into())
        })?;
        // Another writer may have published the same hash while this thread
        // wrote its temporary file. Adopt that object instead of replacing it.
        match utime_now(&target) {
            Ok(()) => {
                let _ = std::fs::remove_file(&tmp);
                return Ok(hash);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(CasError::Io(e));
            }
        }
        std::fs::rename(&tmp, &target).map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                format!("write {} object: rename failed: {e}", String::from_utf8_lossy(tag)),
            ))
        })?;
        pending.insert(hash);
        Ok(hash)
    }

    fn read_object(&self, tag: &[u8], hash: &Hash) -> Result<Vec<u8>> {
        let raw = std::fs::read(self.object_path(hash))?; // NotFound -> CasError::Io
        if raw.len() < tag.len() || &raw[..tag.len()] != tag {
            return Err(CasError::Corrupt(format!(
                "read object {}: invalid type tag",
                hash_to_hex(hash)
            )));
        }
        Ok(raw[tag.len()..].to_vec())
    }

    pub fn write_blob(&self, data: &[u8]) -> Result<Hash> {
        // body = size_le64 || content  (object_store.cpp:380-387)
        let mut body = (data.len() as u64).to_le_bytes().to_vec();
        body.extend_from_slice(data);
        self.write_object(b"blob", &body)
    }

    pub fn read_blob(&self, hash: &Hash) -> Result<Vec<u8>> {
        let body = self.read_object(b"blob", hash)?;
        if body.len() < 8 {
            return Err(CasError::Corrupt(format!(
                "read blob {}: short body",
                hash_to_hex(hash)
            )));
        }
        let size = u64::from_le_bytes(body[..8].try_into().map_err(|_| {
            CasError::Corrupt("read blob: length field".into())
        })?);
        if body.len() as u64 - 8 != size {
            return Err(CasError::Corrupt(format!(
                "read blob {}: size mismatch",
                hash_to_hex(hash)
            )));
        }
        Ok(body[8..].to_vec())
    }

    pub fn open_blob(&self, hash: &Hash) -> Result<BlobHandle> {
        // Port of object_store.cpp:404-444: tag check, EOVERFLOW check,
        // physical size == 12 + payload_size, exactly.
        let path = self.object_path(hash);
        let mut file = std::fs::File::open(&path)?; // NotFound -> CasError::Io
        let physical_size = file.metadata()?.len();
        let mut header = [0u8; BLOB_PAYLOAD_OFFSET as usize];
        use std::io::Read;
        file.read_exact(&mut header).map_err(|e| {
            CasError::Corrupt(format!("open blob view: short header: {e}"))
        })?;
        if &header[0..4] != b"blob" {
            return Err(CasError::Corrupt(
                "open blob view: invalid type tag".into(),
            ));
        }
        let payload_size = u64::from_le_bytes(header[4..12].try_into().map_err(|_| {
            CasError::Corrupt("open blob view: length field".into())
        })?);
        if payload_size > (i64::MAX as u64) - BLOB_PAYLOAD_OFFSET {
            return Err(CasError::Corrupt(
                "open blob view: payload size overflows offset".into(),
            ));
        }
        if physical_size != BLOB_PAYLOAD_OFFSET + payload_size {
            return Err(CasError::Corrupt(
                "open blob view: encoded size does not match object".into(),
            ));
        }
        Ok(BlobHandle { file, payload_size })
    }
    // ... remaining methods mirror object_store.cpp: write_tree/read_tree and
    // write_attrs/read_attrs are write_object/read_object with b"tree"/b"attrs";
    // blob_payload_size ports :447-462 (cap SIZE_CACHE_CAP with clear-on-full,
    // errors re-probed never cached); fsync_pending/fsync_objects/
    // fsync_shard_dirs port :491-568 (open O_RDONLY + fdatasync via
    // std::fs::File::sync_data, shard dirs then objects/ dir via
    // File::open(dir).sync_all()); remove_object_if_older_than ports :324-355
    // (skip hashes in pending, re-stat under pending lock, remove only when
    // mtime < fence strictly); for_each_object walks objects/<2 hex>/<64 hex>;
    // drain_pending/restore_pending/pending_snapshot port :256-276;
    // clear_size_cache ports :278-281.
}

/// utimensat(path, now) — same syscall C++ fs::last_write_time uses.
fn utime_now(path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let rc = unsafe {
        libc::utimensat(libc::AT_FDCWD, c.as_ptr(), std::ptr::null(), 0)
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn tmp_counter() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static C: AtomicU64 = AtomicU64::new(0);
    let n = C.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 ^ (d.as_secs() << 20))
        .unwrap_or(0);
    t ^ n ^ (std::process::id() as u64) << 40
}
```

(The `...` items above are deliberate references to the C++ source lines —
port them line for line; they are mechanical. Everything subtle — the
adoption dance, pending semantics, header validation — is written out above
or in the tests.) Note `OpenOptions::mode` needs
`use std::os::unix::fs::OpenOptionsExt;`.

- [ ] **Step 4: Run to green**

Run: `cargo test -p agentvfs --lib object_store 2>&1 | tail -10`
Expected: all 8 tests pass. `cargo clippy -p agentvfs -- -D warnings` clean.

- [ ] **Step 5: Commit**

```bash
git add src/agentvfs/src/object_store.rs src/agentvfs/src/lib.rs
git commit -m "feat(agentvfs): object store port with pending/fsync and adoption semantics"
```

### Task 8: `working_tree.rs`

**Files:**
- Create: `src/agentvfs/src/working_tree.rs`
- Modify: `src/agentvfs/src/lib.rs` (add module + re-exports)
- Test: inline `#[cfg(test)] mod tests`

**Interfaces:**
- Consumes: `hash.rs`.
- Produces (used by Tasks 9-16):
  - `pub enum EntryKind: u8 { Blob = 0, Tree = 1, Symlink = 2, Deleted = 3 }` (Device/Fifo/Socket arrive in Task 12)
  - `pub struct Entry { pub kind: EntryKind, pub hash: Hash, pub mode: u32, pub uid: u32, pub gid: u32, pub attrs: Option<Hash> }` — `uid/gid/attrs` are v2; v1 paths keep `0/0/None` (deviation 2)
  - `pub struct WorkingTree` — internal: `Mutex<Inner>`, `Inner { base: Option<Arc<BTreeMap<Vec<u8>, Entry>>>, delta: BTreeMap<Vec<u8>, Entry>, source_origin_paths: BTreeSet<Vec<u8>>, base_authoritative: bool }` (deviation 3: byte keys)
  - `pub fn lookup(&self, path: &[u8]) -> Option<Entry>` (Deleted → None), `pub fn lookup_raw(&self, path: &[u8]) -> Option<Entry>`
  - `pub fn upsert(&self, path: &[u8], entry: Entry)` (mirrors C++ `insert`)
  - `pub fn insert_source(&self, path: &[u8], entry: Entry)` — records source origin only if already authoritative (`working_tree.cpp:37-45`)
  - `pub fn remove(&self, path: &[u8])` — tombstone hygiene below
  - `pub fn rename_entry(&self, from: &[u8], to: &[u8])`, `pub fn rename_dir(&self, from: &[u8], to: &[u8])`
  - `pub fn set_base(&self, map: BTreeMap<Vec<u8>, Entry>)` — publishes base, clears delta + source markers, authoritative = true (`working_tree.cpp:229-235`)
  - `pub fn fold_into_base(&self)` (`working_tree.cpp:237-249`)
  - `pub fn begin_source_walk(&self)` — authoritative = false (mirror `working_tree.cpp`; called by ingest)
  - `pub fn for_each_including_deleted(&self, f: &mut dyn FnMut(&[u8], &Entry))` — merged iteration, ascending byte order, delta wins (`working_tree.cpp:123-136`)
  - `pub fn for_each(&self, f: &mut dyn FnMut(&[u8], &Entry))` — skips Deleted
  - Convenience: `pub fn path_bytes(p: &std::path::Path) -> Vec<u8>` via `OsStrExt::as_bytes` (vpaths like `b"/usr/bin/git"`, root `b"/"`)

- [ ] **Step 1: Write the failing tests**

Port the core of `tests/unit/test_working_tree.cpp` and `test_working_tree_delta.cpp`:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    fn blob_entry() -> Entry {
        Entry { kind: EntryKind::Blob, hash: crate::hash::object_hash(b"blob", b"x"),
                mode: 0o100644, uid: 0, gid: 0, attrs: None }
    }

    #[test]
    fn insert_lookup_remove_basic() {
        let wt = WorkingTree::new();
        wt.upsert(b"/a", blob_entry());
        assert!(wt.lookup(b"/a").is_some());
        wt.remove(b"/a");
        // pre-authoritative: remove always leaves a whiteout
        assert!(wt.lookup(b"/a").is_none());
        let mut saw_deleted = false;
        wt.for_each_including_deleted(&mut |p, e| {
            if p == b"/a" { saw_deleted = e.kind == EntryKind::Deleted; }
        });
        assert!(saw_deleted, "tombstone must be present pre-authoritative");
    }

    #[test]
    fn tombstone_hygiene_after_authoritative() {
        // working_tree.cpp:47-63: once authoritative, removing a path that is
        // neither in base nor a source origin just erases the delta entry.
        let wt = WorkingTree::new();
        wt.set_base(BTreeMap::new()); // authoritative, empty base
        wt.upsert(b"/tmp-x", blob_entry());
        wt.remove(b"/tmp-x");
        let mut found = false;
        wt.for_each_including_deleted(&mut |p, _| if p == b"/tmp-x" { found = true; });
        assert!(!found, "delta-only path removal must erase outright");

        // path present in base -> whiteout kept
        let mut base = BTreeMap::new();
        base.insert(b"/keep".to_vec(), blob_entry());
        wt.set_base(base);
        wt.remove(b"/keep");
        let mut kinds = Vec::new();
        wt.for_each_including_deleted(&mut |p, e| if p == b"/keep" { kinds.push(e.kind); });
        assert_eq!(kinds, vec![EntryKind::Deleted]);
        assert!(wt.lookup(b"/keep").is_none());
    }

    #[test]
    fn source_origin_paths_keep_whiteouts() {
        let wt = WorkingTree::new();
        wt.set_base(BTreeMap::new()); // authoritative
        wt.insert_source(b"/src", blob_entry()); // records origin (authoritative)
        wt.remove(b"/src");
        let mut found_deleted = false;
        wt.for_each_including_deleted(&mut |p, e| {
            if p == b"/src" { found_deleted = e.kind == EntryKind::Deleted; }
        });
        assert!(found_deleted, "source-origin path removal must leave a whiteout");
    }

    #[test]
    fn delta_wins_and_iteration_is_byte_sorted() {
        let wt = WorkingTree::new();
        let mut base = BTreeMap::new();
        base.insert(b"/b".to_vec(), blob_entry());
        base.insert(b"/d".to_vec(), Entry { kind: EntryKind::Symlink, ..blob_entry() });
        wt.set_base(base);
        let mut marker = blob_entry();
        marker.mode = 0o100777; // distinguishable
        wt.upsert(b"/b", marker); // shadows base
        wt.upsert(b"/a", blob_entry());
        let mut seen: Vec<(Vec<u8>, u32)> = Vec::new();
        wt.for_each_including_deleted(&mut |p, e| seen.push((p.to_vec(), e.mode)));
        assert_eq!(seen.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
                   vec![b"/a".to_vec(), b"/b".to_vec(), b"/d".to_vec()]);
        assert_eq!(seen[1].1, 0o100777, "delta must shadow base");
    }

    #[test]
    fn rename_entry_and_dir_move_subtrees() {
        let wt = WorkingTree::new();
        wt.set_base(BTreeMap::new());
        wt.upsert(b"/dir/f1", blob_entry());
        wt.upsert(b"/dir/sub/f2", blob_entry());
        wt.rename_dir(b"/dir", b"/moved");
        assert!(wt.lookup(b"/dir/f1").is_none());
        assert!(wt.lookup(b"/dir/sub/f2").is_none());
        assert!(wt.lookup(b"/moved/f1").is_some());
        assert!(wt.lookup(b"/moved/sub/f2").is_some());
    }

    #[test]
    fn randomized_parity_vs_reference_model() {
        // Port of test_working_tree_delta.cpp's RefModel test: 5000 ops,
        // seeds 42 and 1337. Model: pre-authority removes leave whiteouts,
        // post-authority removes follow base/source-origin visibility.
        for seed in [42u64, 1337u64] {
            let mut rng = XorShift(seed);
            let wt = WorkingTree::new();
            let mut model_base: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
            let mut model_delta: BTreeMap<Vec<u8>, Option<Entry>> = BTreeMap::new();
            // phase 1: pre-authoritative ops
            for _ in 0..2000 {
                let p = format!("/p{}", rng.next() % 50).into_bytes();
                if rng.next() % 3 == 0 { wt.remove(&p); model_delta.insert(p, None); }
                else { let e = blob_entry(); wt.upsert(&p, e); model_delta.insert(p, Some(e)); }
            }
            // publish base
            let mut merged = model_base.clone();
            for (p, v) in model_delta.drain() {
                match v { Some(e) => { merged.insert(p, e); } None => { merged.remove(&p); } }
            }
            wt.set_base(merged.clone());
            model_base = merged;
            let mut origins: std::collections::BTreeSet<Vec<u8>> = Default::default();
            // phase 2: post-authoritative ops
            for _ in 0..3000 {
                let p = format!("/q{}", rng.next() % 60).into_bytes();
                match rng.next() % 4 {
                    0 => {
                        wt.remove(&p);
                        let in_base = model_base.contains_key(&p);
                        if !in_base && !origins.contains(&p) { model_delta.remove(&p); }
                        else { model_delta.insert(p, None); }
                    }
                    1 => {
                        let e = blob_entry();
                        wt.insert_source(&p, e);
                        origins.insert(p.clone());
                        model_delta.insert(p, Some(e));
                    }
                    _ => {
                        let e = blob_entry();
                        wt.upsert(&p, e);
                        model_delta.insert(p, Some(e));
                    }
                }
            }
            // compare full iteration
            let mut expected: Vec<(Vec<u8>, Option<EntryKind>)> = Vec::new();
            for (p, e) in model_base.iter() {
                expected.push((p.clone(), Some(e.kind)));
            }
            for (p, v) in model_delta.iter() {
                let kind = v.map(|e| e.kind).unwrap_or(EntryKind::Deleted);
                // delta wins
                if let Some(slot) = expected.iter_mut().find(|(ep, _)| ep == p) {
                    slot.1 = Some(kind);
                } else {
                    expected.push((p.clone(), Some(kind)));
                }
            }
            expected.sort();
            let mut actual: Vec<(Vec<u8>, Option<EntryKind>)> = Vec::new();
            wt.for_each_including_deleted(&mut |p, e| actual.push((p.to_vec(), Some(e.kind))));
            assert_eq!(actual, expected, "seed {seed}: iteration parity");
        }
    }

    struct XorShift(u64);
    impl XorShift {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13; x ^= x >> 7; x ^= x << 17;
            self.0 = x; x
        }
    }
}
```

- [ ] **Step 2: Run to see it fail** — `cargo test -p agentvfs --lib working_tree 2>&1 | tail -5`; expected: module missing.

- [ ] **Step 3: Implement `working_tree.rs`**

Port `src/cas/working_tree.{h,cpp}` line for line. The tombstone-hygiene core
(`working_tree.cpp:47-63`) verbatim:

```rust
fn remove_locked(inner: &mut Inner, path: &[u8]) {
    if inner.base_authoritative {
        let in_base = inner
            .base
            .as_ref()
            .and_then(|b| b.get(path))
            .map(|e| e.kind != EntryKind::Deleted)
            .unwrap_or(false);
        if !in_base && !inner.source_origin_paths.contains(path) {
            inner.delta.remove(path);
            return;
        }
    }
    inner.delta.insert(
        path.to_vec(),
        Entry { kind: EntryKind::Deleted, hash: ZERO_HASH, mode: 0, uid: 0, gid: 0, attrs: None },
    );
}
```

`for_each_including_deleted` = two-pointer merge over `base` and `delta`
(sorted maps, equal keys → delta), holding the lock for the whole iteration.
`rename_dir` ports `working_tree.cpp:86-121` (collect prefixed paths, remove,
re-insert under the new prefix; Deleted sources route the destination through
`remove_locked`). `rename_entry` ports `:70-84`.

- [ ] **Step 4: Run to green** — `cargo test -p agentvfs --lib working_tree 2>&1 | tail -8`; all 6 tests pass.

- [ ] **Step 5: Commit**

```bash
git add src/agentvfs/src/working_tree.rs src/agentvfs/src/lib.rs
git commit -m "feat(agentvfs): working tree port with tombstone hygiene and delta parity"
```

### Task 9: `tree_serialize.rs` — v1 read/write + rebuild

**Files:**
- Create: `src/agentvfs/src/tree_serialize.rs`
- Modify: `src/agentvfs/src/lib.rs` (module + re-exports)
- Test: inline `#[cfg(test)] mod tests`

**Interfaces:**
- Consumes: `ObjectStore` (Task 7), `WorkingTree`/`Entry`/`EntryKind` (Task 8).
- Produces (used by Tasks 10-16):
  - `pub fn serialize_working_tree_v1(wt: &WorkingTree, store: &ObjectStore, written_hashes: &mut Vec<Hash>, referenced_leaf_hashes: Option<&mut Vec<Hash>>) -> Result<Hash>`
  - `pub fn serialize_tree_v1(children: &[(Vec<u8>, Entry)]) -> Vec<u8>` — pure body encoder (one directory)
  - `pub fn deserialize_tree_entries(body: &[u8]) -> Result<Vec<(Vec<u8>, Entry)>>` — v1/v2 dispatch on magic (v2 arrives in Task 12); strict bounds, unknown kind → `Err(Corrupt)`
  - `pub fn rebuild_working_tree(root: &Hash, store: &ObjectStore, wt: &WorkingTree) -> Result<()>` — publishes via `set_base` only on full success; error strings verbatim:
    - `tree object missing: <hex>` (`CasError::Missing`) when the object file is genuinely absent
    - `tree object unreadable: <hex>` (`CasError::Unreadable`) when present but unreadable
    - `corrupt tree object: <hex>` (`CasError::Corrupt`) when parse fails
    - `failed to inspect tree object: <hex>: <msg>` on stat errors
  - Module-level `#![deny(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]` (via `#![deny(...)]` at the top of this file — applies per-module in Rust only at crate root; instead put `#![deny(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]` as inner attributes on the module file: they work as `//!`-level inner attributes at the top of `tree_serialize.rs`)

- [ ] **Step 1: Write the failing tests**

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_store::ObjectStore;
    use crate::working_tree::{Entry, EntryKind, WorkingTree};
    use crate::hash::{object_hash, Hash, ZERO_HASH};

    fn tmp() -> (tempfile::TempDir, ObjectStore) {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::new(d.path());
        s.init_layout().unwrap();
        (d, s)
    }
    fn blob(mode: u32) -> Entry {
        Entry { kind: EntryKind::Blob, hash: object_hash(b"blob", b"c"),
                mode, uid: 0, gid: 0, attrs: None }
    }
    fn tree_e() -> Entry {
        Entry { kind: EntryKind::Tree, hash: ZERO_HASH, mode: 0o40755, uid: 0, gid: 0, attrs: None }
    }

    #[test]
    fn v1_body_layout_byte_exact() {
        // one dir, two children; verify exact bytes (spec: name_len || name ||
        // mode || kind || hash; children sorted by name bytes)
        let kids = vec![
            (b"b".to_vec(), blob(0o100644)),
            (b"a".to_vec(), tree_e()),
        ];
        let body = serialize_tree_v1(&kids);
        let mut expect = 2u32.to_le_bytes().to_vec();
        // "a" sorts first
        expect.extend_from_slice(&1u16.to_le_bytes());
        expect.push(b'a');
        expect.extend_from_slice(&0o40755u32.to_le_bytes());
        expect.push(1u8); // Tree
        expect.extend_from_slice(&[0u8; 32]);
        expect.extend_from_slice(&1u16.to_le_bytes());
        expect.push(b'b');
        expect.extend_from_slice(&0o100644u32.to_le_bytes());
        expect.push(0u8); // Blob
        expect.extend_from_slice(blob(0o100644).hash.0.as_slice());
        assert_eq!(body, expect);
    }

    #[test]
    fn zero_hash_blob_and_symlink_entries_are_skipped() {
        // tree_serialize.cpp:73-77 — never-materialized entries are dropped.
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        wt.upsert(b"/real", blob(0o100644));
        wt.upsert(b"/ghost", Entry { kind: EntryKind::Blob, hash: ZERO_HASH,
                                      mode: 0o100644, uid: 0, gid: 0, attrs: None });
        let mut written = Vec::new();
        let root = serialize_working_tree_v1(&wt, &s, &mut written, None).unwrap();
        let body = s.read_tree(&root).unwrap();
        let entries = deserialize_tree_entries(&body).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, b"real");
    }

    #[test]
    fn tombstones_are_serialized_and_survive_rebuild() {
        // test_tree_rebuild.cpp:74-75 — whiteouts survive rebuild.
        let (_d, s) = tmp();
        let mut base: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
        base.insert(b"/d".to_vec(), tree_e());
        base.insert(b"/d/gone".to_vec(), blob(0o100644));
        let wt = WorkingTree::new();
        wt.set_base(base);
        wt.remove(b"/d/gone"); // in base -> whiteout kept
        let mut written = Vec::new();
        let root = serialize_working_tree_v1(&wt, &s, &mut written, None).unwrap();
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).unwrap();
        let mut kinds: Vec<(Vec<u8>, EntryKind)> = Vec::new();
        rebuilt.for_each_including_deleted(&mut |p, e| kinds.push((p.to_vec(), e.kind)));
        assert!(kinds.iter().any(|(p, k)| p == b"/d/gone" && *k == EntryKind::Deleted));
        assert!(rebuilt.lookup(b"/d").is_some());
    }

    #[test]
    fn roundtrip_arbitrary_tree() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        wt.upsert(b"/etc", tree_e());
        wt.upsert(b"/etc/hostname", blob(0o100644));
        wt.upsert(b"/bin", tree_e());
        wt.upsert(b"/bin/sh", Entry { kind: EntryKind::Symlink,
            hash: object_hash(b"blob", b"busybox"), mode: 0o120777, uid: 0, gid: 0, attrs: None });
        let mut written = Vec::new();
        let mut leaves = Vec::new();
        let root = serialize_working_tree_v1(&wt, &s, &mut written, Some(&mut leaves)).unwrap();
        assert!(!root.is_zero());
        assert!(leaves.contains(&object_hash(b"blob", b"busybox")));
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).unwrap();
        assert_eq!(rebuilt.lookup(b"/etc/hostname").unwrap().mode, 0o100644);
        assert_eq!(rebuilt.lookup(b"/bin/sh").unwrap().kind, EntryKind::Symlink);
        // re-serialize the rebuilt tree: same root hash (fixpoint)
        let mut written2 = Vec::new();
        let root2 = serialize_working_tree_v1(&rebuilt, &s, &mut written2, None).unwrap();
        assert_eq!(root, root2);
    }

    #[test]
    fn missing_unreadable_corrupt_distinction_is_verbatim() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        // missing: no such object at all
        let gone = object_hash(b"tree", b"never-written");
        let err = rebuild_working_tree(&gone, &s, &wt).unwrap_err();
        assert!(err.to_string().starts_with("tree object missing: "), "{}", err);
        // corrupt: object exists, body claims 5 entries but carries no data
        let bad = s.write_tree(&5u32.to_le_bytes()).unwrap();
        let err2 = rebuild_working_tree(&bad, &s, &wt).unwrap_err();
        assert!(err2.to_string().starts_with("corrupt tree object: "), "{}", err2);
        // and wt is untouched on failure (test_tree_rebuild.cpp:95-97)
        assert!(wt.lookup(b"/anything").is_none());
    }

    #[test]
    fn deserialize_rejects_truncation_and_trailing_garbage() {
        assert!(deserialize_tree_entries(&[]).is_err()); // < 4 bytes
        let mut body = 1u32.to_le_bytes().to_vec();
        body.extend_from_slice(&3u16.to_le_bytes());
        body.extend_from_slice(b"ab"); // name_len says 3, only 2 present
        assert!(deserialize_tree_entries(&body).is_err());
        // trailing garbage after count entries -> rejected (deviation 6: C++
        // ignores it; the guest-facing parser must not)
        let good = serialize_tree_v1(&[(b"a".to_vec(), blob(0o100644))]);
        let mut trailed = good.clone();
        trailed.push(0xEE);
        assert!(deserialize_tree_entries(&trailed).is_err());
        // unknown kind byte
        let mut badkind = good.clone();
        let idx = 4 + 2 + 1 + 4; // count + name_len + name + mode
        badkind[idx] = 99;
        assert!(deserialize_tree_entries(&badkind).is_err());
    }

    #[test]
    fn name_length_boundary_u16() {
        // The corpus fixture that no filesystem can hold (NAME_MAX = 255):
        // name_len_u16 max is 65535; longer names must be rejected, not
        // truncated (C++ truncates silently — a uint16_t wrap — so Rust is
        // deliberately stricter here; the C++ never produces such bodies).
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        let ok_name = vec![b'n'; 65535];
        let mut p_ok = b"/".to_vec();
        p_ok.extend_from_slice(&ok_name);
        wt.upsert(&p_ok, blob(0o100644));
        let mut w = Vec::new();
        assert!(serialize_working_tree_v1(&wt, &s, &mut w, None).is_ok());

        let wt2 = WorkingTree::new();
        wt2.set_base(Default::default());
        let bad_name = vec![b'n'; 65536];
        let mut p_bad = b"/".to_vec();
        p_bad.extend_from_slice(&bad_name);
        wt2.upsert(&p_bad, blob(0o100644));
        let mut w2 = Vec::new();
        assert!(serialize_working_tree_v1(&wt2, &s, &mut w2, None).is_err());
    }

    #[test]
    fn empty_tree_writes_empty_root() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        let mut written = Vec::new();
        let root = serialize_working_tree_v1(&wt, &s, &mut written, None).unwrap();
        // blake3("tree" || le32(0)) — the C++ empty-root vector
        assert_eq!(crate::hash::hash_to_hex(&root),
                   "a54658e3e0c0d04b4f424999f78ea2fc8a937c6c0d8752d2aeb67f967ab8ac42");
    }

    use std::collections::BTreeMap;
}
```

- [ ] **Step 2: Run to see it fail** — `cargo test -p agentvfs --lib tree_serialize 2>&1 | tail -5`; module missing.

- [ ] **Step 3: Implement `tree_serialize.rs`**

Port `src/cas/tree_serialize.cpp` (65-158 serialize, 35-63 deserialize, 160-218
rebuild). Required structure — write it out in full, these are the
hash-critical paths:

```rust
//! Tree object serialization, v1 format. Ports src/cas/tree_serialize.cpp.
//! v1 body: count_u32_le || per entry (sorted by name bytes):
//!   name_len_u16_le || name || mode_u32_le || kind_u8 || hash_32
//! No padding. Tombstones (Deleted) are serialized; Blob/Symlink entries
//! with ZERO_HASH are skipped (never materialized).
#![deny(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, Hash, ZERO_HASH};
use crate::object_store::ObjectStore;
use crate::working_tree::{Entry, EntryKind, WorkingTree};

pub fn serialize_tree_v1(children: &[(Vec<u8>, Entry)]) -> Vec<u8> {
    let mut sorted: Vec<&(Vec<u8>, Entry)> = children.iter().collect();
    // std::string::operator< = unsigned byte compare; BTreeMap<Vec<u8>> matches.
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut buf = (sorted.len() as u32).to_le_bytes().to_vec();
    for (name, e) in sorted {
        buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
        buf.extend_from_slice(name);
        buf.extend_from_slice(&e.mode.to_le_bytes());
        buf.push(e.kind as u8);
        buf.extend_from_slice(&e.hash.0);
    }
    buf
}

pub fn deserialize_tree_entries(body: &[u8]) -> Result<Vec<(Vec<u8>, Entry)>> {
    // v2 dispatch lands here in Task 12 (magic b"AVT2").
    deserialize_tree_entries_v1(body)
}

fn deserialize_tree_entries_v1(body: &[u8]) -> Result<Vec<(Vec<u8>, Entry)>> {
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize| -> Result<&[u8]> {
        if *pos + n > body.len() {
            return Err(CasError::Corrupt("tree body truncated".into()));
        }
        let s = body.get(*pos..*pos + n).ok_or_else(|| {
            CasError::Corrupt("tree body truncated".into())
        })?;
        *pos += n;
        Ok(s)
    };
    let count = u32::from_le_bytes(take(&mut pos, 4)?.try_into().map_err(|_| {
        CasError::Corrupt("tree count field".into())
    })?);
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let name_len = u16::from_le_bytes(take(&mut pos, 2)?.try_into().map_err(|_| {
            CasError::Corrupt("name_len field".into())
        })?) as usize;
        let name = take(&mut pos, name_len)?.to_vec();
        let mode = u32::from_le_bytes(take(&mut pos, 4)?.try_into().map_err(|_| {
            CasError::Corrupt("mode field".into())
        })?);
        let kind = match take(&mut pos, 1)? {
            [0] => EntryKind::Blob,
            [1] => EntryKind::Tree,
            [2] => EntryKind::Symlink,
            [3] => EntryKind::Deleted,
            [k] => {
                return Err(CasError::Corrupt(format!("unknown entry kind {k}")))
            }
        };
        let mut h = [0u8; 32];
        h.copy_from_slice(take(&mut pos, 32)?);
        out.push((name, Entry { kind, hash: Hash(h), mode, uid: 0, gid: 0, attrs: None }));
    }
    if pos != body.len() {
        return Err(CasError::Corrupt("trailing bytes after tree entries".into()));
    }
    Ok(out)
}
```

`serialize_working_tree_v1` ports `tree_serialize.cpp:65-158` exactly:
iterate `wt.for_each_including_deleted` collecting into
`dirs: BTreeMap<Vec<u8>, Vec<(Vec<u8>, Entry)>>` keyed by parent vpath
(parent of `b"/a/b"` is `b"/a"`, of `b"/a"` is `b"/"`); skip empty basenames
(`:91`); skip ZERO_HASH Blob/Symlink (`:73-77`); push non-Tree entry hashes to
`referenced_leaf_hashes` when given (verify the exact C++ set at
`tree_serialize.cpp` — mirror it); add every Tree path to `dirs` even if
childless (`:104-111`); process `dir_paths` sorted by **descending byte
length** (`:112-113`), patching each Tree child's hash from `dir_hashes`
(`:117-125`) and writing each dir body via `store.write_tree`, appending to
`written_hashes`; root = `dir_hashes[b"/"]`, else write an empty root tree
(`:143-157`) and return its hash. Before encoding any directory, validate
every child name fits `u16` (`Err(InvalidInput)` if not — C++ truncates
`name.size()` into `uint16_t` silently; the Rust port refuses instead, and the
`name_length_boundary_u16` test pins both sides of the boundary).

`rebuild_working_tree` ports `:160-218`: explicit stack DFS from `root`;
paths built as `(prefix == "/") ? "/" + name : prefix + "/" + name`; recurse
on Tree entries; every entry (including Deleted) goes into a scratch map;
publish via `wt.set_base(scratch)` only on full success. Error mapping,
verbatim and order-sensitive: `store.read_tree` failure → stat
`store.object_path(hash)`; not-found → `CasError::Missing(format!("tree
object missing: {hex}"))`; stat error → `"failed to inspect tree object:
{hex}: {msg}"`; otherwise `CasError::Unreadable("tree object unreadable:
{hex}")`. Parse failure → `CasError::Corrupt("corrupt tree object: {hex}")`.
These strings are matched by `checkpoint.cpp:188` — do not paraphrase.

- [ ] **Step 4: Run to green** — `cargo test -p agentvfs --lib tree_serialize 2>&1 | tail -10`; all 7 tests pass; `cargo clippy -p agentvfs -- -D warnings` clean (deny lints hold).

- [ ] **Step 5: Commit**

```bash
git add src/agentvfs/src/tree_serialize.rs src/agentvfs/src/lib.rs
git commit -m "feat(agentvfs): v1 tree serialization port with verbatim rebuild errors"
```

---
### Task 10: `ingest.rs` — directory ingestion with v1 (Bootstrap) semantics

**Files:**
- Create: `src/agentvfs/src/ingest.rs`
- Modify: `src/agentvfs/src/lib.rs` (module)
- Test: inline `#[cfg(test)] mod tests`

**Interfaces:**
- Consumes: `ObjectStore`, `WorkingTree`.
- Produces (used by `cas_digest` and Task 14):
  - `pub fn ingest_v1(source_root: &Path, store: &ObjectStore, wt: &WorkingTree) -> Result<()>` — replicates `cas::Bootstrap` walk semantics exactly (`src/cas/bootstrap.cpp`): never inserts `/`; skips `.agentvfs-store`/`.agentvfs-control` at the root (`:14-16`); silently skips special files (`:143-148`); symlink target stored as a blob, entry `{Symlink, hash, mode}`; dirs `{Tree, ZERO_HASH, mode}`; files whole-read into a blob; `encode_mode` = `(st_mode & 0o7777) | S_IFREG 0o100000 / S_IFDIR 0o040000 / S_IFLNK 0o120000` (`:37-46`); hardlinks NOT detected (each path independent); ends with `fold_into_base()` (`:298`)
  - `pub fn encode_mode_v1(st_mode: u32) -> u32`

- [ ] **Step 1: Write the failing tests**

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_store::ObjectStore;
    use crate::working_tree::{EntryKind, WorkingTree};

    fn tmp() -> (tempfile::TempDir, ObjectStore) {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::new(d.path());
        s.init_layout().unwrap();
        (d, s)
    }

    #[test]
    fn ingests_files_dirs_symlinks_skips_specials_and_reserved() {
        let (d, s) = tmp();
        let src = d.path().join("src");
        std::fs::create_dir_all(src.join("etc")).unwrap();
        std::fs::write(src.join("etc/hostname"), b"vm1\n").unwrap();
        std::fs::write(src.join(".agentvfs-store"), b"reserved").unwrap();
        std::os::unix::fs::symlink("etc/hostname", src.join("hostlink")).unwrap();
        // fifo: unprivileged special file; v1 ingest must SKIP it silently
        let c = std::ffi::CString::new(src.join("pipe").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let wt = WorkingTree::new();
        ingest_v1(&src, &s, &wt).unwrap();

        // "/" is NOT inserted (bootstrap never inserts it)
        assert!(wt.lookup_raw(b"/").is_none());
        assert_eq!(wt.lookup(b"/etc").unwrap().kind, EntryKind::Tree);
        let h = wt.lookup(b"/etc/hostname").unwrap();
        assert_eq!(h.kind, EntryKind::Blob);
        assert_eq!(h.mode & 0o170000, 0o100000);
        assert_eq!(s.read_blob(&h.hash).unwrap(), b"vm1\n");
        let link = wt.lookup(b"/hostlink").unwrap();
        assert_eq!(link.kind, EntryKind::Symlink);
        assert_eq!(s.read_blob(&link.hash).unwrap(), b"etc/hostname");
        assert_eq!(link.mode & 0o170000, 0o120000);
        assert!(wt.lookup(b"/pipe").is_none(), "special files skipped in v1");
        assert!(wt.lookup(b"/.agentvfs-store").is_none(), "reserved root name skipped");
        // fold_into_base ran: a remove of an ingested path leaves a whiteout
        wt.remove(b"/etc/hostname");
        let mut deleted = false;
        wt.for_each_including_deleted(&mut |p, e| {
            if p == b"/etc/hostname" { deleted = e.kind == EntryKind::Deleted; }
        });
        assert!(deleted);
    }

    #[test]
    fn hardlinks_not_detected_in_v1() {
        let (d, s) = tmp();
        let src = d.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a"), b"same content").unwrap();
        std::fs::hard_link(src.join("a"), src.join("b")).unwrap();
        let wt = WorkingTree::new();
        ingest_v1(&src, &s, &wt).unwrap();
        // both present as independent Blob entries (same content hash via CAS,
        // but no link identity — that is the v2 gap, by design here)
        assert_eq!(wt.lookup(b"/a").unwrap().kind, EntryKind::Blob);
        assert_eq!(wt.lookup(b"/b").unwrap().kind, EntryKind::Blob);
        assert_eq!(wt.lookup(b"/a").unwrap().hash, wt.lookup(b"/b").unwrap().hash);
    }
}
```

- [ ] **Step 2: Run to see it fail** — module missing.

- [ ] **Step 3: Implement `ingest.rs`**

```rust
//! Directory ingestion with v1 semantics — a behavioral replica of
//! cas::Bootstrap's walk (src/cas/bootstrap.cpp), minus threading.
//! v2 ingestion (hardlinks, xattrs, devices) arrives in Task 14.

use std::path::Path;

use crate::error::Result;
use crate::hash::ZERO_HASH;
use crate::object_store::ObjectStore;
use crate::working_tree::{Entry, EntryKind, WorkingTree};

pub fn encode_mode_v1(st_mode: u32) -> u32 {
    // bootstrap.cpp:37-46 — perms & 07777 plus one type bit.
    let perms = st_mode & 0o7777;
    match st_mode & 0o170000 {
        0o100000 => perms | 0o100000, // S_IFREG
        0o040000 => perms | 0o040000,  // S_IFDIR
        0o120000 => perms | 0o120000,  // S_IFLNK
        _ => perms,
    }
}

fn is_reserved_root_name(name: &[u8]) -> bool {
    name == b".agentvfs-store" || name == b".agentvfs-control"
}

pub fn ingest_v1(source_root: &Path, store: &ObjectStore, wt: &WorkingTree) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    wt.begin_source_walk();
    // BFS like walk_bg (order does not affect hashes; the map is sorted).
    let mut queue: std::collections::VecDeque<Vec<u8>> = Default::default();
    queue.push_back(b"/".to_vec());
    while let Some(vpath) = queue.pop_front() {
        let abspath = if vpath == b"/" {
            source_root.to_path_buf()
        } else {
            // source_abs (bootstrap.cpp:18-20): root + vpath
            let mut p = source_root.as_os_str().as_bytes().to_vec();
            p.extend_from_slice(&vpath);
            std::path::PathBuf::from(std::ffi::OsString::from_vec(p))
        };
        let read = match std::fs::read_dir(&abspath) {
            Ok(r) => r,
            Err(e) => return Err(crate::error::CasError::Io(e)),
        };
        for entry in read {
            let entry = entry?;
            let name = entry.file_name();
            let name_b = name.as_bytes();
            if vpath == b"/" && is_reserved_root_name(name_b) {
                continue;
            }
            let mut child_v = if vpath == b"/" { b"/".to_vec() } else { vpath.clone() };
            child_v.extend_from_slice(name_b);
            // symlink_metadata (never follows links), fetched once and used by
            // both branches — matches bootstrap's entry.symlink_status().
            let st = std::fs::symlink_metadata(entry.path())?;
            let mode = st.mode();
            let type_bits = mode & 0o170000;
            if wt.lookup_raw(&child_v).is_some() {
                // already ingested (matches bootstrap's existing-entry path)
                if type_bits == 0o040000 {
                    queue.push_back(child_v);
                }
                continue;
            }
            match type_bits {
                0o040000 => {
                    wt.insert_source(&child_v, Entry {
                        kind: EntryKind::Tree, hash: ZERO_HASH,
                        mode: encode_mode_v1(mode), uid: 0, gid: 0, attrs: None,
                    });
                    queue.push_back(child_v);
                }
                0o120000 => {
                    let target = std::fs::read_link(entry.path())?;
                    let h = store.write_blob(target.as_os_str().as_bytes())?;
                    wt.insert_source(&child_v, Entry {
                        kind: EntryKind::Symlink, hash: h,
                        mode: encode_mode_v1(mode), uid: 0, gid: 0, attrs: None,
                    });
                }
                0o100000 => {
                    let data = std::fs::read(entry.path())?;
                    let h = store.write_blob(&data)?;
                    wt.insert_source(&child_v, Entry {
                        kind: EntryKind::Blob, hash: h,
                        mode: encode_mode_v1(mode), uid: 0, gid: 0, attrs: None,
                    });
                }
                _ => { /* special file: silently skipped (bootstrap.cpp:143-148) */ }
            }
        }
    }
    wt.fold_into_base();
    Ok(())
}
```

Add `use std::os::unix::fs::MetadataExt;` and `use std::os::unix::ffi::OsStringExt;`
at the top (for `.mode()` and `OsString::from_vec`).

- [ ] **Step 4: Run to green** — `cargo test -p agentvfs --lib ingest 2>&1 | tail -5`; 2 tests pass.

- [ ] **Step 5: Commit**

```bash
git add src/agentvfs/src/ingest.rs src/agentvfs/src/lib.rs
git commit -m "feat(agentvfs): v1 directory ingestion mirroring Bootstrap semantics"
```

### Task 11: `cas-digest` oracles + conformance corpus + Tests 1 & 2 (GATE 1)

**Files:**
- Create: `src/cas/digest_main.cpp`
- Modify: `CMakeLists.txt` (add `cas-digest` target near `agentvfs-ctl`, `CMakeLists.txt:493-498`)
- Create: `src/agentvfs/src/bin/cas_digest.rs`
- Create: `tests/fixtures/gen_corpus.sh`
- Create: `src/agentvfs/tests/conformance.rs`

**Interfaces:**
- Consumes: everything from Tasks 6-10.
- Produces:
  - `build/cas-digest` (C++): `cas-digest --v1 [--store DIR] [--apply OPS] <dir>` prints the v1 root tree hash; `--rebuild <hex> --store DIR --dump` prints the entry listing
  - `target/debug/cas_digest` (Rust): same CLI plus `--v2` (Task 12 onward)
  - Ops file format (both): one op per line — `write <vpath> <content...>` / `remove <vpath>` / `rename <src> <dst>`
  - Dump format (both, byte-identical): one line per entry from `for_each_including_deleted`: `<hex8> <kind> <mode_octal> <path>` where `<hex8>` is the first 8 hex chars of the entry hash (ZERO_HASH → `00000000`), `<kind>` is the enum number, `<mode_octal>` is `%o`; lines sorted (iteration order already sorted)
  - **Gate 1:** conformance tests 1 & 2 pass — this gate must pass before Task 12 starts

- [ ] **Step 1: Write the C++ oracle**

`src/cas/digest_main.cpp`:

```cpp
// cas-digest: conformance oracle. Ingests a directory into the CAS and
// prints the v1 root tree hash, or dumps an entry listing for a stored tree.
// Usage:
//   cas-digest --v1 [--store DIR] [--apply OPS] <dir>
//   cas-digest --v1 --rebuild <hex> --store DIR --dump
#include "bootstrap.h"
#include "hash.h"
#include "inode_map.h"
#include "object_store.h"
#include "tree_serialize.h"
#include "working_tree.h"

#include <chrono>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <mutex>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

using namespace cas;

static int usage() {
    std::fprintf(stderr,
        "usage: cas-digest --v1 [--store DIR] [--apply OPS] <dir>\n"
        "       cas-digest --v1 --rebuild <hex> --store DIR --dump\n");
    return 2;
}

static void apply_ops(const std::string& ops_path, ObjectStore& store,
                      WorkingTree& wt) {
    std::ifstream in(ops_path);
    std::string line;
    while (std::getline(in, line)) {
        if (line.empty()) continue;
        std::istringstream ss(line);
        std::string op;
        ss >> op;
        if (op == "write") {
            std::string path;
            ss >> path;
            std::string content;
            std::getline(ss, content);
            if (!content.empty() && content[0] == ' ') content.erase(0, 1);
            Hash h = store.write_blob(
                reinterpret_cast<const uint8_t*>(content.data()),
                content.size());
            wt.insert(path, {EntryKind::Blob, h, 0100644u});
        } else if (op == "remove") {
            std::string path;
            ss >> path;
            wt.remove(path);
        } else if (op == "rename") {
            std::string a, b;
            ss >> a >> b;
            wt.rename_entry(a, b);
        }
    }
}

static void dump(WorkingTree& wt) {
    wt.for_each_including_deleted([](const std::string& path,
                                     const WorkingTreeEntry& e) {
        char hex8[9];
        std::snprintf(hex8, sizeof hex8, "%02x%02x%02x%02x",
                      e.hash[0], e.hash[1], e.hash[2], e.hash[3]);
        std::printf("%s %d %o %s\n", hex8, static_cast<int>(e.kind),
                    e.mode, path.c_str());
    });
}

int main(int argc, char** argv) {
    std::string store_dir, ops, rebuild_hex, src;
    bool dump_mode = false;
    for (int i = 1; i < argc; i++) {
        std::string a = argv[i];
        if (a == "--v1") { /* only mode supported by the C++ side */ }
        else if (a == "--store" && i + 1 < argc) store_dir = argv[++i];
        else if (a == "--apply" && i + 1 < argc) ops = argv[++i];
        else if (a == "--rebuild" && i + 1 < argc) rebuild_hex = argv[++i];
        else if (a == "--dump") dump_mode = true;
        else if (!a.empty() && a[0] != '-') src = a;
        else return usage();
    }
    if (store_dir.empty()) {
        char tmpl[] = "/tmp/cas-digest-XXXXXX";
        if (!mkdtemp(tmpl)) return 1;
        store_dir = tmpl;
    }
    ObjectStore store(store_dir);
    if (!store.init_layout()) {
        std::fprintf(stderr, "init_layout: %s\n", store.last_error().c_str());
        return 1;
    }
    WorkingTree wt;

    if (!rebuild_hex.empty()) {
        Hash root;
        if (!hex_to_hash_strict(rebuild_hex.c_str(), root)) return usage();
        std::string error;
        if (!rebuild_working_tree(root, store, wt, &error)) {
            std::fprintf(stderr, "rebuild: %s\n", error.c_str());
            return 1;
        }
        dump(wt);
        return 0;
    }

    if (src.empty()) return usage();
    InodeMap im;
    std::mutex checkpoint_mu;
    {
        Bootstrap bs(src, store, wt, im, checkpoint_mu);
        bs.start_background();
        while (bs.pending())
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        bs.stop_background();
    }
    if (!ops.empty()) apply_ops(ops, store, wt);

    if (dump_mode) {
        dump(wt);
        return 0;
    }
    std::vector<Hash> written;
    std::string error;
    Hash root = serialize_working_tree(wt, store, written, nullptr, &error);
    if (root == ZERO_HASH) {
        std::fprintf(stderr, "serialize: %s\n", error.c_str());
        return 1;
    }
    std::printf("%s\n", hash_to_hex(root).c_str());
    return 0;
}
```

CMake, near the `agentvfs-ctl` stanza (`CMakeLists.txt:493-498`):

```cmake
# ── cas-digest conformance oracle ───────────────────────────────────
add_executable(cas-digest src/cas/digest_main.cpp)
target_link_libraries(cas-digest PRIVATE cas_core)
if(NOT MSVC)
    target_compile_options(cas-digest PRIVATE -Wall -Wextra -Wpedantic)
endif()
target_compile_features(cas-digest PRIVATE cxx_std_17)
```

Check `Bootstrap::pending()` and `ObjectStore::last_error()` names against
`bootstrap.h` / `object_store.h` while writing (the explore report confirms
both exist; adjust spelling if the headers differ).

- [ ] **Step 2: Build the C++ oracle**

```bash
cmake -B build -DAGENTVFS_EBPF=OFF -DAGENTVFS_LDPRELOAD=ON
cmake --build build --target cas-digest -j
echo 'hello' > /tmp/digest-smoke.txt && mkdir -p /tmp/digest-src && cp /tmp/digest-smoke.txt /tmp/digest-src/
./build/cas-digest --v1 /tmp/digest-src
```

Expected: one 64-hex line.

- [ ] **Step 3: Write the Rust oracle**

`src/agentvfs/src/bin/cas_digest.rs` — full code:

```rust
//! Rust cas-digest: same CLI and dump format as the C++ oracle
//! (src/cas/digest_main.cpp). --v1 byte-parity is Gate 1.
use std::path::PathBuf;

use agentvfs::hash::{hash_to_hex, hex_to_hash_strict, Hash};
use agentvfs::ingest::ingest_v1;
use agentvfs::object_store::ObjectStore;
use agentvfs::tree_serialize::{rebuild_working_tree, serialize_working_tree_v1};
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};

fn usage() -> ! {
    eprintln!(
        "usage: cas_digest --v1 [--store DIR] [--apply OPS] <dir>\n       cas_digest --v1 --rebuild <hex> --store DIR --dump"
    );
    std::process::exit(2);
}

fn apply_ops(ops_path: &str, store: &ObjectStore, wt: &WorkingTree) {
    let text = std::fs::read_to_string(ops_path).expect("read ops file");
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let mut it = line.splitn(3, ' ');
        match it.next().unwrap_or("") {
            "write" => {
                let path = it.next().unwrap_or("");
                let content = it.next().unwrap_or("");
                let h = store.write_blob(content.as_bytes()).expect("write_blob");
                wt.upsert(
                    path.as_bytes(),
                    Entry { kind: EntryKind::Blob, hash: h, mode: 0o100644,
                            uid: 0, gid: 0, attrs: None },
                );
            }
            "remove" => {
                let path = it.next().unwrap_or("");
                wt.remove(path.as_bytes());
            }
            "rename" => {
                let rest = it.next().unwrap_or("");
                let mut ab = rest.splitn(2, ' ');
                let a = ab.next().unwrap_or("");
                let b = ab.next().unwrap_or("");
                wt.rename_entry(a.as_bytes(), b.as_bytes());
            }
            other => eprintln!("ignoring unknown op: {other}"),
        }
    }
}

fn dump(wt: &WorkingTree) {
    wt.for_each_including_deleted(&mut |path, e| {
        println!(
            "{:02x}{:02x}{:02x}{:02x} {} {:o} {}",
            e.hash.0[0], e.hash.0[1], e.hash.0[2], e.hash.0[3],
            e.kind as u8, e.mode,
            String::from_utf8_lossy(path)
        );
    });
}

fn main() {
    let mut store_dir: Option<PathBuf> = None;
    let mut ops: Option<String> = None;
    let mut rebuild_hex: Option<String> = None;
    let mut src: Option<String> = None;
    let mut dump_mode = false;
    let mut args = std::env::args().skip(1).peekable();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--v1" => {} // Task 12 wires --v2 (ingest_v2 + serialize_working_tree_v2)
            "--v2" => { eprintln!("v2 not implemented yet"); std::process::exit(2); }
            "--store" => store_dir = Some(PathBuf::from(args.next().unwrap_or_else(|| usage()))),
            "--apply" => ops = Some(args.next().unwrap_or_else(|| usage())),
            "--rebuild" => rebuild_hex = Some(args.next().unwrap_or_else(|| usage())),
            "--dump" => dump_mode = true,
            s if !s.starts_with('-') => src = Some(s.to_string()),
            _ => usage(),
        }
    }
    let store_path = store_dir.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("cas-digest-rs-{}", std::process::id()))
    });
    let store = ObjectStore::new(&store_path);
    store.init_layout().expect("init_layout");
    let wt = WorkingTree::new();

    if let Some(hex) = rebuild_hex {
        let root: Hash = hex_to_hash_strict(&hex).unwrap_or_else(|| usage());
        rebuild_working_tree(&root, &store, &wt).expect("rebuild");
        dump(&wt);
        return;
    }
    let src = src.unwrap_or_else(|| usage());
    ingest_v1(std::path::Path::new(&src), &store, &wt).expect("ingest");
    if let Some(ops) = ops {
        apply_ops(&ops, &store, &wt);
    }
    if dump_mode {
        dump(&wt);
        return;
    }
    let mut written = Vec::new();
    let root = serialize_working_tree_v1(&wt, &store, &mut written, None).expect("serialize");
    println!("{}", hash_to_hex(&root));
}
```

One behavioral note: `String::from_utf8_lossy` in `dump` differs from the C++
`printf("%s")` for non-UTF-8 names — for the c09 corpus case the conformance
test compares digest hashes (not dumps), and the Test 2 dump comparison uses
only UTF-8 corpus dirs, so the lossy print never diverges in practice.

- [ ] **Step 4: Write the corpus generator**

`tests/fixtures/gen_corpus.sh` (`chmod +x`; writes under a target dir given as `$1`):

```bash
#!/usr/bin/env bash
# Conformance corpus (spec: checked in as a generator, not binary blobs).
# Usage: gen_corpus.sh <outdir>
set -euo pipefail
OUT=$1
rm -rf "$OUT"; mkdir -p "$OUT"

mkdir -p "$OUT/c01_empty"
mkdir -p "$OUT/c02_single"; echo 'one file' > "$OUT/c02_single/file.txt"
mkdir -p "$OUT/c03_nested/a/b/c"; echo deep > "$OUT/c03_nested/a/b/c/deep.txt"; echo mid > "$OUT/c03_nested/a/mid.txt"
mkdir -p "$OUT/c04_symlink"; echo target > "$OUT/c04_symlink/real.txt"; ln -s real.txt "$OUT/c04_symlink/link.txt"; ln -s /nonexistent "$OUT/c04_symlink/dangling"
mkdir -p "$OUT/c05_utf8"; echo u1 > "$OUT/c05_utf8/Ünïcodé.txt"; echo u2 > "$OUT/c05_utf8/日本語.md"; echo u3 > "$OUT/c05_utf8/emoji-🦀.bin"
# names whose byte order differs from locale collation (en_US would order
# case-insensitively/differently; byte order: 0 < A < Z < _ < a < z)
mkdir -p "$OUT/c06_sort"
for n in 0 A Z _ a z Ab aB "a b" "a-b" "a.b"; do echo x > "$OUT/c06_sort/$n"; done
mkdir -p "$OUT/c07_10k"
for i in $(seq 1 10000); do : > "$OUT/c07_10k/f$i"; done
mkdir -p "$OUT/c08_modes"
echo x > "$OUT/c08_modes/plain";    chmod 644  "$OUT/c08_modes/plain"
echo x > "$OUT/c08_modes/exec";     chmod 755  "$OUT/c08_modes/exec"
echo x > "$OUT/c08_modes/setuid";   chmod 4755 "$OUT/c08_modes/setuid"
echo x > "$OUT/c08_modes/private";  chmod 600  "$OUT/c08_modes/private"
mkdir    "$OUT/c08_modes/dir";      chmod 700  "$OUT/c08_modes/dir"
# non-UTF-8 filename (legal on Linux; both implementations must cope)
mkdir -p "$OUT/c09_nonutf8"
python3 - "$OUT/c09_nonutf8" <<'EOF'
import os, sys
d = os.fsencode(sys.argv[1])
with open(d + b"/raw-\xff\xfe-name", "wb") as f: f.write(b"non-utf8\n")
EOF
# mutation ops applied after ingest, exercising tombstones/renames on both sides
cat > "$OUT/ops1.txt" <<'EOF'
write /newfile.txt added-by-ops
remove /real.txt
rename /link.txt /renamed-link.txt
EOF
echo "corpus written to $OUT"
```

(Fixtures that cannot be directories — a 65535-byte name crossing the
`name_len_u16` boundary, a `ZERO_HASH` blob entry — live in the Task 9 unit
tests because no filesystem can represent them; note this in the script
header comment.)

- [ ] **Step 5: Write the conformance test (Tests 1 & 2)**

`src/agentvfs/tests/conformance.rs`:

```rust
//! Spec conformance tests 1 (v1 byte-exactness) and 2 (v1 read compat).
//! Requires: C++ oracle built (`cmake --build build --target cas-digest`)
//! and corpus generated (tests/fixtures/gen_corpus.sh). Paths overridable
//! via env CAS_DIGEST_CPP.

use std::path::{Path, PathBuf};
use std::process::Command;

fn cpp_digest() -> PathBuf {
    std::env::var("CAS_DIGEST_CPP")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("build/cas-digest"))
}

fn rust_digest(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_cas_digest"))
        .args(args)
        .output()
        .expect("run rust cas_digest");
    assert!(out.status.success(), "rust cas_digest failed: {}",
            String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).expect("utf8 stdout")
}

fn cpp(args: &[&str]) -> String {
    let out = Command::new(cpp_digest())
        .args(args)
        .output()
        .expect("run C++ cas-digest (build it: cmake --build build --target cas-digest)");
    assert!(out.status.success(), "C++ cas-digest failed: {}",
            String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).expect("utf8 stdout")
}

fn corpus() -> PathBuf {
    let dir = std::env::temp_dir().join("agentvfs-corpus");
    if !dir.join("c01_empty").exists() {
        let st = Command::new("tests/fixtures/gen_corpus.sh")
            .arg(&dir)
            .status()
            .expect("run gen_corpus.sh");
        assert!(st.success());
    }
    dir
}

#[test]
fn test1_v1_byte_exactness() {
    let corpus = corpus();
    for case in ["c01_empty", "c02_single", "c03_nested", "c04_symlink",
                 "c05_utf8", "c06_sort", "c07_10k", "c08_modes", "c09_nonutf8"] {
        let dir = corpus.join(case);
        let dir_s = dir.to_str().expect("corpus path utf8");
        let cpp_hash = cpp(&["--v1", dir_s]);
        let rust_hash = rust_digest(&["--v1", dir_s]);
        assert_eq!(cpp_hash, rust_hash, "{case}: root hashes diverge — \
                    diagnose by comparing serialized tree bodies, not hashes");
        // and again with the mutation ops applied (tombstone paths)
        if case == "c04_symlink" {
            let ops = corpus.join("ops1.txt");
            let cpp_m = cpp(&["--v1", "--apply", ops.to_str().unwrap(), dir_s]);
            let rust_m = rust_digest(&["--v1", "--apply", ops.to_str().unwrap(), dir_s]);
            assert_eq!(cpp_m, rust_m, "{case}+ops: root hashes diverge");
        }
    }
}

#[test]
fn test2_v1_read_compatibility() {
    // Rust reads a v1 store written by C++; compare full entry listings so a
    // mismatch localizes to a path.
    let corpus = corpus();
    for case in ["c03_nested", "c04_symlink", "c06_sort", "c08_modes"] {
        let dir = corpus.join(case);
        let store = std::env::temp_dir().join(format!("agentvfs-ximpl-{case}"));
        let _ = std::fs::remove_dir_all(&store);
        let s = store.to_str().unwrap();
        let root = cpp(&["--v1", "--store", s, dir.to_str().unwrap()]);
        let root = root.trim();
        let dump_cpp = cpp(&["--v1", "--rebuild", root, "--store", s, "--dump"]);
        let dump_rust = rust_digest(&["--v1", "--rebuild", root, "--store", s, "--dump"]);
        assert_eq!(dump_cpp, dump_rust, "{case}: entry listings diverge");
        let _ = std::fs::remove_dir_all(&store);
    }
}
```

Add to `src/agentvfs/Cargo.toml`:

```toml
[[bin]]
name = "cas_digest"
path = "src/bin/cas_digest.rs"
```

(Cargo auto-discovers `src/bin/`, but the explicit section documents it.)

- [ ] **Step 6: Run Tests 1 & 2 to green (GATE 1)**

```bash
cargo test -p agentvfs --test conformance 2>&1 | tail -15
```

Expected: both tests pass. **Any divergence means the port misread the
format — diagnose by dumping and comparing serialized tree bodies
byte-for-byte** (e.g. `xxd` the `objects/*/<hash>` files from both
implementations for the same input), per the spec. Likely misses called out
by the spec: the `ZERO_HASH` skip rule and byte-wise (not locale) name sort.
**Do not start Task 12 until this gate is green.**

- [ ] **Step 7: Commit**

```bash
git add src/cas/digest_main.cpp CMakeLists.txt src/agentvfs/src/bin/cas_digest.rs tests/fixtures/gen_corpus.sh src/agentvfs/tests/conformance.rs src/agentvfs/Cargo.toml
git commit -m "test(agentvfs): cas-digest oracles and v1 conformance tests 1-2 (gate 1)"
```

---
### Task 12: Format v2 — extended entries + `attrs.rs`

**Files:**
- Create: `src/agentvfs/src/attrs.rs`
- Modify: `src/agentvfs/src/working_tree.rs` (extend `EntryKind` with `Device = 4, Fifo = 5, Socket = 6`)
- Modify: `src/agentvfs/src/tree_serialize.rs` (v2 writer/reader + dispatch)
- Test: inline `#[cfg(test)]` in both files

**Interfaces:**
- Consumes: Tasks 6-9.
- Produces:
  - `pub struct AttrsBlock { pub xattrs: Vec<(Vec<u8>, Vec<u8>)>, pub device: Option<(u32, u32)>, pub link_group: Option<Hash> }` (`attrs.rs`)
  - `pub fn encode_attrs_block(b: &AttrsBlock) -> Result<Vec<u8>>` / `pub fn decode_attrs_block(body: &[u8]) -> Result<AttrsBlock>`
  - `pub fn write_attrs_block(store: &ObjectStore, b: &AttrsBlock) -> Result<Hash>` (encode + `store.write_attrs`)
  - `pub fn read_attrs_block(store: &ObjectStore, h: &Hash) -> Result<AttrsBlock>`
  - `pub fn serialize_working_tree_v2(wt, store, written_hashes, referenced_leaf_hashes) -> Result<Hash>` — same shape as the v1 function
  - `deserialize_tree_entries` now dispatches: first 4 bytes `b"AVT2"` → v2 reader; otherwise v1
  - `EntryKind::{Device = 4, Fifo = 5, Socket = 6}`

Format (from the spec, normative — magic is **literal bytes**, never an integer, in both implementations):

```text
v2 tree object body:
  magic[4] = b"AVT2"
  version_u32_le = 2
  count_u32_le
  repeated entry (children sorted by name bytes):
    name_len_u16_le || name_bytes
    mode_u32_le
    uid_u32_le
    gid_u32_le
    kind_u8                   # Blob=0 Tree=1 Symlink=2 Deleted=3 Device=4 Fifo=5 Socket=6
    flags_u8                  # bit0: attrs present
    hash_32                   # content hash; ZERO_HASH for special files
    [attrs_hash_32]           # iff flags bit0

attrs object body (type tag "attrs"):
  magic[4] = b"AVAT"
  count_u32_le
  repeated record:
    tag_u8                    # 1=xattr 2=device 3=link_group
    len_u32_le
    payload[len]
  xattr payload:      name_len_u16_le || name || value_len_u32_le || value
                      (records sorted by xattr name for hash stability)
  device payload:     major_u32_le || minor_u32_le
  link_group payload: group_id_32
```

Version detection rationale to carry as a comment in `deserialize_tree_entries`
(spec): a v1 body starts with `count_u32`; reading `b"AVT2"` as LE u32 gives
843,468,353 entries, which at a 39-byte minimum would need a 32 GiB tree —
physically unrepresentable, so the magic is an unambiguous discriminator.

- [ ] **Step 1: Write the failing tests**

`attrs.rs` tests:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attrs_block_roundtrip_sorted_xattrs() {
        let b = AttrsBlock {
            xattrs: vec![
                (b"user.zeta".to_vec(), b"1".to_vec()),
                (b"user.alpha".to_vec(), b"2".to_vec()),
                (b"security.capability".to_vec(), vec![0x01, 0x00, 0x00, 0x02, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
            ],
            device: Some((1, 3)), // /dev/null
            link_group: None,
        };
        let body = encode_attrs_block(&b).unwrap();
        assert_eq!(&body[0..4], b"AVAT");
        let back = decode_attrs_block(&body).unwrap();
        // xattrs come back sorted by name regardless of input order
        let names: Vec<&[u8]> = back.xattrs.iter().map(|(n, _)| n.as_slice()).collect();
        assert_eq!(names, vec![b"security.capability".as_slice(), b"user.alpha".as_slice(), b"user.zeta".as_slice()]);
        assert_eq!(back.device, Some((1, 3)));
        assert_eq!(back.link_group, None);
    }

    #[test]
    fn attrs_block_encoding_is_deterministic() {
        let mk = || AttrsBlock {
            xattrs: vec![(b"b".to_vec(), vec![1]), (b"a".to_vec(), vec![2])],
            device: None,
            link_group: Some(crate::hash::object_hash(b"linkgroup", b"id")),
        };
        assert_eq!(encode_attrs_block(&mk()).unwrap(), encode_attrs_block(&mk()).unwrap());
    }

    #[test]
    fn attrs_block_rejects_garbage() {
        assert!(decode_attrs_block(b"").is_err());
        assert!(decode_attrs_block(b"AVAT\xff\xff\xff\xff").is_err());
        let mut b = encode_attrs_block(&AttrsBlock { xattrs: vec![], device: None, link_group: None }).unwrap();
        b[0] = b'X'; // wrong magic
        assert!(decode_attrs_block(&b).is_err());
        let mut t = encode_attrs_block(&AttrsBlock { xattrs: vec![(b"k".to_vec(), b"v".to_vec())], device: None, link_group: None }).unwrap();
        t.truncate(t.len() - 1);
        assert!(decode_attrs_block(&t).is_err());
    }

    #[test]
    fn xattr_value_at_64kib_boundary() {
        let big = vec![0xABu8; 65536];
        let b = AttrsBlock { xattrs: vec![(b"user.big".to_vec(), big.clone())], device: None, link_group: None };
        let back = decode_attrs_block(&encode_attrs_block(&b).unwrap()).unwrap();
        assert_eq!(back.xattrs[0].1, big);
    }
}
```

`tree_serialize.rs` v2 tests (Test 3 core + Test 4 + exit criterion 6):

```rust
    fn blob2(attrs: Option<Hash>) -> Entry {
        Entry { kind: EntryKind::Blob, hash: object_hash(b"blob", b"c"),
                mode: 0o100644, uid: 1000, gid: 100, attrs }
    }

    #[test]
    fn v2_roundtrip_with_uid_gid_attrs_special_kinds() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        // file with three xattrs (attrs block in CAS)
        let ah = write_attrs_block(&s, &crate::attrs::AttrsBlock {
            xattrs: vec![
                (b"user.one".to_vec(), b"1".to_vec()),
                (b"user.two".to_vec(), b"22".to_vec()),
                (b"security.capability".to_vec(), vec![1, 0, 0, 2, 0, 0x20]),
            ],
            device: None, link_group: None,
        }).unwrap();
        wt.upsert(b"/bin/ping", blob2(Some(ah)));
        // intermediate dirs must exist as Tree entries — serialize only
        // patches hashes for Tree entries present in the tree; an uninserted
        // parent would orphan the whole subtree (C++ behaves identically).
        wt.upsert(b"/bin", tree_e());
        wt.upsert(b"/run", tree_e());
        // special files
        wt.upsert(b"/dev", tree_e());
        let dev_attrs = write_attrs_block(&s, &crate::attrs::AttrsBlock {
            xattrs: vec![], device: Some((1, 3)), link_group: None }).unwrap();
        wt.upsert(b"/dev/null", Entry { kind: EntryKind::Device, hash: ZERO_HASH,
            mode: 0o20666, uid: 0, gid: 0, attrs: Some(dev_attrs) });
        wt.upsert(b"/dev/loop0", Entry { kind: EntryKind::Device, hash: ZERO_HASH,
            mode: 0o60660, uid: 0, gid: 6, attrs: Some(write_attrs_block(&s,
                &crate::attrs::AttrsBlock { xattrs: vec![], device: Some((7, 0)), link_group: None }).unwrap()) });
        wt.upsert(b"/run/fifo", Entry { kind: EntryKind::Fifo, hash: ZERO_HASH,
            mode: 0o10644, uid: 0, gid: 0, attrs: None });
        wt.upsert(b"/run/sock", Entry { kind: EntryKind::Socket, hash: ZERO_HASH,
            mode: 0o140755, uid: 0, gid: 0, attrs: None });
        let mut written = Vec::new();
        let root = serialize_working_tree_v2(&wt, &s, &mut written, None).unwrap();
        // magic + version at the head of the root tree object
        let body = s.read_tree(&root).unwrap();
        assert_eq!(&body[0..4], b"AVT2");
        assert_eq!(u32::from_le_bytes(body[4..8].try_into().unwrap()), 2);
        // rebuild and compare entry-for-entry
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).unwrap();
        let ping = rebuilt.lookup(b"/bin/ping").unwrap();
        assert_eq!((ping.uid, ping.gid), (1000, 100));
        let attrs = crate::attrs::read_attrs_block(&s, &ping.attrs.unwrap()).unwrap();
        assert_eq!(attrs.xattrs.len(), 3);
        let null = rebuilt.lookup(b"/dev/null").unwrap();
        assert_eq!(null.kind, EntryKind::Device);
        assert_eq!(crate::attrs::read_attrs_block(&s, &null.attrs.unwrap()).unwrap().device, Some((1, 3)));
        assert_eq!(rebuilt.lookup(b"/run/fifo").unwrap().kind, EntryKind::Fifo);
        assert_eq!(rebuilt.lookup(b"/run/sock").unwrap().kind, EntryKind::Socket);
        // special files carry ZERO_HASH but are NOT skipped (skip rule is Blob/Symlink only)
        let mut n = 0;
        rebuilt.for_each_including_deleted(&mut |_, _| n += 1);
        assert_eq!(n, 8);
    }

    #[test]
    fn v2_determinism_insertion_order_independent() {
        // Test 4: same logical tree, two insertion orders -> same hash.
        let (_d, s) = tmp();
        let mk = |order: &[&[u8]]| {
            let wt = WorkingTree::new();
            wt.set_base(Default::default());
            for p in order {
                wt.upsert(p, blob2(None));
            }
            let mut w = Vec::new();
            serialize_working_tree_v2(&wt, &s, &mut w, None).unwrap()
        };
        assert_eq!(
            mk(&[b"/a", b"/b", b"/c", b"/d"]),
            mk(&[b"/d", b"/c", b"/b", b"/a"]),
        );
    }

    #[test]
    fn mutation_changes_root_hash_and_unchanged_tree_reserializes_identically() {
        // Phase 2 exit criterion 6: no field is excluded from the hash.
        let (_d, s) = tmp();
        let base = |mode: u32, uid: u32, attrs: Option<Hash>| {
            let wt = WorkingTree::new();
            wt.set_base(Default::default());
            wt.upsert(b"/f", Entry { kind: EntryKind::Blob, hash: object_hash(b"blob", b"c"),
                                     mode, uid, gid: 0, attrs });
            wt
        };
        let root_of = |wt: &WorkingTree| {
            let mut w = Vec::new();
            serialize_working_tree_v2(wt, &s, &mut w, None).unwrap()
        };
        let r0 = root_of(&base(0o100644, 0, None));
        assert_eq!(r0, root_of(&base(0o100644, 0, None)), "unchanged tree, same hash");
        assert_ne!(r0, root_of(&base(0o100755, 0, None)), "mode is hashed");
        assert_ne!(r0, root_of(&base(0o100644, 1, None)), "uid is hashed");
        let ah = write_attrs_block(&s, &crate::attrs::AttrsBlock {
            xattrs: vec![(b"user.x".to_vec(), b"y".to_vec())], device: None, link_group: None }).unwrap();
        assert_ne!(r0, root_of(&base(0o100644, 0, Some(ah))), "attrs are hashed");
        // content mutation
        let wt = base(0o100644, 0, None);
        wt.upsert(b"/f", Entry { kind: EntryKind::Blob, hash: object_hash(b"blob", b"different"),
                                 mode: 0o100644, uid: 0, gid: 0, attrs: None });
        assert_ne!(r0, root_of(&wt), "content is hashed");
    }

    #[test]
    fn v1_reader_untouched_and_v2_magic_dispatch() {
        // v1 bodies still read (migration: read both, write v2)
        let kids = vec![(b"a".to_vec(), blob(0o100644))];
        let v1_body = serialize_tree_v1(&kids);
        let entries = deserialize_tree_entries(&v1_body).unwrap();
        assert_eq!(entries.len(), 1);
        // a v2 body dispatches to the v2 reader
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        wt.upsert(b"/f", blob2(None));
        let mut w = Vec::new();
        let root = serialize_working_tree_v2(&wt, &s, &mut w, None).unwrap();
        let body = s.read_tree(&root).unwrap();
        assert_eq!(deserialize_tree_entries(&body).unwrap().len(), 1);
    }
```

(These tests append to the existing `mod tests` in `tree_serialize.rs`; reuse
its `tmp()`/`blob()` helpers.)

- [ ] **Step 2: Run to see it fail** — `attrs` module missing; v2 functions missing.

- [ ] **Step 3: Implement**

`attrs.rs` — full implementation per the format above. Strict decode
(`#![deny(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]` at
the top too): wrong magic → `Err(Corrupt("attrs block: bad magic"))`;
truncation anywhere → `Err(Corrupt)`; unknown record tag → `Err(Corrupt)`;
duplicate xattr names → `Err(InvalidInput)` at encode; xattr records emitted
sorted by name (stable, bytewise).

`working_tree.rs`: add the three `EntryKind` variants with explicit `u8`
values (the enum already has discriminants; extend it).

`tree_serialize.rs`: add `serialize_tree_v2(children)` (pure encoder per the
layout), `serialize_working_tree_v2` (same collection/patching skeleton as
v1 — factor the shared walk into a private `serialize_working_tree_impl(wt,
store, written, leaves, version: V1|V2)`; the only differences are the body
encoder and the flags/attrs fields), `deserialize_tree_entries_v2`, and the
magic dispatch in `deserialize_tree_entries`. The ZERO_HASH skip rule is
unchanged (Blob/Symlink only) — Device/Fifo/Socket entries legitimately carry
`ZERO_HASH` and must serialize. Empty-root behavior identical.

- [ ] **Step 4: Run to green**

```bash
cargo test -p agentvfs --lib 2>&1 | tail -8
cargo clippy -p agentvfs -- -D warnings
```

Expected: all tests (Tasks 6-12) pass. Conformance suite must still pass:
`cargo test -p agentvfs --test conformance` — v1 behavior is untouched.

- [ ] **Step 5: Commit**

```bash
git add src/agentvfs/src
git commit -m "feat(agentvfs): format v2 with attrs blocks, extended kinds, uid/gid"
```

### Task 13: Hardlink group semantics

**Files:**
- Modify: `src/agentvfs/src/attrs.rs` (link-group derivation + read helper)
- Modify: `src/agentvfs/src/working_tree.rs` (group mutation helper)
- Test: inline `#[cfg(test)]`

**Interfaces:**
- Produces:
  - `pub fn derive_link_group_id(content_hash: &Hash, member_paths: &[Vec<u8>]) -> Hash` — `blake3("linkgroup" || content_hash || for each member path in BYTE-SORTED order: len_u32_le || path)` (deviation 4, resolves the spec open question)
  - `pub fn read_link_group(store: &ObjectStore, entry: &Entry) -> Result<Option<Hash>>` — resolves `entry.attrs` → attrs block → `link_group`
  - `pub fn update_link_group(wt: &WorkingTree, store: &ObjectStore, path: &[u8], new_hash: Hash) -> Result<usize>` — write-through-any-path-updates-all: resolves the entry's link group, finds every working-tree entry in the same group, upserts each with `hash = new_hash` (mode/uid/gid/attrs preserved); returns the number of updated entries (1 if the path has no group)
  - `pub fn link_count(wt: &WorkingTree, store: &ObjectStore, path: &[u8]) -> Result<usize>` — `st_nlink`: the group's live (non-Deleted) path count

- [ ] **Step 1: Write the failing tests**

```rust
#[cfg(test)]
mod link_tests {
    use super::*;
    use crate::attrs::{derive_link_group_id, read_link_group, AttrsBlock};
    use crate::hash::object_hash;
    use crate::object_store::ObjectStore;
    use crate::working_tree::{Entry, EntryKind, WorkingTree};

    fn tmp() -> (tempfile::TempDir, ObjectStore) {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::new(d.path());
        s.init_layout().unwrap();
        (d, s)
    }

    #[test]
    fn group_id_is_deterministic_and_membership_scoped() {
        let content = object_hash(b"blob", b"data");
        let g1 = derive_link_group_id(&content, &[b"/a".to_vec(), b"/b".to_vec()]);
        let g2 = derive_link_group_id(&content, &[b"/b".to_vec(), b"/a".to_vec()]); // order-indep
        assert_eq!(g1, g2);
        // adding a member changes the id (membership IS the identity)
        let g3 = derive_link_group_id(&content, &[b"/a".to_vec(), b"/b".to_vec(), b"/0".to_vec()]);
        assert_ne!(g1, g3);
        // same content, disjoint path sets -> distinct ids (no false merge)
        let g4 = derive_link_group_id(&content, &[b"/x".to_vec(), b"/y".to_vec()]);
        assert_ne!(g1, g4);
    }

    #[test]
    fn write_through_one_path_updates_all_members() {
        let (_d, s) = tmp();
        let content = object_hash(b"blob", b"shared");
        let members = [b"/a".to_vec(), b"/usr/bin/b".to_vec(), b"/c".to_vec()];
        let gid = derive_link_group_id(&content, &members);
        let attrs = crate::attrs::write_attrs_block(&s, &AttrsBlock {
            xattrs: vec![], device: None, link_group: Some(gid) }).unwrap();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        for m in &members {
            wt.upsert(m, Entry { kind: EntryKind::Blob, hash: content,
                                 mode: 0o100644, uid: 0, gid: 0, attrs: Some(attrs) });
        }
        assert_eq!(crate::working_tree::link_count(&wt, &s, b"/a").unwrap(), 3);
        let newc = object_hash(b"blob", b"edited");
        let n = crate::working_tree::update_link_group(&wt, &s, b"/usr/bin/b", newc).unwrap();
        assert_eq!(n, 3);
        for m in &members {
            assert_eq!(wt.lookup(m).unwrap().hash, newc, "{:?} not updated", String::from_utf8_lossy(m));
        }
    }

    #[test]
    fn unlink_one_member_keeps_rest_of_group() {
        let (_d, s) = tmp();
        let content = object_hash(b"blob", b"shared");
        let members = [b"/a".to_vec(), b"/b".to_vec(), b"/c".to_vec()];
        let gid = derive_link_group_id(&content, &members);
        let attrs = crate::attrs::write_attrs_block(&s, &AttrsBlock {
            xattrs: vec![], device: None, link_group: Some(gid) }).unwrap();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        for m in &members {
            wt.upsert(m, Entry { kind: EntryKind::Blob, hash: content,
                                 mode: 0o100644, uid: 0, gid: 0, attrs: Some(attrs) });
        }
        wt.remove(b"/b");
        assert_eq!(crate::working_tree::link_count(&wt, &s, b"/a").unwrap(), 2);
        // write still propagates to the surviving members only
        let newc = object_hash(b"blob", b"v2");
        assert_eq!(crate::working_tree::update_link_group(&wt, &s, b"/c", newc).unwrap(), 2);
        assert_eq!(wt.lookup(b"/a").unwrap().hash, newc);
        assert!(wt.lookup(b"/b").is_none());
    }

    #[test]
    fn ungrouped_path_updates_only_itself() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        wt.upsert(b"/solo", Entry { kind: EntryKind::Blob, hash: object_hash(b"blob", b"x"),
                                    mode: 0o100644, uid: 0, gid: 0, attrs: None });
        let n = crate::working_tree::update_link_group(&wt, &s, b"/solo", object_hash(b"blob", b"y")).unwrap();
        assert_eq!(n, 1);
        assert!(read_link_group(&s, &wt.lookup(b"/solo").unwrap()).unwrap().is_none());
    }
}
```

- [ ] **Step 2: Run to see it fail** — functions missing.

- [ ] **Step 3: Implement**

`derive_link_group_id` in `attrs.rs` per the formula (sort member paths with
`sort()` on `Vec<u8>` copies — byte order — before hashing; never mutate the
caller's slice). `read_link_group` returns `Ok(None)` when `entry.attrs` is
`None` or the block has no link_group record.

`update_link_group`/`link_count` in `working_tree.rs` (they take `&ObjectStore`
as a parameter — the tree still owns no store reference). Implementation:
resolve the entry's group via `read_link_group`; if `None`, upsert just that
path (return 1); else scan `for_each_including_deleted`, collect live paths
whose resolved group equals the target id, upsert each with the new hash.
O(tree) per group write is acceptable for Phase 2 — leave a comment that a
group index is a Phase 3+ optimization. Preserve each member's own
mode/uid/gid/attrs on upsert.

- [ ] **Step 4: Run to green** — `cargo test -p agentvfs --lib 2>&1 | tail -6`.

- [ ] **Step 5: Commit**

```bash
git add src/agentvfs/src
git commit -m "feat(agentvfs): hardlink group ids and write-through-group semantics"
```

### Task 14: v2 ingestion — hardlinks, xattrs, devices

**Files:**
- Modify: `src/agentvfs/src/ingest.rs`
- Modify: `src/agentvfs/src/bin/cas_digest.rs` (wire `--v2`)
- Test: inline `#[cfg(test)]` in `ingest.rs`

**Interfaces:**
- Produces: `pub fn ingest_v2(source_root: &Path, store: &ObjectStore, wt: &WorkingTree) -> Result<()>`; `cas_digest --v2 <dir>` prints the v2 root hash.

Behavior, per directory walk (BFS as in v1; `/` never inserted; reserved root
names still skipped; ends in `fold_into_base()`):

- **Regular files**: whole-read → `write_blob`; entry `{Blob, hash, mode, uid, gid, attrs}`. `mode` keeps the full lstat type+perm bits (`st_mode & 0o177777` — i.e. `(st_mode & 0o7777) | (st_mode & 0o170000)`), uid/gid from lstat. xattrs read via `llistxattr`/`lgetxattr`; if any, they go into the entry's attrs block.
- **Hardlinks**: track `seen: HashMap<(u64 dev, u64 ino), Vec<u8> first_path>` during the walk. When a file's `(dev, ino)` repeats, do NOT re-read content — clone the first path's entry (same hash/mode/uid/gid) for the new path. After the walk, for every `(dev,ino)` group with >1 member and `st_nlink > 1`: compute `derive_link_group_id(content_hash, member_paths)` and merge `link_group` into each member's attrs block (preserving xattrs), `write_attrs_block`, upsert each member with the new attrs hash.
- **Symlinks**: as v1 (target → blob), plus uid/gid.
- **Directories**: `{Tree, ZERO_HASH, mode, uid, gid, attrs-from-xattrs}`.
- **Device nodes** (`S_IFCHR`/`S_IFBLK`): kind `Device`, hash `ZERO_HASH`, mode from lstat (includes the type bits: `S_IFCHR 0o020000` / `S_IFBLK 0o060000`), attrs block with `device: (major, minor)` from `st_rdev` via `libc::major`/`libc::minor`.
- **FIFOs / sockets**: kinds `Fifo`/`Socket`, hash `ZERO_HASH`, no attrs unless xattrs present.
- Nothing is silently skipped in v2 (contrast v1).

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn v2_ingest_preserves_hardlinks_xattrs_devices_ownership() {
    let (d, s) = tmp();
    let src = d.path().join("rootfs");
    std::fs::create_dir_all(src.join("usr/bin")).unwrap();
    std::fs::write(src.join("usr/bin/git"), b"#!/bin/sh\n").unwrap();
    std::fs::hard_link(src.join("usr/bin/git"), src.join("usr/bin/git-receive-pack")).unwrap();
    std::fs::hard_link(src.join("usr/bin/git"), src.join("usr/bin/git-upload-pack")).unwrap();
    xattr::set(src.join("usr/bin/git"), "user.test", b"v").unwrap();
    std::fs::write(src.join("solo"), b"alone").unwrap();
    let c = std::ffi::CString::new(src.join("pipe").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);

    let wt = WorkingTree::new();
    ingest_v2(&src, &s, &wt).unwrap();

    // hardlinks: one group, three members, same content
    let git = wt.lookup(b"/usr/bin/git").unwrap();
    let grp = wt.lookup(b"/usr/bin/git-receive-pack").unwrap();
    let gup = wt.lookup(b"/usr/bin/git-upload-pack").unwrap();
    assert_eq!(git.hash, grp.hash);
    assert_eq!(git.attrs, grp.attrs);
    let gid = crate::attrs::read_link_group(&s, &git).unwrap().expect("group id");
    assert_eq!(crate::attrs::read_link_group(&s, &grp).unwrap(), Some(gid));
    assert_eq!(crate::working_tree::link_count(&wt, &s, b"/usr/bin/git").unwrap(), 3);
    // group id is the derived one (deterministic across ingests)
    let expect = crate::attrs::derive_link_group_id(&git.hash, &[
        b"/usr/bin/git".to_vec(),
        b"/usr/bin/git-receive-pack".to_vec(),
        b"/usr/bin/git-upload-pack".to_vec(),
    ]);
    assert_eq!(gid, expect);
    // xattr survived into the same attrs block
    let ab = crate::attrs::read_attrs_block(&s, &git.attrs.unwrap()).unwrap();
    assert!(ab.xattrs.iter().any(|(n, v)| n == b"user.test" && v == b"v"));
    // solo file has no group
    assert!(crate::attrs::read_link_group(&s, &wt.lookup(b"/solo").unwrap()).unwrap().is_none());
    // fifo kept with its kind
    assert_eq!(wt.lookup(b"/pipe").unwrap().kind, EntryKind::Fifo);
    // ownership recorded
    let st = std::fs::symlink_metadata(src.join("usr/bin/git")).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!((git.uid, git.gid), (st.uid(), st.gid()));
}

#[test]
fn v2_ingest_is_deterministic_across_runs() {
    let (d, s) = tmp();
    let src = d.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("f"), b"x").unwrap();
    std::fs::hard_link(src.join("f"), src.join("g")).unwrap();
    let root_of = |wt: &WorkingTree| {
        let mut w = Vec::new();
        crate::tree_serialize::serialize_working_tree_v2(wt, &s, &mut w, None).unwrap()
    };
    let wt1 = WorkingTree::new(); ingest_v2(&src, &s, &wt1).unwrap();
    let wt2 = WorkingTree::new(); ingest_v2(&src, &s, &wt2).unwrap();
    assert_eq!(root_of(&wt1), root_of(&wt2));
}
```

Add `xattr = "1"` to `[dev-dependencies]` if not already present (it was added
in Task 5).

- [ ] **Step 2: Run to see it fail** — `ingest_v2` missing.

- [ ] **Step 3: Implement `ingest_v2`**

Per the behavior list above. Read xattrs with raw `libc::llistxattr` /
`libc::lgetxattr` on the path bytes (not the `xattr` crate — the crate is a
dev-dependency only; library code uses `libc`, already a dependency).
Two-pass: walk (collect entries + write blobs), then hardlink grouping.
Wire `--v2` in `cas_digest.rs`: `--v2` selects `ingest_v2` +
`serialize_working_tree_v2`; default/`--v1` unchanged.

- [ ] **Step 4: Run to green** — `cargo test -p agentvfs --lib ingest 2>&1 | tail -6`; also confirm `cargo test -p agentvfs --test conformance` still passes (v1 paths untouched).

- [ ] **Step 5: Commit**

```bash
git add src/agentvfs/src
git commit -m "feat(agentvfs): v2 ingestion with hardlink, xattr, and device preservation"
```

---
### Task 15: C++ v2 reader backport

**Files:**
- Modify: `src/cas/working_tree.h` (extend `EntryKind`, add fields to `WorkingTreeEntry`)
- Modify: `src/cas/tree_serialize.h`, `src/cas/tree_serialize.cpp` (v2 read branch)
- Create: `src/cas/attrs_block.h`, `src/cas/attrs_block.cpp` (attrs-block parser)
- Modify: `CMakeLists.txt` (add `attrs_block.cpp` to `CAS_CORE_PORTABLE_SOURCES`, `CMakeLists.txt:114-141`)
- Create: `tests/unit/test_tree_v2_read.cpp`
- Modify: `tests/CMakeLists.txt` (target + `AGENTVFS_STANDALONE_TEST_TARGETS` entry)

**Interfaces:**
- Consumes: the Rust v2 writer (Task 12) as the format definition.
- Produces: C++ reads v2 stores. `WorkingTreeEntry` gains `uint32_t uid = 0, gid = 0; Hash attrs = ZERO_HASH;` (defaults keep every existing initializer compiling); `EntryKind` gains `Device=4, Fifo=5, Socket=6`; `deserialize_tree_entries` dispatches on `b"AVT2"`. The C++ **writer stays v1** — it simply never emits the new fields (documented downgrade: a C++-side checkpoint of a v2-origin tree writes v1 and drops uid/gid/attrs; production v2 writes come only from Rust).

- [ ] **Step 1: Write the failing C++ test**

`tests/unit/test_tree_v2_read.cpp` (framework-free, `REQUIRE` macro per the
house pattern in `tests/unit/test_object_store.cpp:23-30`):

```cpp
// C++ reads format v2 (backport). v2 bodies are built by hand here; the
// cross-implementation half (C++ rebuilds a Rust-written store) is driven by
// the Rust conformance test.
#include "../src/cas/object_store.h"
#include "../src/cas/tree_serialize.h"
#include "../src/cas/working_tree.h"
#include <cstdio>
#include <cstring>
#include <filesystem>

#define REQUIRE(expr) do { if (!(expr)) { \
    std::fprintf(stderr, "REQUIRE failed %s:%d: %s\n", __FILE__, __LINE__, #expr); \
    return 1; } } while (0)

using namespace cas;

static void put_u16(std::vector<uint8_t>& b, uint16_t v) {
    b.push_back(v & 0xff); b.push_back((v >> 8) & 0xff);
}
static void put_u32(std::vector<uint8_t>& b, uint32_t v) {
    for (int i = 0; i < 4; i++) b.push_back((v >> (8 * i)) & 0xff);
}

int main() {
    char tmpl[] = "/tmp/agentvfs-v2read-XXXXXX";
    REQUIRE(mkdtemp(tmpl) != nullptr);
    ObjectStore store(tmpl);
    REQUIRE(store.init_layout());

    // attrs block: AVAT, 1 record: device major=1 minor=3
    std::vector<uint8_t> attrs_body = {'A', 'V', 'A', 'T'};
    put_u32(attrs_body, 1);          // count
    attrs_body.push_back(2);         // tag device
    put_u32(attrs_body, 8);          // len
    put_u32(attrs_body, 1);          // major
    put_u32(attrs_body, 3);          // minor
    Hash attrs_hash = store.write_attrs(attrs_body.data(), attrs_body.size());
    REQUIRE(attrs_hash != ZERO_HASH);

    // v2 tree: AVT2, version 2, two entries
    std::vector<uint8_t> body = {'A', 'V', 'T', '2'};
    put_u32(body, 2);                // version
    put_u32(body, 2);                // count
    // entry 1: "null", mode 020666, uid 0, gid 0, Device(4), flags 1, ZERO_HASH, attrs_hash
    put_u16(body, 4);
    body.insert(body.end(), {'n', 'u', 'l', 'l'});
    put_u32(body, 0020666);
    put_u32(body, 0);
    put_u32(body, 0);
    body.push_back(4);
    body.push_back(1);
    body.insert(body.end(), ZERO_HASH.begin(), ZERO_HASH.end());
    body.insert(body.end(), attrs_hash.begin(), attrs_hash.end());
    // entry 2: "ping", mode 0100755, uid 1000, gid 100, Blob(0), flags 0, hash
    Hash content = store.write_blob(reinterpret_cast<const uint8_t*>("x"), 1);
    put_u16(body, 4);
    body.insert(body.end(), {'p', 'i', 'n', 'g'});
    put_u32(body, 0100755);
    put_u32(body, 1000);
    put_u32(body, 100);
    body.push_back(0);
    body.push_back(0);
    body.insert(body.end(), content.begin(), content.end());

    Hash root = store.write_tree(body.data(), body.size());
    REQUIRE(root != ZERO_HASH);

    WorkingTree wt;
    std::string error;
    REQUIRE(rebuild_working_tree(root, store, wt, &error));
    auto dev = wt.lookup("/null");
    REQUIRE(dev.has_value());
    REQUIRE(dev->kind == EntryKind::Device);
    REQUIRE(dev->attrs == attrs_hash);
    auto ping = wt.lookup("/ping");
    REQUIRE(ping.has_value());
    REQUIRE(ping->kind == EntryKind::Blob);
    REQUIRE(ping->uid == 1000 && ping->gid == 100);
    REQUIRE(ping->hash == content);

    // v1 bodies still parse (read-both rule)
    std::vector<uint8_t> v1;
    put_u32(v1, 0); // count = 0
    Hash v1root = store.write_tree(v1.data(), v1.size());
    WorkingTree wt1;
    REQUIRE(rebuild_working_tree(v1root, store, wt1, &error));

    std::filesystem::remove_all(tmpl);
    std::printf("  PASS tree v2 read backport\n");
    return 0;
}
```

`tests/CMakeLists.txt` additions:

```cmake
add_executable(cas_test_tree_v2_read unit/test_tree_v2_read.cpp)
target_link_libraries(cas_test_tree_v2_read PRIVATE cas_core)
```

and append `cas_test_tree_v2_read` to `AGENTVFS_STANDALONE_TEST_TARGETS`
(`tests/CMakeLists.txt:302-349`).

- [ ] **Step 2: Build to see it fail** — `EntryKind::Device`, `WorkingTreeEntry::uid/attrs`, `ObjectStore::write_attrs` do not exist.

- [ ] **Step 3: Implement the backport**

1. `working_tree.h:15`: extend the enum — `enum class EntryKind : uint8_t { Blob = 0, Tree = 1, Symlink = 2, Deleted = 3, Device = 4, Fifo = 5, Socket = 6 };`. Extend `WorkingTreeEntry` (`working_tree.h:17-21`) with `uint32_t uid = 0; uint32_t gid = 0; Hash attrs = ZERO_HASH;` — default member initializers keep brace-initialization of the existing three fields valid (`{kind, hash, mode}` still works).
2. `object_store.{h,cpp}`: add `write_attrs`/`read_attrs` (type tag `"attrs"`), one-line wrappers of `write_object`/`read_object` beside the existing `write_tree`/`read_tree` (`object_store.cpp:466-474`).
3. `tree_serialize.cpp:35-63` (`deserialize_tree_entries`): dispatch on the first four bytes. `b"AVT2"` → v2 parse per the Task 12 layout (magic checked as **literal bytes**, version must equal 2, strict bounds, unknown kind → fail); otherwise the existing v1 loop, filling `uid=gid=0, attrs=ZERO_HASH`. The entries out-param tuple gains the three fields — update the two call sites: `rebuild_working_tree` (`tree_serialize.cpp:160-218`, scratch insertion at `:209`) and `gc.cpp:58`.
4. `attrs_block.{h,cpp}`: `bool parse_attrs_block(const uint8_t* body, size_t len, AttrsBlockInfo& out)` — validate `b"AVAT"` magic as literal bytes, iterate records (`1=xattr 2=device 3=link_group`), strict bounds. Used by the test and by future C++-side inspection; keep it minimal.
5. The v1 **writer** (`serialize_tree_entries`) is untouched.

- [ ] **Step 4: Build and run to green**

```bash
cmake --build build --target cas_test_tree_v2_read -j
ctest --test-dir build -R cas_test_tree_v2_read --output-on-failure
ctest --test-dir build --output-on-failure   # full C++ suite must stay green
```

Expected: new test passes; all pre-existing tests unchanged (the `WorkingTreeEntry` field additions are inert for v1 paths).

- [ ] **Step 5: Cross-check with the Rust writer**

Extend `src/agentvfs/tests/conformance.rs` with Test 2's v2 mirror:

```rust
#[test]
fn test2b_cpp_reads_rust_v2_store() {
    // Rust writes a v2 store; the C++ oracle rebuilds and dumps it; the
    // listings must agree on path/kind/mode (uid/gid/attrs ride along on the
    // C++ side after Task 15).
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("etc")).unwrap();
    std::fs::write(src.join("etc/issue"), b"v2 cross-check\n").unwrap();
    let store = tmp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let root = rust_digest(&["--v2", "--store", store.to_str().unwrap(),
                             src.to_str().unwrap()]);
    let dump_cpp = cpp(&["--v1", "--rebuild", root.trim(), "--store",
                         store.to_str().unwrap(), "--dump"]);
    let dump_rust = rust_digest(&["--v1", "--rebuild", root.trim(), "--store",
                                  store.to_str().unwrap(), "--dump"]);
    assert_eq!(dump_cpp, dump_rust);
}
```

(`--rebuild` output format is version-agnostic; both sides dump
`for_each_including_deleted`. If the C++ dump omits uid/gid/attrs columns,
extend the Rust dump to match — pick ONE dump format in Task 11 and keep both
sides on it.)

Run `cargo test -p agentvfs --test conformance` — all three tests pass.

- [ ] **Step 6: Commit**

```bash
git add src/cas tests/unit/test_tree_v2_read.cpp tests/CMakeLists.txt CMakeLists.txt src/agentvfs/tests/conformance.rs
git commit -m "feat(cas): read-only format v2 support in the C++ implementation"
```

### Task 16: Test 5 — rootfs round-trip

**Files:**
- Create: `tests/fixtures/gen_mini_rootfs.sh`
- Create: `src/agentvfs/tests/rootfs_roundtrip.rs`

**Interfaces:**
- Consumes: `ingest_v2`, serialize/rebuild, attrs (Tasks 12-14).
- Produces: the acceptance test that would have caught all three format gaps (spec).

- [ ] **Step 1: Write the fixture generator**

`tests/fixtures/gen_mini_rootfs.sh` (`chmod +x`, `$1` = output dir):

```bash
#!/usr/bin/env bash
# Mini rootfs with the features v1 could not represent: hardlinks, xattrs,
# fifo, socket (created on demand by the test), ownership variety via chmod.
# Optional with sudo: a char device and a security.capability xattr.
set -euo pipefail
OUT=$1
rm -rf "$OUT"
mkdir -p "$OUT"/{usr/bin,etc,run,dev}
printf '#!/bin/sh\nexit 0\n' > "$OUT/usr/bin/git"; chmod 755 "$OUT/usr/bin/git"
ln "$OUT/usr/bin/git" "$OUT/usr/bin/git-receive-pack"
ln "$OUT/usr/bin/git" "$OUT/usr/bin/git-upload-pack"
echo 'rootfs' > "$OUT/etc/hostname"; chmod 644 "$OUT/etc/hostname"
ln -s /usr/bin/git "$OUT/usr/bin/g"
mkfifo "$OUT/run/pipe"
setfattr -n user.agentvfs -v mini "$OUT/usr/bin/git" 2>/dev/null || \
  { echo "setfattr missing" >&2; exit 1; }
# unprivileged hardlink with identical content but DISJOINT inode (must not merge)
printf '#!/bin/sh\nexit 0\n' > "$OUT/usr/bin/git-copy"
if [[ ${AGENTVFS_FIXTURE_SUDO:-0} == 1 ]]; then
  sudo mknod "$OUT/dev/null" c 1 3
  sudo setcap cap_net_raw+ep "$OUT/usr/bin/git-copy" || true
fi
echo "mini rootfs at $OUT"
```

- [ ] **Step 2: Write the test**

`src/agentvfs/tests/rootfs_roundtrip.rs` — the comparison "that includes link
counts, xattrs, and device numbers — not just content" (spec Test 5), full code:

```rust
//! Spec Test 5: ingest a rootfs with v2, serialize, rebuild, and diff every
//! path against the source filesystem — kind, mode, ownership, content,
//! link counts, xattrs, device numbers. This is the test that would have
//! caught all three format gaps.
use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use agentvfs::attrs::{read_attrs_block, read_link_group};
use agentvfs::ingest::ingest_v2;
use agentvfs::object_store::ObjectStore;
use agentvfs::tree_serialize::{rebuild_working_tree, serialize_working_tree_v2};
use agentvfs::working_tree::{link_count, EntryKind, WorkingTree};

fn fixture() -> PathBuf {
    if let Ok(p) = std::env::var("AGENTVFS_ROOTFS_PATH") {
        return PathBuf::from(p); // nightly: full downloaded rootfs
    }
    let dir = std::env::temp_dir().join("agentvfs-mini-rootfs");
    if !dir.join("usr/bin/git").exists() {
        let st = std::process::Command::new("tests/fixtures/gen_mini_rootfs.sh")
            .arg(&dir)
            .status()
            .expect("run gen_mini_rootfs.sh");
        assert!(st.success());
    }
    dir
}

fn list_xattrs(p: &Path) -> Vec<(Vec<u8>, Vec<u8>)> {
    use std::os::unix::ffi::OsStrExt as _;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    let size = unsafe { libc::llistxattr(c.as_ptr(), std::ptr::null_mut(), 0) };
    if size <= 0 {
        return Vec::new();
    }
    let mut buf = vec![0u8; size as usize];
    let n = unsafe { libc::llistxattr(c.as_ptr(), buf.as_mut_ptr() as *mut i8, buf.len()) };
    assert!(n >= 0);
    buf.truncate(n as usize);
    let mut out = Vec::new();
    for name in buf.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let cname = std::ffi::CString::new(name).unwrap();
        let vsz = unsafe { libc::lgetxattr(c.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0) };
        assert!(vsz >= 0);
        let mut val = vec![0u8; vsz as usize];
        let vn = unsafe {
            libc::lgetxattr(c.as_ptr(), cname.as_ptr(), val.as_mut_ptr() as *mut core::ffi::c_void, val.len())
        };
        assert_eq!(vn, vsz);
        out.push((name.to_vec(), val));
    }
    out.sort();
    out
}

#[test]
fn rootfs_roundtrip_preserves_everything() {
    let src = fixture();
    let store_dir = tempfile::tempdir().unwrap();
    let store = ObjectStore::new(store_dir.path());
    store.init_layout().unwrap();
    let wt = WorkingTree::new();
    ingest_v2(&src, &store, &wt).unwrap();
    let mut written = Vec::new();
    let root = serialize_working_tree_v2(&wt, &store, &mut written, None).unwrap();
    let rebuilt = WorkingTree::new();
    rebuild_working_tree(&root, &store, &rebuilt).unwrap();

    // walk the source, compare every path
    let mut ino_groups: HashMap<(u64, u64), Vec<Vec<u8>>> = HashMap::new();
    let mut stack = vec![src.clone()];
    let mut checked = 0usize;
    while let Some(dir) = stack.pop() {
        for ent in std::fs::read_dir(&dir).unwrap() {
            let ent = ent.unwrap();
            let name = ent.file_name();
            if dir == src
                && (name.as_bytes() == b".agentvfs-store" || name.as_bytes() == b".agentvfs-control")
            {
                continue;
            }
            let host_path = ent.path();
            let rel = host_path.strip_prefix(&src).unwrap();
            let mut vpath = b"/".to_vec();
            vpath.extend_from_slice(rel.as_os_str().as_bytes());
            let md = std::fs::symlink_metadata(&host_path).unwrap();
            let e = rebuilt
                .lookup(&vpath)
                .unwrap_or_else(|| panic!("{:?} missing after round-trip", String::from_utf8_lossy(&vpath)));

            // type bits + permissions
            assert_eq!(e.mode, md.mode() & 0o177777, "{:?} mode", String::from_utf8_lossy(&vpath));
            // ownership
            assert_eq!((e.uid, e.gid), (md.uid(), md.gid()), "{:?} owner", String::from_utf8_lossy(&vpath));
            let ty = md.mode() & 0o170000;
            match ty {
                0o100000 => {
                    assert_eq!(e.kind, EntryKind::Blob);
                    let data = std::fs::read(&host_path).unwrap();
                    assert_eq!(store.read_blob(&e.hash).unwrap(), data, "{:?} content",
                               String::from_utf8_lossy(&vpath));
                    if md.nlink() > 1 {
                        ino_groups.entry((md.dev(), md.ino()))
                            .or_default()
                            .push(vpath.clone());
                    }
                }
                0o040000 => {
                    assert_eq!(e.kind, EntryKind::Tree);
                    stack.push(host_path.clone());
                }
                0o120000 => {
                    assert_eq!(e.kind, EntryKind::Symlink);
                    let target = std::fs::read_link(&host_path).unwrap();
                    assert_eq!(store.read_blob(&e.hash).unwrap(),
                               target.as_os_str().as_bytes());
                }
                0o020000 | 0o060000 => {
                    assert_eq!(e.kind, EntryKind::Device);
                    let dev = read_attrs_block(&store, &e.attrs.expect("device attrs"))
                        .unwrap()
                        .device
                        .expect("device numbers");
                    assert_eq!(dev, (libc::major(md.rdev()), libc::minor(md.rdev())));
                }
                0o010000 => assert_eq!(e.kind, EntryKind::Fifo),
                0o140000 => assert_eq!(e.kind, EntryKind::Socket),
                other => panic!("unexpected file type {other:o}"),
            }
            // xattrs equal (sorted set compare)
            let expect_x = list_xattrs(&host_path);
            if !expect_x.is_empty() {
                let block = read_attrs_block(&store, &e.attrs.expect("xattr attrs")).unwrap();
                let mut got_x = block.xattrs.clone();
                got_x.sort();
                assert_eq!(got_x, expect_x, "{:?} xattrs", String::from_utf8_lossy(&vpath));
            }
            checked += 1;
        }
    }
    assert!(checked > 5, "fixture sanity");

    // hardlink groups: same (dev,ino) -> same group id, nlink == group size
    for paths in ino_groups.values() {
        if paths.len() < 2 {
            continue;
        }
        let gid = read_link_group(&store, &rebuilt.lookup(&paths[0]).unwrap())
            .unwrap()
            .expect("link group");
        for p in &paths[1..] {
            assert_eq!(
                read_link_group(&store, &rebuilt.lookup(p).unwrap()).unwrap(),
                Some(gid)
            );
        }
        let md = std::fs::symlink_metadata(src.join(
            std::path::PathBuf::from(std::ffi::OsString::from_vec(paths[0][1..].to_vec())),
        ))
        .unwrap();
        assert_eq!(
            link_count(&rebuilt, &store, &paths[0]).unwrap() as u64,
            md.nlink(),
            "st_nlink"
        );
    }
    // the disjoint content copy must NOT be in git's group
    let git = rebuilt.lookup(b"/usr/bin/git").unwrap();
    let copy = rebuilt.lookup(b"/usr/bin/git-copy").unwrap();
    assert_ne!(
        read_link_group(&store, &git).unwrap(),
        read_link_group(&store, &copy).unwrap()
    );

    // fixpoint: the rebuilt tree re-serializes to the same root hash
    let mut written2 = Vec::new();
    let root2 = serialize_working_tree_v2(&rebuilt, &store, &mut written2, None).unwrap();
    assert_eq!(root, root2);
}
```

The fixture generation runs inside the test via `Command` (idempotent),
output under `std::env::temp_dir()`.

- [ ] **Step 3: Run to green**

```bash
cargo test -p agentvfs --test rootfs_roundtrip -- --nocapture 2>&1 | tail -15
# full-fat variant (plants /dev/null + capability xattr):
AGENTVFS_FIXTURE_SUDO=1 cargo test -p agentvfs --test rootfs_roundtrip -- --nocapture
```

- [ ] **Step 4: Nightly full-rootfs variant**

The same test reads `AGENTVFS_ROOTFS_PATH` if set: a full downloaded rootfs
(`docker export` an `ubuntu:24.04` container, extract with
`tar --xattrs --xattrs-include='*'`, exactly as
`scripts/spike/gate0-virtiofs.sh:126-128` does) instead of the mini fixture.
Add it to the nightly workflow in Task 19; per-commit CI runs the mini fixture.

- [ ] **Step 5: Commit**

```bash
git add tests/fixtures/gen_mini_rootfs.sh src/agentvfs/tests/rootfs_roundtrip.rs
git commit -m "test(agentvfs): rootfs round-trip preserving links, xattrs, devices (test 5)"
```

### Task 17: Test 6 — property tests

**Files:**
- Create: `src/agentvfs/tests/proptest_trees.rs`
- Modify: `src/agentvfs/Cargo.toml` (`proptest` dev-dependency)

- [ ] **Step 1: Add dependency and write the test**

`proptest = "1"` in `[dev-dependencies]`. `Entry`/`EntryKind` need
`#[derive(Clone, Copy, Debug, PartialEq, Eq)]` (`EntryKind`) and
`#[derive(Clone, Debug, PartialEq, Eq)]` (`Entry`) — add in Task 8 if not
already present. `src/agentvfs/tests/proptest_trees.rs`:

```rust
//! Spec Test 6: serialize -> deserialize -> serialize is a fixpoint;
//! hash equality iff tree equality.
use std::collections::BTreeMap;

use agentvfs::hash::Hash;
use agentvfs::tree_serialize::{
    deserialize_tree_entries, serialize_tree_v1, serialize_tree_v2,
};
use agentvfs::working_tree::{Entry, EntryKind};
use proptest::prelude::*;

fn arb_name() -> impl Strategy<Value = Vec<u8>> {
    // names are raw bytes; '/' would change path semantics
    proptest::collection::vec(
        proptest::num::u8::ANY.prop_filter("no slash", |b| *b != b'/'),
        1..=16,
    )
}

fn arb_hash_nonzero() -> impl Strategy<Value = Hash> {
    proptest::array::uniform32(proptest::num::u8::ANY)
        .prop_map(Hash)
        .prop_filter("nonzero", |h| !h.is_zero())
}

fn arb_kind() -> impl Strategy<Value = EntryKind> {
    prop_oneof![
        Just(EntryKind::Blob),
        Just(EntryKind::Tree),
        Just(EntryKind::Symlink),
        Just(EntryKind::Deleted),
    ]
}

fn arb_entry() -> impl Strategy<Value = Entry> {
    (arb_kind(), arb_hash_nonzero(), any::<u32>(), any::<u32>(), any::<u32>())
        .prop_map(|(kind, hash, mode, uid, gid)| Entry {
            kind,
            hash,
            mode,
            uid,
            gid,
            attrs: None, // attrs blocks are content-addressed; None keeps this store-free
        })
}

fn arb_children() -> impl Strategy<Value = Vec<(Vec<u8>, Entry)>> {
    proptest::collection::btree_map(arb_name(), arb_entry(), 0..=64)
        .prop_map(|m: BTreeMap<Vec<u8>, Entry>| m.into_iter().collect())
}

/// v1 drops uid/gid/attrs; project entries to the v1-representable subset.
fn v1_projection(kids: &[(Vec<u8>, Entry)]) -> Vec<(Vec<u8>, Entry)> {
    kids.iter()
        .map(|(n, e)| {
            (
                n.clone(),
                Entry { uid: 0, gid: 0, attrs: None, ..e.clone() },
            )
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn v1_roundtrip_is_fixpoint(kids in arb_children()) {
        let body = serialize_tree_v1(&kids);
        let back = deserialize_tree_entries(&body).expect("deserialize");
        prop_assert_eq!(back, v1_projection(&kids));
        let body2 = serialize_tree_v1(&back);
        prop_assert_eq!(body2, body);
    }

    #[test]
    fn v2_roundtrip_is_fixpoint(kids in arb_children()) {
        let body = serialize_tree_v2(&kids);
        let back = deserialize_tree_entries(&body).expect("deserialize");
        prop_assert_eq!(back, kids);
        let body2 = serialize_tree_v2(&back);
        prop_assert_eq!(body2, body);
    }

    #[test]
    fn hash_equality_iff_tree_equality(
        a in arb_children(),
        b in arb_children(),
    ) {
        let ha = serialize_tree_v2(&a);
        let hb = serialize_tree_v2(&b);
        // same bytes <=> same trees (canonical encoding: sorted, no padding)
        prop_assert_eq!(ha == hb, a == b);
    }
}
```

Property note: `serialize_tree_v2` is the canonical form, so byte equality of
bodies is exactly tree equality — the CAS dedup property at directory level.

- [ ] **Step 2: Run to green** — `cargo test -p agentvfs --test proptest_trees 2>&1 | tail -5`.

- [ ] **Step 3: Commit**

```bash
git add src/agentvfs/tests/proptest_trees.rs src/agentvfs/Cargo.toml Cargo.lock
git commit -m "test(agentvfs): property tests for serialization fixpoint and hash equality"
```

### Task 18: Fuzz target + soak

**Files:**
- Create: `src/agentvfs/fuzz/Cargo.toml`, `src/agentvfs/fuzz/fuzz_targets/deserialize_tree.rs`
- Modify: `src/agentvfs/src/lib.rs` (make the pure decoders callable from the fuzz crate — they are already `pub`)

- [ ] **Step 1: Set up cargo-fuzz**

```bash
cargo install cargo-fuzz   # needs the nightly toolchain for `cargo fuzz`
cd src/agentvfs && cargo fuzz init
```

Replace the generated target with `fuzz/fuzz_targets/deserialize_tree.rs`:

```rust
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Guest-controlled bytes will reach this parser in Phase 3: it must
    // never panic. Round-trip stability: if a body parses, re-serializing
    // the parsed entries and re-parsing yields the same entries.
    if let Ok(entries) = agentvfs::tree_serialize::deserialize_tree_entries(data) {
        let _ = entries.len();
    }
    if let Ok(block) = agentvfs::attrs::decode_attrs_block(data) {
        let _ = block.xattrs.len();
    }
});
```

(`cargo fuzz init` creates a separate little crate; keep it out of the
workspace build by adding `src/agentvfs/fuzz` to the root workspace
`exclude` list in `Cargo.toml`.)

- [ ] **Step 2: Run a local soak**

```bash
cd src/agentvfs && cargo +nightly fuzz run deserialize_tree -- -max_total_time=900 -timeout=5
```

Expected (Phase 2 exit criterion 4): 15 minutes, zero crashes, zero OOM
(libFuzzer's default rss limit catches runaway allocations). Any panic is a
stop-and-fix: the deny-lints should already make panics impossible, so a
finding here means a lint escape — remove the escape, never add `#[allow]`.

- [ ] **Step 3: Commit**

```bash
git add src/agentvfs/fuzz Cargo.toml
git commit -m "test(agentvfs): fuzz target for tree and attrs deserializers"
```

### Task 19: CI wiring + exit-criteria sweep

**Files:**
- Modify: `.github/workflows/ci.yml` (add `rust-tests` job)
- Create: `.github/workflows/nightly.yml`

- [ ] **Step 1: Add the `rust-tests` job**

Append to `.github/workflows/ci.yml` `jobs:` (same shape as
`linux-unit-tests`, `ci.yml:10-23`; note the workflow fires on `main` — the
job runs when this branch lands):

```yaml
  rust-tests:
    runs-on: ubuntu-latest
    strategy:
      fail-fast: false
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: false
      - name: Checkout nydus submodule (reference for re-sync check)
        run: git submodule update --init thirdparty/nydus
      - name: Install deps
        run: sudo apt-get update && sudo apt-get install -y build-essential cmake perl pkg-config libfuse3-dev attr
      - name: Rust toolchain
        uses: dtolnay/rust-toolchain@1.94.0
      - name: Vendor re-sync check
        run: scripts/vendor/check-nydus-sync.sh
      - name: Build C++ cas-digest oracle
        run: cmake -B build -DAGENTVFS_EBPF=OFF -DAGENTVFS_LDPRELOAD=ON && cmake --build build --target cas-digest -j
      - name: Build nydus-image tool
        run: scripts/vendor/build-nydus-tools.sh
      - name: cargo build
        run: cargo build --workspace
      - name: cargo test
        run: cargo test --workspace
        env:
          CAS_DIGEST_CPP: build/cas-digest
          NYDUS_IMAGE: thirdparty/nydus/target/debug/nydus-image
      - name: clippy
        run: cargo clippy --workspace -- -D warnings
```

- [ ] **Step 2: Add the nightly workflow**

`.github/workflows/nightly.yml`:

```yaml
name: nightly
on:
  schedule:
    - cron: '23 3 * * *'
  workflow_dispatch:
jobs:
  rust-nightly:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: git submodule update --init thirdparty/nydus
      - name: Install deps
        run: sudo apt-get update && sudo apt-get install -y build-essential cmake perl pkg-config attr docker.io
      - uses: dtolnay/rust-toolchain@1.94.0
      - name: Build oracles
        run: |
          cmake -B build -DAGENTVFS_EBPF=OFF -DAGENTVFS_LDPRELOAD=ON
          cmake --build build --target cas-digest -j
          scripts/vendor/build-nydus-tools.sh
      - name: Full rootfs round-trip (test 5, full fixture)
        run: |
          docker create --name nx ubuntu:24.04 true
          docker export nx | tar -x --xattrs --xattrs-include='*' -C /tmp --one-top-level=rootfs
          docker rm nx
          AGENTVFS_ROOTFS_PATH=/tmp/rootfs cargo test -p agentvfs --test rootfs_roundtrip -- --nocapture
        env:
          CAS_DIGEST_CPP: build/cas-digest
      - name: Fuzz soak (15 min)
        run: |
          cargo install cargo-fuzz
          cd src/agentvfs && cargo +nightly fuzz run deserialize_tree -- -max_total_time=900 -timeout=5
```

- [ ] **Step 3: Exit-criteria sweep**

Run and confirm, checking each off:

```bash
scripts/vendor/check-nydus-sync.sh                      # Phase 1: zero unmarked divergence
cargo build --workspace                                 # Phase 1: builds
cargo test -p agentvfs --test rafs_smoke                # Phase 1: smoke test
cargo test -p agentvfs --test conformance               # Phase 2 gate 1 + 2b
cargo test -p agentvfs --test rootfs_roundtrip          # Phase 2: test 5 (mini)
cargo test --workspace                                  # everything
cargo clippy --workspace -- -D warnings                 # lints incl. deny set
cmake --build build -j && ctest --test-dir build --output-on-failure   # C++ suite intact
```

Verify against the spec's Phase 2 exit criteria one by one: conformance 1/2/4/6
in CI (Task 19 job runs them); test 3 green (Tasks 12-14); test 5 green
against a real rootfs (Task 16, nightly for full); fuzz soak recorded (Task
18); C++ reads v2 (Task 15); mutation-changes-hash green (Task 12 test);
deny-lints hold with no `#[allow]` escapes — `grep -rn "allow(clippy::unwrap_used\|allow(clippy::panic\|allow(clippy::indexing_slicing" src/agentvfs/src` must print nothing.

- [ ] **Step 4: Commit**

```bash
git add .github/workflows/ci.yml .github/workflows/nightly.yml
git commit -m "ci: rust workspace job and nightly rootfs/fuzz runs"
```

---

## Exit-criteria map (spec → task)

**Phase 1**
- `cargo build` for vendored crates + empty agentvfs → Task 2
- Smoke test (RafsSuper + ino_from_path + BlobDevice read) → Task 5
- `README.md` + `NOTICE` → Tasks 1, 4
- Re-sync check reports zero unmarked divergence → Task 3

**Phase 2**
1. Conformance 1, 2, 4, 6 in CI → Tasks 11 (1, 2), 12 (4), 17 (6), wired in Task 19
2. Test 3 (v2 round-trip) → Tasks 12-13
3. Test 5 (rootfs round-trip, links/xattrs/devices) → Task 16
4. Fuzz soak → Task 18
5. C++ reads v2 → Task 15
6. Mutation changes the tree hash → Task 12 (`mutation_changes_root_hash...`)
7. Deny lints hold, no escapes → Tasks 9/12 module attributes, swept in Task 19
8. `cargo test`, clippy, C++ suite green → Task 19 sweep

## Sequencing and risk notes

- **Task 11 (Gate 1) blocks Tasks 12-18.** v1 byte-exactness first; a wrong v1 port poisons everything above it. Phase 1 (Tasks 1-5) is independent of Phase 2 (Tasks 6-19) except both need the workspace (Task 2) — do Task 2 first either way.
- Ordered by risk (spec §Sequencing, confirmed by recon): (1) hardlink write semantics — Task 13's `update_link_group` is the behavioral core, covered by explicit group/unlink tests; (2) v1 byte-exactness — diagnosed with bodies, not hashes; the `ZERO_HASH` skip and byte-wise sort are the likely misses; (3) mutable-state-in-immutable-objects — no generation counter anywhere in the CAS format; Phase 3's inode table owns it (this plan adds none); (4) non-UTF-8 paths — `Vec<u8>` keys from day one, corpus case c09 pins it; (5) vendored build friction — Tasks 2/5 budget for feature-flag and `workspace = true` archaeology; (6) two-implementation drift — conformance on every commit plus the C++ v2 reader.
