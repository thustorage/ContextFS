// Copyright 2020 Ant Group. All rights reserved.
// Copyright (C) 2020 Alibaba Cloud. All rights reserved.
// Copyright 2019 Intel Corporation. All Rights Reserved.
//
// SPDX-License-Identifier: (Apache-2.0 AND BSD-3-Clause)

use std::any::Any;
use std::ops::Deref;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread;

use fuse_backend_rs::abi::virtio_fs;
use fuse_backend_rs::api::{server::Server, Vfs};
use fuse_backend_rs::transport::{FsCacheReqHandler, Reader, VirtioFsWriter};
use vhost::vhost_user::{message::*, Backend, Listener};
use vhost_user_backend::bitmap::BitmapReplace;
// === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging for migration (Phase 6) ===
// The replaceable per-region dirty bitmap the crate's `set_log_base`
// installs when QEMU sends SET_LOG_BASE (LOG_SHMFD).
use vhost_user_backend::bitmap::BitmapMmapRegion;
// === AGENTVFS LOCAL CHANGE END ===
use vhost_user_backend::{
    VhostUserBackend, VhostUserBackendMut, VhostUserDaemon, VringMutex, VringState, VringT,
};
use virtio_bindings::bindings::virtio_ring::{
    VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC,
};
use virtio_queue::DescriptorChain;
use virtio_queue::QueueOwnedT;
use vm_memory::mmap::NewBitmap;
use vm_memory::{GuestAddressSpace, GuestMemoryAtomic, GuestMemoryLoadGuard, GuestMemoryMmap};
use vmm_sys_util::epoll::EventSet;
use vmm_sys_util::event::{EventConsumer, EventNotifier};

use nydus::daemon::{
    DaemonState, DaemonStateMachineContext, DaemonStateMachineInput, DaemonStateMachineSubscriber,
    NydusDaemon,
};
use nydus::upgrade::UpgradeManager;
use nydus::{Error, FsBackendCollection, FsBackendMountCmd, FsService, Result};
use nydus_api::BuildTimeInfo;

const VIRTIO_F_VERSION_1: u32 = 32;
// === AGENTVFS LOCAL CHANGE BEGIN: advertise VHOST_F_LOG_ALL (Phase 6) ===
// Vhost feature bit 26 (linux/vhost.h `VHOST_F_LOG_ALL`): the backend
// marks the pages it dirties in the frontend's shared migration log.
// QEMU refuses migration of a vhost device whose features lack it.
const VHOST_F_LOG_ALL: u32 = 26;
// === AGENTVFS LOCAL CHANGE END ===
const QUEUE_SIZE: usize = 1024;
const NUM_QUEUES: usize = 2;

// The guest queued an available buffer for the high priority queue.
const HIPRIO_QUEUE_EVENT: u16 = 0;
// The guest queued an available buffer for the request queue.
const REQ_QUEUE_EVENT: u16 = 1;
// The device has been dropped.
// const KILL_EVENT: u16 = 2;

type VhostUserBackendResult<T> = std::io::Result<T>;

// === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging bitmap (Phase 6) ===
/// The daemon's guest-memory flavor (upstream: `GuestMemoryMmap` with the
/// default unit bitmap): the mmap carries the replaceable per-region dirty
/// bitmap the crate's `set_log_base` installs for migration (LOG_SHMFD).
/// Type-level only — the `Server`/`process_queue` paths are generic over
/// the memory type.
type AgentVfsMmap = GuestMemoryMmap<BitmapMmapRegion>;
type AgentVfsGuestMem = GuestMemoryAtomic<AgentVfsMmap>;
// === AGENTVFS LOCAL CHANGE END ===
// === AGENTVFS LOCAL CHANGE BEGIN: cooperative uffd registration (Phase 9d) ===
// The unregistered-mapper hazard fix (spec: docs/superpowers/specs/
// 2026-08-02-agentvfs-phase9d-fc-memory-cas-design.md). Shmem uffd
// delivery is VMA-scoped: on a uffd-served restore the VMM registers ITS
// VMAs, but this backend maps the same guest-RAM memfd through its OWN,
// otherwise-unregistered mem-table VMAs. A backend-first touch of a
// missing page would then zero-instantiate it (backend write) or read
// zeros (backend read), silently corrupting the restored guest. The fix:
// when AGENTVFS_MEMSERVE_SOCK names a `memsnap serve --firecracker`
// --backend-sock, create our OWN uffd, register every mem-table VMA with
// it (missing mode), and hand the fd + region descriptors to the handler
// — inside update_memory (SET_MEM_TABLE), i.e. before any
// SET_VRING_ENABLE(1) and before the DEVICE_STATE LOAD (which touches no
// guest RAM), so the registration is in place before the backend can
// touch a page. The env key absent: completely inert (Gate 9c and all
// QEMU gates run without it). The key set but any step failing: the
// caller exits the daemon loudly — a silently unregistered backend IS
// the hazard.
const AGENTVFS_MEMSERVE_SOCK_ENV: &str = "AGENTVFS_MEMSERVE_SOCK";

/// Keep-alive bundle for one cooperative registration: the handler serves
/// these VMAs through our copy of the uffd and watches the socket for our
/// death; both ends must live until the daemon exits.
struct AgentVfsMemserveReg {
    _uffd: std::os::fd::OwnedFd,
    _stream: std::os::unix::net::UnixStream,
}

// uffd ioctl numbers from linux/userfaultfd.h (the set 9b pins in
// src/agentvfs/src/memserve.rs).
const AGENTVFS_USERFAULTFD_IOC_NEW: libc::Ioctl = 0xAA00;
const AGENTVFS_UFFDIO_API: libc::Ioctl = 0xC018_AA3F;
const AGENTVFS_UFFDIO_REGISTER: libc::Ioctl = 0xC020_AA00;
const AGENTVFS_UFFDIO_MODE_MISSING: u64 = 1;
const AGENTVFS_UFFD_FEATURE_MISSING_SHMEM: u64 = 1 << 5;

