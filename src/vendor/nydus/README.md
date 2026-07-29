# Vendored Nydus sources

- Upstream: https://github.com/dragonflyoss/nydus
- Upstream commit: e3190057422fee17f594bb3a5c10741b45dac6ce (2026-07-26)
- Copied: 2026-07-28 into the AgentVFS tree, per docs/explore.md rev 2 vendoring policy.
- Crates: api, utils, rafs, storage, service, upgrade.
  `upgrade` is vendored in addition to the five listed in the design spec because
  `service/Cargo.toml` has a hard path dependency on it.
- Not vendored: builder (base images are built with the upstream `nydus-image`
  binary, see scripts/vendor/build-nydus-tools.sh), clib, and the root
  `nydus-rs` package (nydusd/nydusctl/nydus-image binaries). The upstream test
  tree is exposed only through the explicit `tests` symlink used by
  the vendored crates' own fixture-backed unit tests; it is not copied or used
  by the library build.

## Rules

1. SPDX headers and copyright lines are preserved verbatim. Do not reformat.
2. Local changes only inside marked blocks:
   `// === AGENTVFS LOCAL CHANGE BEGIN: <reason> ===` ...
   `// === AGENTVFS LOCAL CHANGE END ===`
3. If a change can live in the agentvfs crate instead, it goes there.
4. thirdparty/nydus remains the upstream reference for diffing; nothing in src/
   may build against it. The sole path reference is the explicit `tests`
   fixture symlink used only while running the vendored crates' upstream tests.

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

- `service/src/fs_service.rs`: the fixture-backed backend-construction test
  uses the localfs backend and the pinned RAFS v6 texture instead of attempting
  to construct an OSS backend against the placeholder endpoint `test`.
  The change is test-only and wrapped in AGENTVFS LOCAL CHANGE markers.
- `utils/src/metrics.rs`: the two tests that mutate the global backend-metrics
  registry share a test-only mutex, preventing parallel execution from making
  their single-entry assertions flaky. The change is wrapped in local-change
  markers.
