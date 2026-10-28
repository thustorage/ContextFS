# Vendored Nydus sources

- Upstream: https://github.com/dragonflyoss/nydus
- Upstream commit: e3190057422fee17f594bb3a5c10741b45dac6ce (2026-07-26)
- Copied: 2026-07-28 into the AgentVFS tree, per docs/explore.md rev 2 vendoring policy.
  nydusd/ added 2026-07-29 per revision 3 (Phase 3: one daemon, no new binary).
- Crates: api, utils, rafs, storage, service, upgrade, nydusd.
  `upgrade` is vendored in addition to the five listed in the design spec because
  `service/Cargo.toml` has a hard path dependency on it.
  `nydusd/` is the daemon: the upstream `src/bin/nydusd/` sources (`main.rs`,
  `virtiofs.rs`, `api_server_glue.rs`) plus the upstream root-package files they
  import as `nydus::` (`src/lib.rs`, `src/logger.rs`, `src/signal.rs`,
  `build.rs`). Its `[lib] name = "nydus"` keeps the `use nydus::...` lines
  unmodified. `nydusd/Cargo.toml` is an original, trimmed-down manifest (no
  upstream counterpart), with dependency versions pinned to the upstream
  Cargo.lock.
- Not vendored: builder (base images are built with the upstream `nydus-image`
  binary, see scripts/vendor/build-nydus-tools.sh), clib, nydusctl, and the rest
  of the root `nydus-rs` package. The upstream test
  tree is exposed only through the explicit `tests` symlink used by
  the vendored crates' own fixture-backed unit tests; it is not copied or used
  by the library build.

## Rules

1. SPDX headers and copyright lines are preserved verbatim. Do not reformat.
2. Local changes only inside marked blocks:
   `// === AGENTVFS LOCAL CHANGE BEGIN: <reason> ===` ...
   `// === AGENTVFS LOCAL CHANGE END ===`
   (TOML manifests use `#`-comment markers; the sync checker accepts both.)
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
- nydusd/ sources are Apache-2.0 OR BSD-3-Clause, the license of the upstream
  root package they were copied from (root Cargo.toml `license` field).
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

### AgentVfs backend (Phase 3, 2026-07-29)

- `service/src/lib.rs`: `FsBackendType::AgentVfs` enum variant (appended last
  so Versionize variant indices are unchanged) plus its `FromStr` arm
  (`"agentvfs"`). `Display` is the derived `{:?}` format, unchanged.
- `service/src/fs_service.rs`: a `FsBackendType::AgentVfs` arm in
  `FsBackendCollection::add` (config washed like Rafs) and in
  `fs_backend_factory`: the mount config JSON is parsed twice from the same
  document — `ConfigV2` (ignores the `"agentvfs"` side key) and
  `agentvfs::AgentVfsConfigDoc` (reads only that key) — then
  `AgentVfs::new(&doc.agentvfs, config, cmd.source)`.
- `service/src/fusedev.rs`: `create_vfs_backend` AgentVfs arm — like
  passthroughfs, `no_open`/`no_opendir` are false (the backend is writable and
  keeps per-handle staged writes) and `killpriv_v2` is on (HANDLE_KILLPRIV is
  advertised by the backend).
- `service/Cargo.toml`: path dependency on the `agentvfs` crate
  (`../../../agentvfs`). Direction nydus-service -> agentvfs ->
  {nydus-rafs, nydus-storage, nydus-api}: no cycle.
- `nydusd/src/main.rs`: two marked changes.
  1. `#![deny(warnings)]` relaxed to `#![warn(warnings)]`: the pinned code
     trips warnings on the newer rustc (the `nydus_storage::cache::CasMgr`
     import is unused with `dedup` trimmed off; an `unused_mut` under clap 4).
     Warnings stay visible, they are no longer fatal.
  2. "AgentVfs backend selection" in `process_fs_service`: a `--bootstrap`
     config document that carries the `"agentvfs"` side key mounts the
     AgentVfs backend instead of Rafs. No new CLI flag; the invocation is
     `nydusd virtiofs --sock S --config C --bootstrap B` with the key in C.
- nydusd feature trims relative to the upstream root package (all off by
  default, declared but disabled): storage backends registry/oss/s3/
  http-proxy/dragonfly-proxy dropped, localfs (via nydus-rafs) + localdisk
  kept; `dedup` off (drops rusqlite); `block-nbd`/`block-uffd` off; `virtiofs`
  on by default. `fuse` subcommand support stays (nydus-service default
  features), matching upstream.

