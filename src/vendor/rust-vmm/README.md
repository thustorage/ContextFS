# Vendored rust-vmm crates

This directory contains locally patched copies of upstream rust-vmm crates that
AgentVFS needs to extend. All original license headers and SPDX identifiers are
preserved verbatim; local modifications live inside marked blocks.

## `vhost/`

- **Upstream crate:** `vhost` 0.15.0 from <https://github.com/rust-vmm/vhost>
- **Source:** `~/.cargo/registry/src/mirrors.ustc.edu.cn-38d0e5eb5da2abae/vhost-0.15.0`
- **Copy date:** 2026-08-13
- **Local modifications:**
  - `src/vhost_user/message.rs`:
    - Added `BackendReq::SHMEM_MAP = 9` and `BackendReq::SHMEM_UNMAP = 10`.
    - Added `VhostUserProtocolFeatures::SHMEM = 0x0040_0000`.
    - Added `VhostUserMMapFlags` and `VhostUserMMap` payload struct, plus
      `ByteValued` and `VhostUserMsgValidator` implementations mirroring the
      layout from upstream vhost 0.17.0.
  - `src/vhost_user/backend_req.rs`:
    - Added public `Backend::shmem_map(&self, req: &VhostUserMMap, fd: RawFd)`
      and `Backend::shmem_unmap(&self, req: &VhostUserMMap)` methods.

These additions implement the vhost-user backend-request side of the virtio-fs
DAX shared-memory mapping protocol used by the vendored nydusd.

## `fuse-backend-rs/`

- **Upstream crate:** `fuse-backend-rs` 0.14.0 from <https://github.com/cloud-hypervisor/fuse-backend-rs>
- **Source:** `~/.cargo/registry/src/mirrors.ustc.edu.cn-38d0e5eb5da2abae/fuse-backend-rs-0.14.0`
- **Copy date:** 2026-08-13
- **Local modifications:**
  - `src/api/filesystem/sync_io.rs`:
    - Added `FileSystem::map_alignment(&self) -> io::Result<u16>` default hook so
      backends can advertise a DAX mapping alignment.
  - `src/api/server/sync_io.rs`:
    - In `Server::init()`, when the kernel advertises `FsOptions::MAP_ALIGNMENT`,
      call `self.fs.map_alignment()` and set `InitOut::map_alignment`; include
      `FsOptions::MAP_ALIGNMENT` in the enabled flags. A hook returning `0`
      (DAX disabled) leaves the reply untouched.
  - `src/api/vfs/sync_io.rs`:
    - `Vfs::init()` unions the backend fs's returned `MAP_ALIGNMENT` /
      `PERFILE_DAX` / `INIT_EXT` bits into the reply opts (upstream discards
      backend init() returns, so per-inode DAX negotiation never reached the
      wire).
    - `Vfs::map_alignment()` forwards to the mounted backends (first nonzero
      answer wins).
  - `src/api/vfs/mod.rs`:
    - `Vfs::first_mounted_backend()` — `get_rootfs("/")` consults only the
      mountpoints table, which never records the root mount; the daemon
      needs direct access to the mounted backend for DAX detection and the
      restore-time re-map.
  - `src/abi/fuse_abi_linux.rs`:
    - Added vendor INIT flags2 bits `AGENTVFS_COMPOUND_RO` (bit 40, p73),
      `AGENTVFS_NOTIFY` (bit 41, p118), `AGENTVFS_NOTIFY_LAZY`
      (bit 42, p126 — the epoch lazy-invalidation negotiation), and
      `AGENTVFS_RELLESS` (bit 43 — DAX read-only release-less open), each
      with its `FsOptions` member; `OpenOptions::AGENTVFS_RELLESS` is FOPEN
      bit 8; plus the p118 notify wire shapes
      (`NotifyListenIn`, `NotifyBatchHeader`, `NotifyRecordHeader` and the
      `NOTIFY_KIND_*` constants) and the `Opcode::AgentvfsNotifyListen`
      vendor opcode (0x4147_0002).
  - `src/api/vfs/sync_io.rs` (p118/p126 follow-up):
    - `Vfs::init()`'s backend-bits union mask additionally carries
      `AGENTVFS_COMPOUND_RO` / `AGENTVFS_NOTIFY` / `AGENTVFS_NOTIFY_LAZY` /
      `AGENTVFS_RELLESS` so the AgentVfs backend's vendor-bit advertises reach the wire.
      The guest's corresponding offers are also forwarded into backend init,
      allowing negotiated backend state to see them before opens begin.

The kernel interprets `init_out.map_alignment` as `log2(byte alignment)`; for
AgentVFS DAX the backend returns `21` (2 MiB).

Not patched (already in 0.14.0): `FsOptions::PERFILE_DAX` (bit 33, i.e.
FUSE_HAS_INODE_DAX) and `FUSE_ATTR_DAX` + `Entry.attr_flags` — per-inode DAX
marking works through the stock trait.