/// Register the mem-table VMAs cooperatively; None when the env key is
/// unset. Errors are the caller's fail-loud decision.
fn agentvfs_memserve_register(
    mem: &AgentVfsGuestMem,
) -> std::io::Result<Option<AgentVfsMemserveReg>> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use vm_memory::{GuestMemory, GuestMemoryRegion};

    let Some(sock_path) = std::env::var_os(AGENTVFS_MEMSERVE_SOCK_ENV) else {
        return Ok(None);
    };

    // (1) Connect first: a set-but-unreachable socket is the expected
    // misconfiguration; fail before touching anything else.
    let stream = std::os::unix::net::UnixStream::connect(std::path::Path::new(&sock_path))?;

    // (2) Our own uffd via /dev/userfaultfd (the gate hosts run
    // vm.unprivileged_userfaultfd=0 with the node chmod 0666 — the path
    // 9b's injection used). Registration is caller-local, so the fd must
    // be created and registered HERE, in the backend process.
    let devfd = unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if devfd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let raw_uffd = unsafe { libc::ioctl(devfd, AGENTVFS_USERFAULTFD_IOC_NEW, libc::O_CLOEXEC) };
    unsafe { libc::close(devfd) };
    if raw_uffd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // OwnedFd closes the uffd on every error path below.
    let uffd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw_uffd) };

    // (3) API handshake, missing mode only; require shmem support.
    #[repr(C)]
    struct UffdioApi {
        api: u64,
        features: u64,
        ioctls: u64,
    }
    let mut api = UffdioApi { api: 0xAA, features: 0, ioctls: 0 };
    if unsafe { libc::ioctl(uffd.as_raw_fd(), AGENTVFS_UFFDIO_API, &mut api) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if api.features & AGENTVFS_UFFD_FEATURE_MISSING_SHMEM == 0 {
        return Err(std::io::Error::other(format!(
            "kernel uffd lacks MISSING_SHMEM (features {:#x})",
            api.features
        )));
    }

    // (4) Register every mem-table VMA and build the region descriptors:
    // OUR VMA base + size + the region's offset inside the guest-RAM
    // memfd (Firecracker's cumulative arithmetic — the memsnap manifest's
    // page space, slot p == memfd offset p*4096).
    #[repr(C)]
    struct UffdioRegister {
        range_start: u64,
        range_len: u64,
        mode: u64,
        ioctls: u64,
    }
    let guard = mem.memory();
    let mut json = String::from("[");
    let mut nregions = 0usize;
    for region in guard.iter() {
        let base = region.as_ptr() as u64;
        let size = region.len();
        let file_offset = region
            .file_offset()
            .ok_or_else(|| std::io::Error::other("mem-table region without a file offset"))?;
        let offset = file_offset.start();
        // The backing's page size: fstatfs the region's memfd — hugetlbfs
        // (Firecracker huge_pages:"2M") reports its hugepage size in
        // f_bsize. The handler fills whole granules through COPY there;
        // reporting 4096 would make its per-page COPYs EINVAL.
        let page_size: u64 = {
            const HUGETLBFS_MAGIC: i64 = 0x9584_58f6;
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            let fd = file_offset.file().as_raw_fd();
            if unsafe { libc::fstatfs(fd, &mut st) } == 0 && st.f_type == HUGETLBFS_MAGIC {
                st.f_bsize as u64
            } else {
                4096
            }
        };
        let mut reg = UffdioRegister {
            range_start: base,
            range_len: size,
            mode: AGENTVFS_UFFDIO_MODE_MISSING,
            ioctls: 0,
        };
        if unsafe { libc::ioctl(uffd.as_raw_fd(), AGENTVFS_UFFDIO_REGISTER, &mut reg) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Bit position of _UFFDIO_COPY(3). ZEROPAGE(4) is NOT required:
        // hugetlbfs ranges don't offer it (the handler's granule fills
        // push zeros through COPY); shmem/anon offers both anyway.
        if reg.ioctls & 0b1000 == 0 {
            return Err(std::io::Error::other(format!(
                "uffd range {base:#x}+{size:#x} lacks COPY (ioctls {:#x})",
                reg.ioctls
            )));
        }
        if nregions > 0 {
            json.push(',');
        }
        // The Firecracker GuestRegionUffdMapping field names — the shape
        // the handler parses for both peers.
        json.push_str(&format!(
            "{{\"base_host_virt_addr\":{base},\"size\":{size},\"offset\":{offset},\"page_size\":{page_size},\"page_size_kib\":{}}}",
            page_size / 1024
        ));
        nregions += 1;
    }
    json.push(']');
    if nregions == 0 {
        return Err(std::io::Error::other("mem table has no regions"));
    }

    // (5) One sendmsg: the JSON array + SCM_RIGHTS(uffd).
    agentvfs_memserve_send_with_fd(&stream, json.as_bytes(), uffd.as_raw_fd())?;
    Ok(Some(AgentVfsMemserveReg {
        _uffd: uffd,
        _stream: stream,
    }))
}

/// One sendmsg carrying `data` and `fd` via SCM_RIGHTS (the sendfd
/// crate's shape, kept dependency-free for this small block).
fn agentvfs_memserve_send_with_fd(
    stream: &std::os::unix::net::UnixStream,
    data: &[u8],
    fd: std::os::fd::RawFd,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    let mut iov = libc::iovec {
        iov_base: data.as_ptr() as *mut libc::c_void,
        iov_len: data.len(),
    };
    let mut cbuf = [0u8; 64];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen =
        unsafe { libc::CMSG_SPACE(std::mem::size_of::<std::os::fd::RawFd>() as _) } as usize;
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len =
            libc::CMSG_LEN(std::mem::size_of::<std::os::fd::RawFd>() as _) as usize;
        (libc::CMSG_DATA(cmsg) as *mut std::os::fd::RawFd).write(fd);
    }
    let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, 0) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if n as usize != data.len() {
        return Err(std::io::Error::other(format!(
            "handshake short send: {n} of {} bytes",
            data.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod agentvfs_memserve_tests {
    use super::*;

    // The hazard fix must be inert by default (Gate 9c and the QEMU gates
    // run without the key) and fail loudly when the key names nothing
    // (a silently unregistered backend is the corruption case). One test,
    // sequential: the env var is process-global.
    #[test]
    fn inert_by_default_and_loud_when_set_but_unreachable() {
        std::env::remove_var(AGENTVFS_MEMSERVE_SOCK_ENV);
        let mem: AgentVfsGuestMem = GuestMemoryAtomic::new(GuestMemoryMmap::new());
        let reg = agentvfs_memserve_register(&mem).expect("unset key must not fail");
        assert!(reg.is_none(), "unset key must be completely inert");

        std::env::set_var(
            AGENTVFS_MEMSERVE_SOCK_ENV,
            "/nonexistent/agentvfs-memserve.sock",
        );
        let e = agentvfs_memserve_register(&mem)
            .err()
            .expect("unreachable socket must fail loudly");
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
        std::env::remove_var(AGENTVFS_MEMSERVE_SOCK_ENV);
    }
}
// === AGENTVFS LOCAL CHANGE END ===
// === AGENTVFS LOCAL CHANGE BEGIN: virtio-fs DAX FsCacheReqHandler ===
/// Forwards fuse-backend-rs SETUPMAPPING/REMOVEMAPPING callbacks to the
/// vhost-user frontend as SHMEM_MAP / SHMEM_UNMAP backend requests. Keeps
/// atomic map/unmap counters so the spike gate can prove lifecycle and assert
/// zero mappings at checkpoint time.
struct AgentVfsFsCacheReqHandler {
    backend: Backend,
    map_count: AtomicU64,
    unmap_count: AtomicU64,
}

impl AgentVfsFsCacheReqHandler {
    fn new(backend: Backend) -> Self {
        Self {
            backend,
            map_count: AtomicU64::new(0),
            unmap_count: AtomicU64::new(0),
        }
    }

    // These counters are exposed for the spike gate to assert lifecycle and
    // zero mappings at checkpoint time.
    #[allow(dead_code)]
    fn map_count(&self) -> u64 {
        self.map_count.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    fn unmap_count(&self) -> u64 {
        self.unmap_count.load(Ordering::Relaxed)
    }
}

impl FsCacheReqHandler for AgentVfsFsCacheReqHandler {
    fn map(&mut self, foffset: u64, moffset: u64, len: u64, flags: u64, fd: RawFd) -> std::io::Result<()> {
        // The wire flags are vhost-user VhostUserMMapFlags (only WRITABLE=1
        // is defined — 0.17's validator rejects any other bit), NOT the FUSE
        // setupmapping flags that arrive here (WRITE=1/READ=2). Bit 0 is
        // write on both, so this is a passthrough of just that bit.
        let wire_flags = flags & 0x1;
        let req = VhostUserMMap {
            shmid: 0,
            padding: [0; 7],
            fd_offset: foffset,
            shm_offset: moffset,
            len,
            flags: wire_flags,
        };
        match self.backend.shmem_map(&req, fd) {
            Ok(_) => {
                self.map_count.fetch_add(1, Ordering::Relaxed);
                info!(
                    "agentvfs: DAX SHMEM_MAP fd_offset=0x{:x} shm_offset=0x{:x} len=0x{:x} flags=0x{:x}",
                    foffset, moffset, len, wire_flags
                );
                Ok(())
            }
            Err(e) => {
                warn!(
                    "agentvfs: DAX SHMEM_MAP failed: {} (fd_offset=0x{:x} shm_offset=0x{:x} len=0x{:x} flags=0x{:x})",
                    e, foffset, moffset, len, wire_flags
                );
                Err(e)
            }
        }
    }

    fn unmap(&mut self, requests: Vec<virtio_fs::RemovemappingOne>) -> std::io::Result<()> {
        let mut err = None;
        for r in requests {
            let req = VhostUserMMap {
                shmid: 0,
                padding: [0; 7],
                fd_offset: 0,
                shm_offset: r.moffset,
                len: r.len,
                flags: 0,
            };
            match self.backend.shmem_unmap(&req) {
                Ok(_) => {
                    self.unmap_count.fetch_add(1, Ordering::Relaxed);
                    info!(
                        "agentvfs: DAX SHMEM_UNMAP shm_offset=0x{:x} len=0x{:x}",
                        r.moffset, r.len
                    );
                }
                Err(e) => {
                    warn!("agentvfs: DAX SHMEM_UNMAP failed: {}", e);
                    err = Some(e);
                }
            }
        }
        err.map_or(Ok(()), Err)
    }
}

/// Re-establish the state blob's DAX mappings once BOTH halves are present:
/// the blob (stashed by `AgentVfs::restore_state`) and the backend-req
/// channel (`set_backend_req_fd`). Either order triggers exactly one
/// re-map — the pending list drains on success. No-op when DAX is off, the
/// channel is not up yet, or the blob carried no mappings.
fn maybe_restore_dax_mappings(
    vu_req: &Arc<Mutex<Option<Backend>>>,
    vfs: &Arc<Vfs>,
) -> std::io::Result<()> {
    let backend = vu_req.lock().unwrap().clone();
    let Some(backend) = backend else { return Ok(()) };
    let Some(fs) = vfs.first_mounted_backend() else {
        return Ok(());
    };
    let Some(avfs) = fs.deref().as_any().downcast_ref::<agentvfs::AgentVfs>() else {
        return Ok(());
    };
    if !avfs.dax_enabled() {
        return Ok(());
    }
    let mut handler = AgentVfsFsCacheReqHandler::new(backend);
    avfs.restore_dax_mappings(&mut handler).map(|_| ())
}
// === AGENTVFS LOCAL CHANGE END ===
struct VhostUserFsBackend {
    event_idx: bool,
    kill_evt: (EventConsumer, EventNotifier),
    // === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging bitmap (Phase 6) ===
    // Guest memory carries the replaceable dirty bitmap (upstream: the
    // default unit bitmap) so SET_LOG_BASE can install the mmap'd log.
    mem: Option<AgentVfsGuestMem>,
    // === AGENTVFS LOCAL CHANGE END ===
    server: Arc<Server<Arc<Vfs>>>,
    // handle request from slave to master
    // === AGENTVFS LOCAL CHANGE BEGIN: virtio-fs DAX SHMEM backend request channel ===
    // Shared so the per-request FsCacheReqHandler can hold a clone of the
    // backend socket while the message loop keeps the original. `Arc<Mutex<_>>`
    // because process_queue runs under the backend mutex but the handler
    // closure needs its own reference.
    vu_req: Arc<Mutex<Option<Backend>>>,
    // Lazy DAX detection: this backend is constructed BEFORE the root fs is
    // mounted, so the flag is probed on first use and then cached (a mount
    // never loses DAX mid-flight).
    dax_enabled: AtomicBool,
    vfs: Arc<Vfs>,
    // === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: vring stash for the save drain (2026-08-09) ===
    // The live vrings, cloned out of `handle_event`'s argument (they are
    // `Arc<Mutex<_>>` handles, so the clones share the state) so the
    // device-state SAVE can drain submitted-but-unprocessed requests before
    // the fs commit. See set_device_state_fd.
    vrings: Vec<VringMutex<AgentVfsGuestMem>>,
    // === AGENTVFS LOCAL CHANGE END ===
}

impl VhostUserFsBackend {
    /// Probe-and-cache DAX enablement (see the field note): true when the
    /// mounted root fs is an AgentVfs with `dax` on.
    fn dax_on(&self) -> bool {
        if !self.dax_enabled.load(Ordering::Relaxed) {
            let on = self
                .vfs
                .first_mounted_backend()
                .and_then(|fs| {
                    fs.deref()
                        .as_any()
                        .downcast_ref::<agentvfs::AgentVfs>()
                        .map(|av| av.dax_enabled())
                })
                .unwrap_or(false);
            if on {
                self.dax_enabled.store(true, Ordering::Relaxed);
                info!("agentvfs: vhost-user backend DAX enabled");
            }
        }
        self.dax_enabled.load(Ordering::Relaxed)
    }

    // There's no way to recover if error happens during processing a virtq, let the caller
    // to handle it.
    // === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging bitmap (Phase 6) ===
    // Signature re-wrapped so the vring state can carry the
    // bitmap-carrying guest memory (upstream: `MutexGuard<VringState>`).
    fn process_queue(
        &mut self,
        vring_state: &mut MutexGuard<VringState<AgentVfsGuestMem>>,
    ) -> std::io::Result<bool> {
    // === AGENTVFS LOCAL CHANGE END ===
        let mut used_any = false;
        let guest_mem = match &self.mem {
            Some(m) => m,
            None => return Err(Error::QueueMemoryUnset.into()),
        };

        // === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging bitmap (Phase 6) ===
        let avail_chains: Vec<DescriptorChain<GuestMemoryLoadGuard<AgentVfsMmap>>> = vring_state
        // === AGENTVFS LOCAL CHANGE END ===
            .get_queue_mut()
            .iter(guest_mem.memory())
            .map_err(|_| Error::IterateQueue)?
            .collect();

        for chain in avail_chains {
            used_any = true;

            let head_index = chain.head_index();
            let mem = chain.memory();

            let reader = Reader::from_descriptor_chain(mem, chain.clone())
                .map_err(Error::InvalidDescriptorChain)?;
            let writer = VirtioFsWriter::new(mem, chain.clone())
                .map(|w| w.into())
                .map_err(Error::InvalidDescriptorChain)?;

            // === AGENTVFS LOCAL CHANGE BEGIN: virtio-fs DAX FsCacheReqHandler ===
            // When DAX is enabled and the frontend has provided a backend-req
            // channel, hand the server a handler that forwards SETUPMAPPING /
            // REMOVEMAPPING as vhost-user SHMEM_MAP / SHMEM_UNMAP requests.
            let mut handler = if self.dax_on() {
                self.vu_req
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|b| AgentVfsFsCacheReqHandler::new(b.clone()))
            } else {
                None
            };
            let vu_req_ref: Option<&mut dyn FsCacheReqHandler> = handler
                .as_mut()
                .map(|h| h as &mut dyn FsCacheReqHandler);
            // === AGENTVFS LOCAL CHANGE END ===

            self.server
                .handle_message(
                    reader,
                    writer,
                    vu_req_ref,
                    None,
                )
                .map_err(Error::ProcessQueue)?;

            if self.event_idx {
                if vring_state.add_used(head_index, 0).is_err() {
                    warn!("Couldn't return used descriptors to the ring");
                }

                match vring_state.needs_notification() {
                    Err(_) => {
                        warn!("Couldn't check if queue needs to be notified");
                        vring_state.signal_used_queue().unwrap();
                    }
                    Ok(needs_notification) => {
                        if needs_notification {
                            vring_state.signal_used_queue().unwrap();
                        }
                    }
                }
            } else {
                if vring_state.add_used(head_index, 0).is_err() {
                    warn!("Couldn't return used descriptors to the ring");
                }
                vring_state.signal_used_queue().unwrap();
            }
        }

        Ok(used_any)
    }
}

// === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs device state (Phase 6) ===
/// Phase 6 (Track A) vhost-user device-state bookkeeping: the mounted Vfs
/// (stashed at construction, before it moves into `Server::new`) and the
/// slot recording the transfer thread's outcome, consumed by
/// `check_device_state`.
struct DeviceStateTransfer {
    vfs: Arc<Vfs>,
    outcome: Mutex<Option<thread::JoinHandle<VhostUserBackendResult<()>>>>,
}
// === AGENTVFS LOCAL CHANGE END ===
struct VhostUserFsBackendHandler {
    // === AGENTVFS LOCAL CHANGE BEGIN: share the drain mutex with the transfer thread (Phase 6) ===
    // Arc (upstream: bare Mutex) so the spawned device-state transfer
    // thread can hold the same in-flight-FUSE drain mutex across the
    // save/load. `Arc<Mutex<_>>` derefs to `Mutex<_>`, so every other use
    // site (`self.backend.lock().unwrap()`) is unchanged.
    backend: Arc<Mutex<VhostUserFsBackend>>,
    // === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs device state (Phase 6) ===
    device_state: DeviceStateTransfer,
    // === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: cooperative uffd registration (Phase 9d) ===
    // Set when AGENTVFS_MEMSERVE_SOCK named a handler at SET_MEM_TABLE
    // time; keeps the uffd and the handshake socket alive until the
    // daemon exits.
    memserve_reg: Option<AgentVfsMemserveReg>,
    // === AGENTVFS LOCAL CHANGE END ===
}

impl VhostUserFsBackendHandler {
    fn new(vfs: Arc<Vfs>) -> std::io::Result<Self> {
        // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs device state (Phase 6) ===
        // Stash a clone for the device-state transfer thread before `vfs`
        // moves into `Server::new` below.
        let device_state_vfs = vfs.clone();
        // === AGENTVFS LOCAL CHANGE END ===
        let backend = VhostUserFsBackend {
            event_idx: false,
            kill_evt: vmm_sys_util::event::new_event_consumer_and_notifier(
                vmm_sys_util::event::EventFlag::NONBLOCK,
            )
            .map_err(Error::Epoll)?,
            mem: None,
            server: Arc::new(Server::new(vfs.clone())),
            // === AGENTVFS LOCAL CHANGE BEGIN: virtio-fs DAX SHMEM backend request channel ===
            // Lazy detection (the mount lands after this constructor):
            // probed on first use via dax_on().
            vu_req: Arc::new(Mutex::new(None)),
            dax_enabled: AtomicBool::new(false),
            vfs,
            // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: vring stash for the save drain (2026-08-09) ===
            vrings: Vec::new(),
            // === AGENTVFS LOCAL CHANGE END ===
        };

        Ok(VhostUserFsBackendHandler {
            // === AGENTVFS LOCAL CHANGE BEGIN: share the drain mutex with the transfer thread (Phase 6) ===
            backend: Arc::new(Mutex::new(backend)),
            // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs device state (Phase 6) ===
            device_state: DeviceStateTransfer {
                vfs: device_state_vfs,
                outcome: Mutex::new(None),
            },
            // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: cooperative uffd registration (Phase 9d) ===
            memserve_reg: None,
            // === AGENTVFS LOCAL CHANGE END ===
        })
    }
}

impl VhostUserBackendMut for VhostUserFsBackendHandler {
    // === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging bitmap (Phase 6) ===
    // The replaceable mmap'd dirty bitmap installed by SET_LOG_BASE
    // (upstream: `()` — its replace() panics once LOG_SHMFD is set).
    type Bitmap = BitmapMmapRegion;
    // === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging bitmap (Phase 6) ===
    // Vrings over the bitmap-carrying guest memory (upstream: the
    // default-parameter `VringMutex`, which is `VringT` only for the unit
    // bitmap).
    type Vring = VringMutex<AgentVfsGuestMem>;
    // === AGENTVFS LOCAL CHANGE END ===

    fn num_queues(&self) -> usize {
        NUM_QUEUES
    }

    fn max_queue_size(&self) -> usize {
        QUEUE_SIZE
    }

    fn features(&self) -> u64 {
        // === AGENTVFS LOCAL CHANGE BEGIN: advertise VHOST_F_LOG_ALL (Phase 6) ===
        // VHOST_F_LOG_ALL (bit 26) added to the upstream set: QEMU's
        // `vhost_dev_check_migration_state` refuses migration without it.
        1 << VIRTIO_F_VERSION_1
            | 1 << VIRTIO_RING_F_INDIRECT_DESC
            | 1 << VIRTIO_RING_F_EVENT_IDX
            | 1 << VHOST_F_LOG_ALL
            | VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits()
        // === AGENTVFS LOCAL CHANGE END ===
    }

    fn protocol_features(&self) -> VhostUserProtocolFeatures {
        // === AGENTVFS LOCAL CHANGE BEGIN: advertise DEVICE_STATE + LOG_SHMFD + SHMEM (Phase 6/10) ===
        // QEMU's `vuf_check_migration_support` fails the save unless the
        // backend advertises DEVICE_STATE, and `vhost_dev_init` refuses any
        // migration unless it advertises LOG_SHMFD (upstream: MQ |
        // BACKEND_REQ only). SHMEM is advertised only when the mounted
        // AgentVfs backend has DAX enabled.
        let be = self.backend.lock().unwrap();
        let mut feats = VhostUserProtocolFeatures::MQ
            | VhostUserProtocolFeatures::BACKEND_REQ
            | VhostUserProtocolFeatures::DEVICE_STATE
            | VhostUserProtocolFeatures::LOG_SHMFD;
        if be.dax_on() {
            // SHMEM: the map/unmap channel. REPLY_ACK: forces the
            // SHMEM_MAP sender to wait for the VMM's ack — the fence that
            // makes the restore-time re-map complete before the guest can
            // resume and touch the window.
            feats |= VhostUserProtocolFeatures::SHMEM
                | VhostUserProtocolFeatures::REPLY_ACK;
        }
        feats
        // === AGENTVFS LOCAL CHANGE END ===
    }

    fn set_event_idx(&mut self, _enabled: bool) {
        self.backend.lock().unwrap().event_idx = true
    }

    fn update_memory(
        &mut self,
        // === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging bitmap (Phase 6) ===
        mem: AgentVfsGuestMem,
        // === AGENTVFS LOCAL CHANGE END ===
    ) -> VhostUserBackendResult<()> {
        // === AGENTVFS LOCAL CHANGE BEGIN: cooperative uffd registration (Phase 9d) ===
        // Register the new mem-table VMAs with the memsnap serve handler
        // BEFORE they can be touched: this runs inside SET_MEM_TABLE, which
        // precedes SET_VRING_ENABLE(1), and the DEVICE_STATE LOAD touches no
        // guest RAM. Key absent: inert. Key set: any failure is fatal to the
        // daemon, loudly — a silently unregistered backend is the Phase 9d
        // unregistered-mapper hazard (zero-instantiated pages / zero reads
        // over real snapshot content).
        if std::env::var_os(AGENTVFS_MEMSERVE_SOCK_ENV).is_some() {
            if self.memserve_reg.is_some() {
                warn!("agentvfs: second SET_MEM_TABLE with {AGENTVFS_MEMSERVE_SOCK_ENV} set; keeping the first uffd registration");
            } else {
                match agentvfs_memserve_register(&mem) {
                    Ok(reg) => {
                        self.memserve_reg = reg;
                        info!("agentvfs: mem-table VMAs registered with memsnap serve ({AGENTVFS_MEMSERVE_SOCK_ENV})");
                    }
                    Err(e) => {
                        eprintln!("agentvfs: {AGENTVFS_MEMSERVE_SOCK_ENV} is set but cooperative uffd registration failed: {e} — exiting: an unregistered backend would silently corrupt the restored guest");
                        std::process::exit(1);
                    }
                }
            }
        }
        // === AGENTVFS LOCAL CHANGE END ===
        self.backend.lock().unwrap().mem = Some(mem);
        Ok(())
    }

    fn set_backend_req_fd(&mut self, vu_req: Backend) {
        // === AGENTVFS LOCAL CHANGE BEGIN: virtio-fs DAX SHMEM backend request channel ===
        let be = self.backend.lock().unwrap();
        *be.vu_req.lock().unwrap() = Some(vu_req);
        info!(
            "agentvfs: backend-req channel up (dax_enabled={})",
            be.dax_on()
        );
        // Channel-after-blob order: a state blob carrying DAX mappings is
        // still pending — re-establish them now (no-op otherwise).
        if be.dax_on() {
            if let Err(e) =
                maybe_restore_dax_mappings(&be.vu_req, &self.device_state.vfs)
            {
                eprintln!("agentvfs: DAX mapping restore at channel setup failed: {e}");
            }
        }
        // === AGENTVFS LOCAL CHANGE END ===
    }

    fn exit_event(&self, _thread_index: usize) -> Option<(EventConsumer, EventNotifier)> {
        // FIXME: need to patch vhost-user-backend to return KILL_EVENT
        // so that daemon stop event gets popped up.
        let backend = self.backend.lock().unwrap();
        let consumer = backend.kill_evt.0.try_clone().unwrap();
        let notifier = backend.kill_evt.1.try_clone().unwrap();
        Some((consumer, notifier))
    }

    fn handle_event(
        &mut self,
        device_event: u16,
        evset: EventSet,
        // === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging bitmap (Phase 6) ===
        vrings: &[VringMutex<AgentVfsGuestMem>],
        // === AGENTVFS LOCAL CHANGE END ===
        _thread_id: usize,
    ) -> VhostUserBackendResult<()> {
        if evset != EventSet::IN {
            return Err(Error::HandleEventNotEpollIn.into());
        }

        // === AGENTVFS LOCAL CHANGE BEGIN: vring stash for the save drain (2026-08-09) ===
        // Stash the live vrings once so the device-state SAVE can drain
        // submitted-but-unprocessed requests into the checkpoint's fs
        // commit (see set_device_state_fd). The clones share the
        // `Arc<Mutex<_>>` state with the event loop's handles.
        {
            let mut backend = self.backend.lock().unwrap();
            if backend.vrings.is_empty() {
                backend.vrings = vrings.to_vec();
            }
        }
        // === AGENTVFS LOCAL CHANGE END ===

        let mut vring_state = match device_event {
            HIPRIO_QUEUE_EVENT => {
                debug!("HIPRIO_QUEUE_EVENT");
                vrings[0].get_mut()
            }
            REQ_QUEUE_EVENT => {
                debug!("QUEUE_EVENT");
                vrings[1].get_mut()
            }
            _ => return Err(Error::HandleEventUnknownEvent.into()),
        };

        if self.backend.lock().unwrap().event_idx {
            // vm-virtio's Queue implementation only checks avail_index
            // once, so to properly support EVENT_IDX we need to keep
            // calling process_queue() until it stops finding new
            // requests on the queue.
            loop {
                vring_state.disable_notification().unwrap();
                self.backend
                    .lock()
                    .unwrap()
                    .process_queue(&mut vring_state)?;
                if !vring_state.enable_notification().unwrap() {
                    break;
                }
            }
        } else {
            // Without EVENT_IDX, a single call is enough.
            self.backend
                .lock()
                .unwrap()
                .process_queue(&mut vring_state)?;
        }

        Ok(())
    }
    // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs device state (Phase 6) ===
    /// Phase 6 (Track A) `VHOST_USER_SET_DEVICE_STATE_FD`: validate the
    /// phase, then spawn the transfer thread and reply `Ok(None)`
    /// immediately — QEMU does not touch the pipe until the reply lands,
    /// so transfer I/O on this request thread would deadlock. The thread
    /// takes the backend mutex (the in-flight FUSE drain; QEMU already
    /// stopped the vrings) and holds it across the transfer; the outcome
    /// is recorded in the slot for `check_device_state`.
    fn set_device_state_fd(
        &mut self,
        direction: VhostTransferStateDirection,
        phase: VhostTransferStatePhase,
        file: std::fs::File,
    ) -> VhostUserBackendResult<Option<std::fs::File>> {
        if phase != VhostTransferStatePhase::STOPPED {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("agentvfs: unsupported device-state transfer phase {phase:?}"),
            ));
        }
        let backend = Arc::clone(&self.backend);
        let vfs = Arc::clone(&self.device_state.vfs);
        let handle = thread::Builder::new()
            .name("vhost_user_device_state".to_string())
            .spawn(move || {
                let mut file = file;
                // === AGENTVFS LOCAL CHANGE BEGIN: drain in-flight requests across the save (2026-08-09) ===
                // The backend mutex alone does NOT drain the queue: a kick
                // consumed just before the frontend's vring disable leaves
                // its request submitted-but-unprocessed (the worker is
                // merely behind this lock), and its completion would land
                // in guest RAM after the fs commit — inside the snapshot's
                // memory image, on an fs whose commit lacks it (a lost
                // write: completion visible post-restore, content absent
                // from the checkpoint). Finish every submitted request
                // here, before the commit, so at the queue-state fence
                // {requests complete} == {completions in the image} ==
                // {writes in the commit}. Note this is only the commit-side
                // half of the fence: the guest may still re-flush a page
                // that was dirty in the image (its completion unreaped at
                // the pause) as a NEW post-restore request — made safe by
                // the positional O_APPEND write path in agentvfs vfs.rs.
                // Lock order matches handle_event: vring guards first, then
                // the backend mutex.
                let mut be = if direction == VhostTransferStateDirection::SAVE {
                    let vrings = backend.lock().unwrap().vrings.clone();
                    let mut guards: Vec<_> = vrings.iter().map(|v| v.get_mut()).collect();
                    let mut be = backend.lock().unwrap();
                    for (i, g) in guards.iter_mut().enumerate() {
                        if let Err(e) = be.process_queue(g) {
                            warn!("agentvfs: device-state save: drain of queue {i} failed: {e}");
                        }
                    }
                    drop(guards);
                    be
                } else {
                    backend.lock().unwrap()
                };
                let _drain = &mut be;
                // === AGENTVFS LOCAL CHANGE END ===
                let result = match direction {
                    VhostTransferStateDirection::SAVE => {
                        nydus::agentvfs_device_state_save(&vfs, &mut file)
                    }
                    VhostTransferStateDirection::LOAD => {
                        let r = nydus::agentvfs_device_state_load(&vfs, &mut file);
                        // === AGENTVFS LOCAL CHANGE BEGIN: virtio-fs DAX restore re-map ===
                        // Blob-after-channel order: re-establish the blob's
                        // DAX mappings while the guest is still stopped. A
                        // failure must fail the LOAD loudly — a missed
                        // re-map serves the restored guest zero pages.
                        // (Channel-after-blob order is handled in
                        // set_backend_req_fd.)
                        if r.is_ok() && be.dax_on() {
                            if let Err(e) =
                                maybe_restore_dax_mappings(&be.vu_req, &vfs)
                            {
                                return Err(std::io::Error::other(format!(
                                    "agentvfs: DAX mapping restore failed: {e}"
                                )));
                            }
                        }
                        // === AGENTVFS LOCAL CHANGE END ===
                        r
                    }
                };
                if let Err(e) = &result {
                    eprintln!("agentvfs: device-state {direction:?} transfer failed: {e}");
                }
                // Dropping the pipe end is QEMU's EOF on the SAVE side.
                drop(file);
                result
            })?;
        *self.device_state.outcome.lock().unwrap() = Some(handle);
        Ok(None)
    }

    /// Phase 6 (Track A) `VHOST_USER_CHECK_DEVICE_STATE`: join the
    /// transfer thread and report pass/fail (QEMU learns nothing more
    /// than the error flag). No recorded transfer is an error,
    /// defensively.
    fn check_device_state(&self) -> VhostUserBackendResult<()> {
        let handle = self.device_state.outcome.lock().unwrap().take();
        match handle {
            Some(handle) => match handle.join() {
                Ok(result) => result,
                Err(_) => Err(std::io::Error::other(
                    "agentvfs: device-state transfer thread panicked",
                )),
            },
            None => Err(std::io::Error::other(
                "agentvfs: check_device_state without a recorded transfer",
            )),
        }
    }
    // === AGENTVFS LOCAL CHANGE END ===
}

pub struct VirtioFsService {
    vfs: Arc<Vfs>,
    upgrade_mgr: Option<Mutex<UpgradeManager>>,
    backend_collection: Mutex<FsBackendCollection>,
}

impl VirtioFsService {
    fn new(vfs: Arc<Vfs>) -> Self {
        VirtioFsService {
            vfs,
            upgrade_mgr: None,
            backend_collection: Default::default(),
        }
    }
}

impl FsService for VirtioFsService {
    fn get_vfs(&self) -> &Vfs {
        &self.vfs
    }

    fn upgrade_mgr(&self) -> Option<MutexGuard<'_, UpgradeManager>> {
        self.upgrade_mgr.as_ref().map(|mgr| mgr.lock().unwrap())
    }

    fn backend_collection(&self) -> MutexGuard<'_, FsBackendCollection> {
        self.backend_collection.lock().unwrap()
    }

    fn export_inflight_ops(&self) -> Result<Option<String>> {
        Err(Error::Unsupported)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct VirtiofsDaemon<S: 'static + VhostUserBackend + Clone> {
    bti: BuildTimeInfo,
    id: Option<String>,
    request_sender: Arc<Mutex<Sender<DaemonStateMachineInput>>>,
    result_receiver: Mutex<Receiver<Result<()>>>,
    service: Arc<VirtioFsService>,
    state: AtomicI32,
    supervisor: Option<String>,

    daemon: Arc<Mutex<VhostUserDaemon<S>>>,
    sock: String,
}

impl<S: 'static + VhostUserBackend + Clone> NydusDaemon for VirtiofsDaemon<S>
where
    <S as VhostUserBackend>::Vring: Send + Sync + Clone,
    <S as VhostUserBackend>::Bitmap: Send + Sync + BitmapReplace + NewBitmap + Clone,
{
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn id(&self) -> Option<String> {
        self.id.clone()
    }

    fn get_state(&self) -> DaemonState {
        self.state.load(Ordering::Relaxed).into()
    }

    fn set_state(&self, state: DaemonState) {
        self.state.store(state as i32, Ordering::Relaxed);
    }

    fn version(&self) -> BuildTimeInfo {
        self.bti.clone()
    }

    fn start(&self) -> Result<()> {
        let mut listener =
            Listener::new(&self.sock, true).map_err(|e| Error::StartService(format!("{}", e)))?;
        let vu_daemon = self.daemon.clone();
        let _ = thread::Builder::new()
            .name("vhost_user_listener".to_string())
            .spawn(move || {
                vu_daemon
                    .lock()
                    .unwrap()
                    .start(&mut listener)
                    .unwrap_or_else(|e| error!("{:?}", e));
            })
            .map_err(Error::ThreadSpawn)?;

        Ok(())
    }

    fn umount(&self) -> Result<()> {
        Ok(())
    }

    fn wait(&self) -> Result<()> {
        self.daemon
            .lock()
            .unwrap()
            .wait()
            .map_err(|e| Error::WaitDaemon(eother!(e)))
    }

    fn supervisor(&self) -> Option<String> {
        self.supervisor.clone()
    }

    fn save(&self) -> Result<()> {
        Err(Error::Unsupported)
    }

    fn restore(&self) -> Result<()> {
        Err(Error::Unsupported)
    }

    fn get_default_fs_service(&self) -> Option<Arc<dyn FsService>> {
        Some(self.service.clone())
    }
}

impl<S: 'static + VhostUserBackend + Clone> DaemonStateMachineSubscriber for VirtiofsDaemon<S> {
    fn on_event(&self, event: DaemonStateMachineInput) -> Result<()> {
        self.request_sender
            .lock()
            .unwrap()
            .send(event)
            .map_err(Error::ChannelSend)?;

        self.result_receiver
            .lock()
            .expect("Not expect poisoned lock!")
            .recv()
            .map_err(Error::ChannelReceive)?
    }
}