### AgentVfs control verbs (Phase 5, 2026-07-30)

- `api/src/http.rs`: `ApiRequest` variants `AgentVfsCheckpoint`,
  `AgentVfsRollback(String, bool, bool)` (root hex, include_delta,
  include_rb_pack — the current shape, see the rb-pack opt-out section
  below), `AgentVfsBranchCreate(String,
  Option<String>)` (name, optional from-root hex), `AgentVfsBranchSelect(String)`,
  `AgentVfsStatus`; `ApiResponsePayload::AgentVfsInfo(String)` (the JSON
  response body of all five verbs); `HttpError::AgentVfsControl(ApiError)`.
- `api/src/http_endpoint_v2.rs`: five `EndpointHandler` impls
  (`AgentVfsCheckpointHandlerV2`, `AgentVfsRollbackHandlerV2`,
  `AgentVfsBranchCreateHandlerV2`, `AgentVfsBranchSelectHandlerV2`,
  `AgentVfsStatusHandlerV2`) plus their request-body serde structs, an
  `AgentVfsInfo` arm in this file's `convert_to_response`, and the
  request-parsing unit-test module `agentvfs_tests`.
- `api/src/http_handler.rs`: the five `/api/v2/agentvfs/*` routes in the
  `HTTP_ROUTES` v2 section, their handler imports, and their assertions in
  `test_http_api_routes_v2`.
- `service/src/fs_service.rs`: `agentvfs_api_{checkpoint, rollback,
  branch_create, branch_select, status}` helpers — `backend_from_mountpoint("/")`
  + `downcast_ref::<AgentVfs>()` (the `export_backend_info`/`Rafs` precedent;
  `Unsupported`/501 when the mounted backend is not AgentVfs), crate-method
  call, JSON response body. Error mapping: raw ENOENT / `NotFound` /
  `InvalidInput` -> `UnexpectedEvent` (400), malformed hex -> `UnexpectedEvent`
  (400), other io errors -> `Other` (500). Re-exported from
  `service/src/lib.rs` (the fs_service re-export marked block).
- `nydusd/src/api_server_glue.rs`: `process_request` dispatch arms and five
  thin `ApiServer` methods wrapping the nydus-service helpers'
  `ApiResult<String>` in `ApiResponsePayload::AgentVfsInfo`. nydusd gains no
  direct agentvfs dependency.

### AgentVfs device state (Phase 6, 2026-07-30)

- `service/src/fs_service.rs`: `agentvfs_device_state_{save, load}` helpers —
  `Vfs::get_rootfs("/")` + `downcast_ref::<AgentVfs>()` (the Phase 5
  `with_agentvfs_root` precedent adapted to the raw `Arc<Vfs>` the virtio-fs
  backend handler holds; `Unsupported` io error when the mounted backend is
  not AgentVfs). SAVE: `flush_all_dirty()` -> `commit()` -> `save_state()` ->
  `file.write_all(&blob)` (flush, commit, then save — the blob's root is the
  ref commit just advanced). LOAD: `read_to_end` -> `restore_state(&blob)`.
  Re-exported from `service/src/lib.rs` (the fs_service re-export marked
  block). nydusd gains no direct agentvfs dependency.
