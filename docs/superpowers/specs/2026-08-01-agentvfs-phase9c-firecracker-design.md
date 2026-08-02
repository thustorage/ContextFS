# AgentVFS Phase 9c: Firecracker — a virtio-fs Frontend Device (Track A)

- Status: **landed 2026-08-02 — GATE9C_PASS 44/44** (3 consecutive runs + 1
  independent verification, all green; regression suite: `cargo test -p
  agentvfs` 207/207, clippy clean, Firecracker vmm unit tests 56). The C1
  boot budget (≤1000 ms) failed the first harness run and was found
  miscalibrated — the miss is stamped, and the corrected ≤1500 ms was frozen
  before the counted runs (medians 1282–1294 ms). All other budgets frozen
  before the run and passing.
- Date: 2026-08-01
- Parent: `docs/explore.md` "Phase 9 — Optional: Firecracker, Kata, DAX,
  fscache" and revision 4, decision 8
- Builds on: Phase 3 (`impl FileSystem for AgentVfs` in nydusd), Phase 5
  (control plane), Phase 6 (backend device-state transfer), Gate 5/6 semantics

## Context

Decision 8 (explore.md, revision 4): file-granular
checkpoint/rollback/branch/restore is the goal; sandbox fork is its delivery
vehicle. Firecracker support therefore means **Track A — a virtio-fs frontend
device in the VMM — and explicitly not Track B** (block-level COW abandons the
file-granular claim and duplicates AgentENV).

The gap, verified: Firecracker has no virtio-fs frontend device
(`devices/virtio/` = balloon/block/mem/net/pmem/rng/vsock/vhost_user), so no
vhost-user fs backend — neither nydusd nor virtiofsd — can attach. The guest
side is free (stock Linux ships the virtio-fs driver; every AgentVFS gate
guest already mounts virtio-fs, against QEMU). The missing piece is entirely
one host-side device.

The working arrangement: `thirdparty/firecracker` submodule, fork remote
`https://github.com/Zhihaoi/firecracker.git`, branch `virtio-fs-device` at
`f1a227939` (v1.16.0-dev-542). The device is developed there as an
upstreamable change; `.gitmodules` is repointed to the fork only once the
fork carries code the gates need. The device is host-side only — stock guest
images, stock guest kernel driver.

## Verified facts (checked 2026-08-01 against `thirdparty/firecracker @ f1a227939`)

### Device infrastructure

- The `VirtioDevice` trait (`src/vmm/src/devices/virtio/device.rs:83-260`):
  feature negotiation, `const_device_type()`, `queues()`/`queue_events()`
  (1:1, in order), `interrupt_trigger()`, `config_as_bytes()` +
  `write_config()` (`read_config` has a default that slices and zero-fills),
  `activate()`/`deactivate()`, plus `MutEventSubscriber`.
- `VirtioDeviceType` (`device.rs:64-72`) gains one variant;
  `VIRTIO_ID_FS = 26` already exists in the bindgen output
  (`devices/virtio/generated/virtio_ids.rs:42`).
- MMIO transport (`devices/virtio/transport/mmio.rs`): device type at
  register `0x08`; `QueueNumMax` (`0x34`) returns 0 past the end of the
  `queues()` slice — this is how the guest enumerates the 1+N fs queues.
  Device config space lives at `0x100..0xfff`; the 38-byte fs config fits
  trivially. `MmioTransport.is_vhost_user` (mmio.rs:64) changes
  interrupt-status readback — must be threaded through, as vhost-user-blk
  does.
- Template: `devices/virtio/block/vhost_user/device.rs` — connects the
  backend socket at device-creation (API) time, negotiates, builds config
  space, and on `activate()` re-sends guest-acked features then calls
  `setup_backend(mem, queues, interrupt)`; **after activation the backend
  owns the queues and the VMM never touches them again**
  (`event_handler.rs` registers only the activation event). `_reset()`
  returns false.
- `setup_backend` (`devices/virtio/vhost_user.rs:397-466`) already accepts a
  multi-queue slice — fs passes `(0, hiprio, …), (1, req0, …), …`. Hiprio is
  vring index 0 everywhere, matching the guest driver and nydusd's backend.
- Queue geometry is fixed at construction: `num_request_queues` comes from
  the API config; `FIRECRACKER_MAX_QUEUE_SIZE = 256` (`queue.rs:20`).