pub fn create_virtiofs_daemon(
    id: Option<String>,
    supervisor: Option<String>,
    sock: &str,
    vfs: Arc<Vfs>,
    mount_cmd: Option<FsBackendMountCmd>,
    bti: BuildTimeInfo,
) -> std::io::Result<Arc<dyn NydusDaemon>> {
    let vu_daemon = VhostUserDaemon::new(
        String::from("vhost-user-fs-backend"),
        Arc::new(RwLock::new(VhostUserFsBackendHandler::new(vfs.clone())?)),
        GuestMemoryAtomic::new(GuestMemoryMmap::new()),
    )
    .map_err(|e| Error::VhostUser(format!("{:?}", e)))?;
    let (trigger, events_rx) = channel::<DaemonStateMachineInput>();
    let (result_sender, result_receiver) = channel::<Result<()>>();
    let service = VirtioFsService::new(vfs);
    let daemon = Arc::new(VirtiofsDaemon {
        bti,
        id,
        request_sender: Arc::new(Mutex::new(trigger)),
        result_receiver: Mutex::new(result_receiver),
        service: Arc::new(service),
        state: AtomicI32::new(DaemonState::INIT as i32),
        supervisor,

        daemon: Arc::new(Mutex::new(vu_daemon)),
        sock: sock.to_string(),
    });
    let machine = DaemonStateMachineContext::new(daemon.clone(), events_rx, result_sender);

    machine.kick_state_machine()?;
    if let Some(cmd) = mount_cmd {
        daemon.service.mount(cmd)?;
    }
    daemon
        .on_event(DaemonStateMachineInput::Mount)
        .map_err(|e| eother!(e))?;
    daemon
        .on_event(DaemonStateMachineInput::Start)
        .map_err(|e| eother!(e))?;

    Ok(daemon)
}