- `nydusd/src/virtiofs.rs`: vhost-user `DEVICE_STATE` support.
  1. `protocol_features()` advertises `DEVICE_STATE` in addition to
     `MQ | BACKEND_REQ` (a marked block replacing the upstream tail
     expression, same pattern as main.rs's deny(warnings) block) — QEMU's
     `vuf_check_migration_support` fails the save without it.
  2. `VhostUserFsBackendHandler::new` stashes an `Arc<Vfs>` clone (in the new
     `device_state: DeviceStateTransfer` field) before `vfs` moves into
     `Server::new`.
  3. `backend` is `Arc<Mutex<VhostUserFsBackend>>` (a marked block replacing
     the bare-`Mutex` field declaration and its initializer; `Arc<Mutex<_>>`
     derefs like the bare Mutex, so no other use site changes) so the spawned
     transfer thread can hold the in-flight-FUSE drain mutex across the
     transfer.
  4. `set_device_state_fd` validates `phase == STOPPED`, then spawns the
     transfer thread and returns `Ok(None)` immediately (QEMU does not touch
     the pipe until the reply lands; transfer I/O on the request thread
     deadlocks). The thread holds the backend drain mutex while running
     `agentvfs_device_state_save` (SAVE) or `agentvfs_device_state_load`
     (LOAD, reads to EOF) and drops the pipe file afterwards (SAVE EOF);
     the JoinHandle is recorded in `device_state.outcome`.
  5. `check_device_state` joins the recorded thread and reports pass/fail
     (`Err` when no transfer was recorded, defensively). The daemon's
     `Arc<RwLock<VhostUserFsBackendHandler>>` blanket impl forwards both
     calls — no other wiring.
  6. Dirty-page logging handshake (Gate 6 run: QEMU 8.2.2 refuses any
     migration of a vhost-user device without it — "vhost-user backend
     lacks VHOST_USER_PROTOCOL_F_LOG_SHMFD feature", behind it "vhost
     lacks VHOST_F_LOG_ALL feature"): `protocol_features()` also
     advertises `LOG_SHMFD`; `features()` adds bit 26 (the new
     `VHOST_F_LOG_ALL` const, linux/vhost.h); guest memory is
     `GuestMemoryMmap<BitmapMmapRegion>` (the crate's replaceable mmap'd
     dirty bitmap — the unit bitmap `()` panics in `replace()` once
     LOG_SHMFD is set) threaded through the new `AgentVfsMmap` /
     `AgentVfsGuestMem` aliases: the `mem` field, `process_queue`'s
     vring-state and `avail_chains` types, `type Bitmap`, `type Vring =
     VringMutex<AgentVfsGuestMem>`, `handle_event`/`update_memory`
     signatures. `GuestMemoryMmap::new()` at the daemon construction is
     unchanged (inference pins the bitmap type from `GM<S::Bitmap>`).
     Type-level only; `Server`/`process_queue` logic untouched.

### Registry backend re-enabled (Phase 8, 2026-07-31)

- `nydusd/Cargo.toml`: `backend-registry` added to the `nydus-storage`
  features (marked block). The original manifest trim dropped all remote
  backends; Phase 8 serves the RAFS blob from an OCI registry through a
  Dragonfly dfdaemon proxy (`RegistryConfig` + `ProxyConfig.url`), so the
  registry backend — and only it — returns. Source files untouched; the
  feature gate compiles in the vendored `storage/src/backend/registry.rs`
  and the factory match arm in `storage/src/factory.rs`.

### Cooperative uffd registration (Phase 9d, 2026-08-02)

- `nydusd/src/virtiofs.rs`: the unregistered-mapper hazard fix for
  uffd-served restores (the fs backend maps guest RAM through its own
  mem-table VMAs, which the VMM's uffd registration does not cover).
  When the `AGENTVFS_MEMSERVE_SOCK` env key names a `memsnap serve
  --firecracker --backend-sock` socket, `update_memory` (SET_MEM_TABLE —
  before any SET_VRING_ENABLE(1)) creates the daemon's OWN uffd via
  /dev/userfaultfd, registers every mem-table VMA with it in missing
  mode, and sends the fd plus Firecracker-shaped region descriptors
  (`base_host_virt_addr`, `size`, memfd `offset`) to the handler in one
  SCM_RIGHTS sendmsg. Key absent: completely inert. Key set but any step
  failing: the daemon exits with a clear error — a silently unregistered
  backend is the hazard. Marked blocks: the registration helper +
  keep-alive struct + sendmsg helper + unit test, the
  `VhostUserFsBackendHandler.memserve_reg` field and its initializer, and
  the `update_memory` hook.


### virtio-fs DAX backend (Phase 13, 2026-08-13)

- `nydusd/src/virtiofs.rs`: DAX enablement for the AgentVfs backend
  (marked blocks). `AgentVfsFsCacheReqHandler` implements fuse-backend-rs's
  `FsCacheReqHandler` by forwarding map/unmap as vhost-user SHMEM_MAP /
  SHMEM_UNMAP backend requests (vendored `vhost` 0.15.0 patch, see
  `src/vendor/rust-vmm/`); `VhostUserFsBackend.vu_req` became
  `Arc<Mutex<Option<Backend>>>` so the per-request handler can clone the
  channel; `protocol_features()` advertises `SHMEM` only when the mounted
  AgentVfs has DAX enabled (detected by downcasting the rootfs);
  `handle_message` receives the handler instead of `None` on the DAX path.
  One `info!` per map/unmap + atomic counters exist so the gate can prove
  lifecycle and assert zero live mappings at checkpoint time.
- `storage/src/cache/mod.rs`: re-export `filecache::BLOB_DATA_FILE_SUFFIX`
  so the AgentVfs DAX path can name blobcache data files (marked block).

### virtio-fs notify channel (p118, 2026-10-17)

- `nydusd/src/virtiofs.rs`: the device-initiated invalidation push
  channel (marked blocks, "p118 notify-channel"). `process_queue`'s
  intercept parks the guest's long-lived LISTEN requests (vendor opcode
  `AgentvfsNotifyListen = 0x41470002`, hiprio queue) BEFORE the
  `Server::handle_message` call — no reply is sent, the chain is parked
  in the `NotifyChannel` (a `Mutex`'d `VecDeque`, pending batches capped
  at 64 with the INVALIDATE_ALL coalesce-on-overflow escape). The parked
  LISTEN pool is capped at the protocol's four; an excess request is
  completed immediately with `-EMFILE`, never parked, and charged no
  apply-ack debt. Replies complete later through the per-queue `OnceLock`
  vring stash (the p12 save-drain mechanism, queue 0):
  `VirtioFsWriter::new(mem, chain)` + `add_used` + `signal_used_queue`
  under the vring-0 guard. The DESTROY opcode arm drains every parked
  listen with `-ECONNABORTED`; teardown and device-state quiesce clear
  apply-ack debt rather than expecting a repost that will never come. The
  device-state transfer pauses push-driven completions for its window
  (and the save drain releases each queue's guard before taking the
  next, so the DESTROY teardown cannot cycle against it). The
  `NotifySinkAdapter` installs into the mounted AgentVfs (`install_
  notify_sink`, the DAX-handler layering) so the swap paths can push
  batches; the `agentvfs::notify` crate owns the batch type and the
  wire encoder (`NotifyListenIn` / `NotifyBatchHeader` /
  `NotifyRecordHeader`, marked blocks in
  `rust-vmm/fuse-backend-rs/src/abi/fuse_abi_linux.rs`, plus
  `AGENTVFS_NOTIFY = 1<<41` / `FsOptions::AGENTVFS_NOTIFY`). Opt-in via
  `AGENTVFS_NOTIFY=1` (default OFF; the INIT bit is advertised only
  then). Unit tests live in the `notify_tests` module (fake-sink park/
  complete/coalesce/teardown over chain-free cores).

### Rollback rb-pack opt-out (2026-10-24)

- `api/src/http.rs`: `ApiRequest::AgentVfsRollback` grew a third field —
  `(root hex, include_delta, include_rb_pack)`. The request body gains
  `include_rb_pack`, serde-defaulted ON, so old clients (no field, or the
  old two-arm payloads) are byte-identical; it is meaningless without
  `include_delta` (the no-delta rollback never packs).
- `api/src/http_endpoint_v2.rs`: `AgentVfsRollbackCmd.include_rb_pack`
  (`#[serde(default = "agentvfs_default_true")]`) and the handler
  pass-through; the rollback capture tests pin the default shape,
  include_delta-defaults-pack-on, and the explicit-false fast path (the
  pre-existing unary capture pattern also mismatched the variant arity —
  fixed in the same marked block).
- `nydusd/src/api_server_glue.rs`: the dispatch arm and
  `ApiServer::agentvfs_rollback` carry the third bool.
- `service/src/fs_service.rs`: `agentvfs_api_rollback(fs, root,
  include_delta, include_rb_pack)` calls the new
  `AgentVfs::rollback_with_delta_opts(root, include_rb_pack)`; false skips
  the rb-pack assembly (no pack consumer on the fs harness) while the
  skip still withdraws a stale pack and `pack_manifest` reports the
  honest `rb_pack_present()` (false). Delta ops, open_rewound, the
  generation bump, and notify/ack are untouched. The verb-side core (the
  new method and the withdrawal semantics) lives in the agentvfs crate
  per rule 3; no other vendored surface changes.

### Unix API socket permissions (2026-10-27)

- `api/src/http_handler.rs`: `start_http_thread` binds in a private `0700`
  staging directory, sets the socket to `0600`, then atomically renames it to
  the requested path before starting the request loop. This avoids exposing a
  listening socket with the process umask's broader permissions and avoids
  chmod-by-path symlink races; the startup test checks the mode and staging
  cleanup on both success and publish failure. This is a file-permission
  boundary only, not an authentication or same-UID branch-isolation mechanism.