- API flow for a new device (modeled on `/pmem` and `/drives`):
  swagger → `api_server/parsed_request.rs` → `request/fs.rs` →
  `VmmAction::InsertFsDevice` (`rpc_interface.rs`) → `VmResources` +
  `FsBuilder` (`vmm_config/fs.rs`) → `builder.rs` `attach_fs_devices` →
  `device_manager` `attach_boot_virtio_device`. The backend socket is
  connected at **API-call time**, so a dead backend path fails `PUT /fs`
  cleanly.
- Adding the enum variant breaks two exhaustive `match device_type()` sites
  at compile time: `device_manager/persist.rs:288` and
  `device_manager/pci_mngr.rs:363` — both need an explicit `Fs` arm.

### vhost-user frontend and DEVICE_STATE

- `VhostUserHandleBackend` (`devices/virtio/vhost_user.rs:64-163`) is a
  mockable facade over the `vhost` crate's `Frontend`, covering owner,
  features, protocol features, mem table, vring setup, config get/set —
  and nothing else.
- The pinned `vhost 0.17.0` crate (feature `vhost-user-frontend`,
  `src/vmm/Cargo.toml:52`) already has `SET_DEVICE_STATE_FD = 42`,
  `CHECK_DEVICE_STATE = 43`, `VhostUserProtocolFeatures::DEVICE_STATE`
  (bit 19), and `Frontend::set_device_state_fd(direction, phase, fd)` /
  `check_device_state()`. **No crate upgrade or patch is needed** — only two
  new facade methods (plus mocks).
- vhost-user devices cannot be snapshotted today, enforced at three layers:
  `Vmm::check_unsnapshottable_devices` (`lib.rs:437-460`, clean early
  error), `prepare_save()`/`Persist::save()` = `unimplemented!()`
  (`block/vhost_user/device.rs:242`, `persist.rs:33`), and
  `Persist::restore()` → `SnapshottingNotSupported`
  (`block/vhost_user/persist.rs:37-42`). A `VhostUserBlockState` sketch
  already exists (`persist.rs:16-26`).
- Snapshot files are bitcode-serialized serde structs
  (`SNAPSHOT_VERSION = 11.0.0`, `persist.rs:166`) — fds cannot be embedded;
  backend state must be read to bytes and carried in the device state
  struct. Adding state bumps the snapshot version.
- `GET_VRING_BASE` is not in the facade; `SET_VRING_ENABLE` is
  (`vhost_user.rs:141`). Clean quiesce for save: disable vrings, drain
  in-flight, then `SAVE`.
- Guest RAM must be fd-backed for `SET_MEM_TABLE`; `resources.rs:484-516`
  switches all guest memory to memfd/MAP_SHARED only when a **block** device
  is vhost-user — the fs device must join that check or activation fails
  with `VhostUserNoMemoryRegion` (`vhost_user.rs:371-376`).
- Seccomp needs no new rules (`connect`/`sendmsg`/`recvmsg`/`eventfd2`
  already allowed); the jailer never manages the backend.
- No `SET_BACKEND_REQ_FD` in the facade — no backend→frontend channel; not
  needed (virtio-fs has no notification queue anyway; invalidation is
  timeout-driven, Phase 0 Q2).
- Zero virtio-fs prior art in the tree (code, docs, tests, CHANGELOG).
- vhost-user-blk is MMIO-only and a "developer preview" feature; the fs
  device follows the same posture. PCI is out of scope.

### The backend half needs no changes

nydusd's `VhostUserFsBackend` already speaks the backend half of this exact
protocol — queue processing including hiprio, and Phase 6's
`set_device_state_fd`/`check_device_state` with an off-request-path transfer
thread. The same nydusd is driven today by cloud-hypervisor's Rust
vhost-user fs frontend (Kata `clh.go` wires that pair, verified in-tree in
explore.md's Kata section), which is the same device shape this spec adds to
Firecracker. QEMU's dirty-logging handshake (`LOG_SHMFD`/`VHOST_F_LOG_ALL`)
is a QEMU-migration requirement and is simply not negotiated here —
Firecracker snapshots guest RAM itself; backend quiesce is achieved by
vring disable + DEVICE_STATE `STOPPED`, not dirty logging.

### Upstream posture (recorded honestly)

Firecracker's FAQ advertises a deliberately minimal device model;
host-filesystem sharing is upstream issue #1180, open since 2019;
vhost-user-blk shipped as "developer preview". Upstreaming this device may
take long or never land. That is acceptable: the fork is host-side only,
guest images and drivers stay stock, and the submodule pin records exactly
what the gates ran. The fork is developed as an upstreamable change
regardless (tests, docs, developer-preview gating).

## Design

### The device: `devices/virtio/fs/`

`VhostUserFsImpl<T: VhostUserHandleBackend>`, modeled directly on
`block/vhost_user/device.rs`:

- **API config** (`vmm_config/fs.rs`): `FsDeviceConfig { fs_id, socket,
  tag, num_request_queues? }`. `tag` defaults to `fs_id`; request queues
  default to 1. New endpoint `PUT /fs/{id}` (modeled on `/pmem`, not bolted
  onto `/drives` — fs is a different device type).
- **Config space**: `{ tag: [u8; 36], num_request_queues: u16 le }`, built
  locally from the API config. The tag is a frontend property (QEMU takes
  it as a `-device` parameter; backends do not serve it), so unlike blk the
  device does **not** need the `CONFIG` protocol feature or `GET_CONFIG`.
  `write_config` logs and ignores, as virtio-blk does.
- **Features offered**: `VIRTIO_F_VERSION_1 | VIRTIO_RING_F_EVENT_IDX |
  PROTOCOL_FEATURES`.
- **Queues**: `1 + N` of size 256, hiprio at index 0. All queues — hiprio
  included — are handed to the backend through `setup_backend`; the
  frontend never parses FUSE frames, it only ferries vring buffers. nydusd
  already processes the hiprio queue.
- **Activation**: initialize queues → `set_features(guest-acked)` →
  `setup_backend(mem, queues, interrupt)` → `Activated`. `_reset()` returns
  false (vhost-user precedent). MMIO-only; `is_vhost_user=true` to the
  transport.
- **memfd check**: add the fs device to the vhost-user test in
  `resources.rs:484-516`.
- **Metrics**: one `VhostUserMetricsPerDevice` name per fs id, as blk does.

### Snapshot: two stages inside this phase

1. **Device first, snapshot explicitly unsupported.** Register the fs
   device in `check_unsnapshottable_devices` (clean early error) and return
   `SnapshottingNotSupported` from `Persist::restore`. No
   `unimplemented!()` panics.
2. **DEVICE_STATE.** Add `set_device_state_fd`/`check_device_state` to the
   facade (+ mocks). Save: `SET_VRING_ENABLE(0)` → drain →
   `set_device_state_fd(SAVE, STOPPED, fd)` → read the backend's state blob
   to bytes → embed in `FsDeviceState` (bitcode; bump `SNAPSHOT_VERSION`).
   Restore: reconnect socket → re-negotiate including `DEVICE_STATE` →
   `set_device_state_fd(LOAD, STOPPED, fd)` + `check_device_state()`
   **before** `set_vring_enable(1)` inside `setup_backend`. The blob content
   is the backend's business — nydusd's Phase 6 implementation (inode table
   verbatim with generations, id-keyed handle table, branch, root,
   mount_time) rides it unchanged.

### What stays exactly as-is

The nydusd backend, the AgentVFS crate, the apisock control verbs, the RAFS
base path, and every Gate 5/6 semantic. The entire phase is: one new
frontend device in our Firecracker fork, plus gate wiring. virtiofsd
compatibility comes free (same protocol, same frontend).

### Memory snapshots on Firecracker (recorded, not this phase)

Firecracker's mem file is raw guest RAM — simpler to chunk than QEMU's
migration stream (a new, easier `memsnap` parser), and
`persist.rs: MemBackendType::Uffd → guest_memory_from_uffd` is the
sanctioned external-uffd restore hook that 9b faked with ptrace injection
on QEMU. CAS-shaped memory and runtime COW on Firecracker are a follow-up
phase after Gate 9c, not part of it.

## Gate 9c

`scripts/gate9c-firecracker.sh`, 3 consecutive runs + 1 independent
verification, budgets frozen before the first counted run. The guest fixture
is the Gate 3/6 fixture; the backend is the same nydusd+AgentVFS build the
QEMU gates use; Firecracker is built from the submodule pin.

- **C1 — boot and read.** Guest root is the AgentVFS layer over the RAFS
  base via the new device: full-tree listing, hash oracle vs host
  originals, hardlinks/symlinks/FIFO/xattr checks (Gate 2/3 checks ported
  verbatim). Budget: boot-to-first-command ≤ 1000 ms (Firecracker boots far
  faster than QEMU; Gate 3's QEMU anchor is ~1.7 s).
- **C2 — mutation and durability.** Gate 4's ladder subset (metadata burst,
  executable replacement, archive extraction, sqlite integrity) plus
  SIGTERM-checkpoint restart consistency.
- **C3 — live control semantics.** Gate 5's checks verbatim: API
  checkpoint == SIGUSR1 root, zero MIXED observations past the staleness
  envelope (same 1.0 s timeouts, bound 3.0 s), atomic final state, branch
  create/select/status.
- **C4 — fork (memory + fs).** Firecracker snapshot with DEVICE_STATE:
  parent pause → snapshot (mem + vmstate + embedded backend blob) → parent
  survives → N=4 children restore with memory↔filesystem consistency (Gate
  6's held-fd == fresh-open == in-RAM bytes), branch isolation,
  child-failure isolation. Budgets: stop→last-child-verified ≤ 2500 ms
  (Gate 6 anchor 1713–1748 ms on QEMU); per-child
  resume-to-first-useful-work ≤ 500 ms (anchor 304–371 ms); physical bytes
  ≥ 2× below N independent sandboxes (anchor 3.7×).
- **Failure arms.** `PUT /fs` with a dead backend path fails the API call
  cleanly; snapshot attempted with a backend that didn't negotiate
  `DEVICE_STATE` fails cleanly (no panic, no torn state); backend kill -9
  mid-run fails I/O but not the VMM.

If C4 cannot be made to pass, that is exactly the failure condition the
gate table pre-declared for Track A on a new VMM; it does not reopen the
Track B decision (revision 4, decision 8).

## Risks / open questions

- **Quiesce without `GET_VRING_BASE`.** The facade lacks it; save relies on
  vring disable + backend-side drain (nydusd's transfer thread). If in-flight
  drain proves racy, add `GET_VRING_BASE` to the facade (crate has it).
- **Snapshot version policy.** Embedding `FsDeviceState` bumps
  `SNAPSHOT_VERSION`; on our fork this is free, upstream it is a review
  point. Recorded, accepted.
- **Queue sizing.** `FIRECRACKER_MAX_QUEUE_SIZE = 256` and one IRQ per
  device (hardcoded in `device_manager/mmio.rs`) are both fine for fs; more
  than a handful of request queues is not a goal.
- **Upstream rejection.** Possible (see posture above). The fork is then
  carried indefinitely — host-side only, no guest-visible divergence.
- **PCI.** Not supported (vhost-user precedent, MMIO-only). Kata-on-
  Firecracker uses MMIO; no consumer needs PCI.

## Implementation notes

**Stage 1 (landed 2026-08-01, uncommitted in the submodule working tree).**
The device landed as designed: `devices/virtio/fs/{mod,device,event_handler,
persist}.rs`, `vmm_config/fs.rs`, `api_server/request/fs.rs`, plus the listed
wiring. One design deviation: `FsBuilder` holds live devices
(BlockBuilder-style), not configs (PmemBuilder-style) — required so the
backend socket connects at API time and a dead backend fails `PUT /fs`
cleanly (Gate failure arm). Post-boot `InsertFsDevice` returns
`OperationNotSupportedPostBoot` (no hotplug; MMIO-only).
`cargo check --workspace`, 10 fs-scoped tests, clippy `-D warnings`, and
`cargo fmt --check` all green; the ~80 `cargo test -p vmm --lib` failures on
this host are environmental (tap EPERM, restricted KVM, metric globals) and
reproduce identically on pristine HEAD.

**Smoke (landed 2026-08-01): `scripts/spike/gate9c-firecracker-smoke.sh`.**
A Firecracker microVM boots with its root filesystem served by the vendored
nydusd (AgentVfs backend) over the new device; the script also does a QEMU
reference boot of the same image/backend/initramfs for a transport-parity
listing assertion (the device-isolating check) and a hard host-listing
match. Three findings the smoke caught, each recorded with its fix:

1. **MMIO transport lacked the virtio 1.2 SHM registers** (`SHM_SEL` 0xac,
   `SHM_LEN_LOW/HIGH` 0xb0/0xb4). Linux ≥ 6.10 (`virtio_mmio.c:
   vm_get_shm_region`) treats only `len == ~0` as "region does not exist";
   unknown-register reads returned 0, so the guest's virtiofs probe
   (`CONFIG_FUSE_DAX=y`) "found" a DAX window at addr=0 len=0 and aborted
   with -EBUSY. Fixed in `transport/mmio.rs` (13 lines: reads of 0xb0/0xb4
   return `!0`, writes to 0xac accepted and ignored — no Firecracker device
   exposes SHM regions). This is an upstream Firecracker gap no earlier
   device exercised; it is separately upstreamable.
2. **AgentVfs overlay readdir-merge dropped one entry per READDIRPLUS page
   boundary per cold-cache child** — under QEMU too, so not the device.
   Root cause: `opendir`'s `dir_snapshot` allocated child nodeids with
   `nlookup = 0` and nothing pinned them; the buffer-full path's transient
   ref+forget drained them to eviction, and the next paginated call
   silently skipped the entry (exactly the 4 files at page-boundary
   positions of the only 3 over-one-page dirs). Latent pre-7.5 (by-name
   re-resolution recreated evicted nodeids); exposed by the Jul 30 fixture
   refresh growing those dirs past one page. Fixed in the main repo
   (`vfs.rs` +22: open-handle pins for the opendir..releasedir lifetime;
   regression test; `cargo test -p agentvfs` 207/207, gate2 re-run 11/11).
3. **Harness lessons**: the tree's `.cargo/config.toml` redirects
   target-dir to `build/cargo_target` (build in a subshell `cd`, not
   `--manifest-path`); never launch nydusd inside `$( )` (inherited pipe
   blocks EOF); guest `poweroff -f` cannot stop Firecracker (no ACPI S5) —
   use `reboot -f` with `reboot=k`; Firecracker's own logger shares stdout
   with the serial console (pass `--log-path` to separate); serial printks
   can interleave mid-line into listing dumps (stripped by
   `extract_listing`).

Untested device surface, recorded for the gate harness: `num_request_queues
> 1`, multiple fs devices, release/seccomp build, and snapshot (stage 2).

**Stage 2 (landed 2026-08-02, uncommitted in the submodule working tree).**
DEVICE_STATE snapshot support, as designed:

- Facade: `set_device_state_fd` / `check_device_state` added to
  `VhostUserHandleBackend` (+ `Frontend` impls + `VhostUserHandleImpl`
  wrappers + two `VhostUserError` variants). No `get_vring_base`: quiesce
  is vring-disable + backend-side drain (the nydusd transfer thread
  serializes on the request-processing mutex), and the e2e showed no race.
- The device requests `VhostUserProtocolFeatures::DEVICE_STATE` at
  construction; `snapshot_capable()` reports the ack. Backends without it
  keep working but snapshots are refused with a descriptive API error.
- Save: `Vmm::save_state` → new `DeviceManager::capture_fs_backend_states`
  (fallible, VM paused) → per fs device: `SET_VRING_ENABLE(0)` on all
  queues → `set_device_state_fd(SAVE, STOPPED, memfd)` →
  `check_device_state` → read the blob back from the memfd →
  `SET_VRING_ENABLE(1)` (also on failure, so the parent is never left with
  a dead device). `Persist::save` (infallible, per the trait) only packages
  the captured blob into `VhostUserFsState.backend_state`.
- Restore: `VhostUserFsState` → reconnect the socket named in the state →
  re-negotiate (DEVICE_STATE required when a blob is present) → stash the
  blob in the device → the generic `restore_helper` re-`activate()`s →
  `activate()` does queue init → `set_features` → `set_device_state_fd(
  LOAD, STOPPED, memfd)` + `check_device_state` → `setup_backend` (mem
  table, vrings, `SET_VRING_ENABLE(1)` last).
- **Restore memory must be MAP_SHARED.** `memory::snapshot_file` maps the
  mem file `MAP_PRIVATE`; the guest then COWs pages on first write and the
  backend (which mmaps the file via `SET_MEM_TABLE`) diverges — FUSE
  requests/replies would never cross. New `memory::snapshot_file_shared`
  copies the mem file into a fresh memfd and maps it `MAP_SHARED` (the
  copy keeps the snapshot file pristine for repeated restores);
  `restore_from_snapshot` picks it when the snapshot carries fs devices
  and rejects `MemBackendType::Uffd` for them with a descriptive error.
- Unblocking: `check_unsnapshottable_devices` rejects only fs devices
  without the DEVICE_STATE ack; the `unreachable!()` Fs arm in
  `device_manager/persist.rs` is a real save arm; `DeviceStates` gains
  `fs_devices`; `SNAPSHOT_VERSION` bumped 11.0.0 → 12.0.0 (major: the
  bitcode layout changed, old snapshots must not load).

Verification: `cargo check --workspace`, `cargo clippy -p vmm -p
firecracker --all-targets -- -D warnings`, `cargo fmt --check`, and 12 new
unit tests all green (facade transfer pass-through; DEVICE_STATE
negotiation; capture embeds the blob; LOAD-before-vring-enable ordering;
clean errors when DEVICE_STATE is unacked, both directions; serde
roundtrip). Pre-existing host failures unchanged (tap EPERM, KVM globals;
`test_guest_region_drop_reclaims_memory` is a parallel-run flake, green
isolated and with `--test-threads=1`).

E2E: `scripts/spike/gate9c-snapshot-smoke.sh` (OUT=/tmp/p9c-snap) — boots
FC + nydusd with the fs device, guest writes a marker, `PATCH /vm Paused`,
`PUT /snapshot/create` (344 ms including the SAVE transfer), kills parent
FC + nydusd, starts a fresh nydusd on the same store/bootstrap/socket, new
FC, `PUT /snapshot/load` (File backend, `resume_vm`), and the child drops
caches and reads the marker back through the restored backend
(`POSTRESTORE_READ content=PRESNAP_PAYLOAD_v1` in the child serial log —
the inode-table LOAD proof), writes post-restore, both payloads land in
the store's `data.pack`. 8/8 checks pass. Harness note: VM state changes
are `PATCH /vm`, not `PUT /vm`.

**Gate 9c (PASSED 2026-08-02, 44/44 — 3 consecutive runs + 1 independent
verification, all GATE9C_PASS):** `scripts/gate9c-firecracker.sh` (~4 min
per run; transcripts `/tmp/p9c-gate-run{1,2,3,verify}.log`). All budgets
green; the one miscalibration (C1 ≤1000 ms → ≤1500 ms) is stamped in the
script header with the component breakdown — ~1.0 s of the ~1.3 s boot is
the fixture's stock distro kernel, VMM-independent; Firecracker's own
setup is ~20 ms. Fork: 1438–1585 ms stop→last-child-verified (QEMU anchor
1713–1748); per-child resume 274–333 ms including the full 512 MiB
MAP_SHARED mem-file copy (not the bottleneck; the binding constraints are
the 4 sequential daemon starts ~430 ms and snapshot create ~400 ms;
at 512 MiB RAM there is ~2–3× headroom before the per-restore copy binds
the 500 ms resume budget). Physical bytes 3.6× below 4 measured
independent sandboxes. **Device-side issues found by the gate: none** —
the DEVICE_STATE sequencing under fork (quiesce → SAVE → N concurrent
LOADs before vring enable) worked first try. Harness lessons recorded for
future gates: dash's `2>/dev/null` *creates* `/dev/null` as a regular file
when the layer has none (redirect umount loops to the console); a missing
initramfs `/tmp` kills PID 1 ("Attempted to kill init!" — panic=1 exits
the VMM); N-way restore needs per-instance sandbox dirs with the fs device
configured by *relative* socket name (each child VMM resolves the
snapshot's recorded name against its own cwd — replaces a serialized
symlink swap that structurally inflated the fork window); resume timing
must be watcher-based from before the first restore, not polled after the
last; a failed snapshot/load exits stock Firecracker with exit_code=1
(clean error, not a crash — anchor checks to the honest contract);
`grep -i panic` matches the `panic=1` cmdline; and the leftover sweep must
match only daemon/VMM command lines, never launcher shells.
