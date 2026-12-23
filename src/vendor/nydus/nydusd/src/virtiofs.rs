// Copyright 2020 Ant Group. All rights reserved.
// Copyright (C) 2020 Alibaba Cloud. All rights reserved.
// Copyright 2019 Intel Corporation. All Rights Reserved.
//
// SPDX-License-Identifier: (Apache-2.0 AND BSD-3-Clause)

use std::any::Any;
// === AGENTVFS LOCAL CHANGE BEGIN: the vendored import set ===
// The vendored crate's imports diverge from upstream's header: added
// (VecDeque, Deref, RawFd, AtomicBool/AtomicU64 — Phases 6/15/p118+),
// `virtio_fs`, and `Writer`; upstream's `RwLock` and
// `VhostUserBackendMut` are not needed anywhere in the vendored file.
use std::collections::VecDeque;
use std::ops::Deref;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use fuse_backend_rs::abi::virtio_fs;
use fuse_backend_rs::api::{server::Server, Vfs};
use fuse_backend_rs::transport::{FsCacheReqHandler, Reader, VirtioFsWriter, Writer};
// === AGENTVFS LOCAL CHANGE END ===
use vhost::vhost_user::{message::*, Backend, Listener};
use vhost_user_backend::bitmap::BitmapReplace;
// === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging for migration (Phase 6) ===
// The replaceable per-region dirty bitmap the crate's `set_log_base`
// installs when QEMU sends SET_LOG_BASE (LOG_SHMFD).
use vhost_user_backend::bitmap::BitmapMmapRegion;
// === AGENTVFS LOCAL CHANGE END ===
// === AGENTVFS LOCAL CHANGE BEGIN: the backend/queue import set ===
// Same upstream lines, regrouped to one line and minus
// `VhostUserBackendMut` (unused vendored-side).
use vhost_user_backend::{VhostUserBackend, VhostUserDaemon, VringMutex, VringState, VringT};
use virtio_bindings::bindings::virtio_ring::{
    VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC,
};
use virtio_queue::DescriptorChain;
use virtio_queue::QueueOwnedT;
use vm_memory::mmap::NewBitmap;
// === AGENTVFS LOCAL CHANGE END ===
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
// === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15) ===
// Queue geometry is runtime: 1 hiprio queue + `--request-queues N` request
// queues (upstream: hardcoded `NUM_QUEUES = 2`, i.e. N = 1). One vring
// worker thread per request queue, hiprio folded into worker 0; the cap
// keeps that thread count sane (the FC config-space field is u16 anyway).
// Spec: docs/superpowers/specs/2026-08-14-agentvfs-phase15-multi-queue-design.md
pub(crate) const MAX_REQUEST_QUEUES: usize = 32;

/// The crate's queue→worker bitmask: one worker thread per request queue,
/// hiprio (queue 0) folded into worker 0 alongside request queue 0 —
/// hiprio traffic is init/destroy/interrupt, far too rare to spend a
/// thread on. N = 1 yields the upstream shape: one worker, both queues.
fn queue_worker_map(num_request_queues: usize) -> Vec<u64> {
    let mut map = vec![0u64; num_request_queues];
    map[0] = 0b11;
    for (i, m) in map.iter_mut().enumerate().skip(1) {
        *m = 1u64 << (i + 1);
    }
    map
}

/// A worker's vring slice holds only its own queues (its mask bits,
/// ascending), and the crate registers each vring's kick with the ring's
/// POSITION IN THE SLICE as the event token (initialize_vring) — so
/// `handle_event`'s device_event is the slice position, not the global
/// queue index. Recover the queue index (the stash slot) as the position
/// of the (slice_pos + 1)-th set mask bit.
fn queue_index_of(worker_mask: u64, slice_pos: usize) -> usize {
    let mut bits = worker_mask;
    for _ in 0..slice_pos {
        bits &= bits - 1;
    }
    bits.trailing_zeros() as usize
}

// The guest queued an available buffer for the high priority queue.
const HIPRIO_QUEUE_EVENT: u16 = 0;
// Request-queue kicks carry their queue index (1..=N) as the device event.
// The device has been dropped.
// const KILL_EVENT: u16 = 2;
// === AGENTVFS LOCAL CHANGE END ===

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
const AGENTVFS_COW_BACKEND_SOCK_ENV: &str = "AGENTVFS_COW_BACKEND_SOCK";

/// Keep-alive bundle for one cooperative registration: the handler serves
/// these VMAs through our copy of the uffd and watches the socket for our
/// death; both ends must live until the daemon exits.
struct AgentVfsMemserveReg {
    _uffd: std::os::fd::OwnedFd,
    _stream: std::os::unix::net::UnixStream,
    _cow_agent: Option<std::thread::JoinHandle<()>>,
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
    let mut api = UffdioApi {
        api: 0xAA,
        features: 0,
        ioctls: 0,
    };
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
        _cow_agent: None,
    }))
}

const AGENTVFS_COW_CMD_REMAP: u8 = 2;
const AGENTVFS_COW_CMD_WAKE: u8 = 3;
const AGENTVFS_COW_EVT_MAPPED: u8 = 0x83;
const AGENTVFS_COW_PAGE: usize = 4096;

fn agentvfs_cow_register(mem: &AgentVfsGuestMem) -> std::io::Result<Option<AgentVfsMemserveReg>> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use vm_memory::{GuestMemory, GuestMemoryRegion};

    let Some(sock_path) = std::env::var_os(AGENTVFS_COW_BACKEND_SOCK_ENV) else {
        return Ok(None);
    };
    info!(
        "agentvfs: starting COW backend registration ({})",
        sock_path.display()
    );
    let stream = std::os::unix::net::UnixStream::connect(std::path::Path::new(&sock_path))?;
    let devfd = unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if devfd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let raw_uffd = unsafe { libc::ioctl(devfd, AGENTVFS_USERFAULTFD_IOC_NEW, libc::O_CLOEXEC) };
    unsafe { libc::close(devfd) };
    if raw_uffd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let uffd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw_uffd) };

    #[repr(C)]
    struct UffdioApi {
        api: u64,
        features: u64,
        ioctls: u64,
    }
    let mut api = UffdioApi {
        api: 0xAA,
        features: (1 << 12) | 1,
        ioctls: 0,
    };
    if unsafe { libc::ioctl(uffd.as_raw_fd(), AGENTVFS_UFFDIO_API, &mut api) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if api.features & ((1 << 12) | 1) != (1 << 12) | 1 {
        return Err(std::io::Error::other(format!(
            "kernel uffd lacks COW WP features {:#x}",
            api.features
        )));
    }

    #[repr(C)]
    struct UffdioRegister {
        range_start: u64,
        range_len: u64,
        mode: u64,
        ioctls: u64,
    }
    let guard = mem.memory();
    let mut json = String::from("[");
    let mut regions = Vec::new();
    for region in guard.iter() {
        let base = region.as_ptr() as u64;
        let size = region.len();
        let file_offset = region
            .file_offset()
            .ok_or_else(|| std::io::Error::other("COW mem-table region without a file offset"))?;
        let offset = file_offset.start();
        let mut reg = UffdioRegister {
            range_start: base,
            range_len: size,
            mode: 2,
            ioctls: 0,
        };
        if unsafe { libc::ioctl(uffd.as_raw_fd(), AGENTVFS_UFFDIO_REGISTER, &mut reg) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if reg.ioctls & (1 << 6) == 0 {
            return Err(std::io::Error::other("COW UFFD range lacks WRITEPROTECT"));
        }
        agentvfs_cow_write_protect(uffd.as_raw_fd(), base, size, true)?;
        if !regions.is_empty() {
            json.push(',');
        }
        json.push_str(&format!(
            "{{\"base_host_virt_addr\":{base},\"size\":{size},\"offset\":{offset},\"page_size\":4096,\"page_size_kib\":4}}"
        ));
        regions.push((base, size, offset));
    }
    json.push(']');
    if regions.is_empty() {
        return Err(std::io::Error::other("COW mem table has no regions"));
    }
    agentvfs_memserve_send_with_fd(&stream, json.as_bytes(), uffd.as_raw_fd())?;

    let agent_uffd = uffd.try_clone()?;
    let agent_stream = stream.try_clone()?;
    let agent = std::thread::Builder::new()
        .name("agentvfs-cow-backend".into())
        .spawn(move || {
            if let Err(error) = agentvfs_cow_agent_loop(agent_uffd, agent_stream, regions) {
                eprintln!("agentvfs: COW mapping agent failed: {error} — exiting");
                std::process::exit(1);
            }
        })?;
    Ok(Some(AgentVfsMemserveReg {
        _uffd: uffd,
        _stream: stream,
        _cow_agent: Some(agent),
    }))
}

fn agentvfs_cow_write_protect(
    fd: std::os::fd::RawFd,
    start: u64,
    len: u64,
    protect: bool,
) -> std::io::Result<()> {
    const UFFDIO_WRITEPROTECT: libc::Ioctl = 0xC018_AA06;
    #[repr(C)]
    struct Register {
        start: u64,
        len: u64,
        mode: u64,
        ioctls: u64,
    }
    let mut register = Register {
        start,
        len,
        mode: 2,
        ioctls: 0,
    };
    const UFFDIO_REGISTER: libc::Ioctl = 0xC020_AA00;
    if unsafe { libc::ioctl(fd, UFFDIO_REGISTER, &mut register) } != 0 {
        let error = std::io::Error::last_os_error();
        eprintln!("agentvfs: backend UFFDIO_REGISTER failed: {error}");
        return Err(error);
    }
    #[repr(C)]
    struct Request {
        start: u64,
        len: u64,
        mode: u64,
    }
    let mut request = Request {
        start,
        len,
        mode: u64::from(protect),
    };
    if unsafe { libc::ioctl(fd, UFFDIO_WRITEPROTECT, &mut request) } != 0 {
        let error = std::io::Error::last_os_error();
        eprintln!("agentvfs: backend UFFDIO_WRITEPROTECT failed: {error}");
        return Err(error);
    }
    Ok(())
}

fn agentvfs_cow_agent_loop(
    uffd: std::os::fd::OwnedFd,
    mut stream: std::os::unix::net::UnixStream,
    regions: Vec<(u64, u64, u64)>,
) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use vmm_sys_util::sock_ctrl_msg::ScmSocket;

    loop {
        let mut message = [0u8; 17];
        let (bytes, upper) = match stream.recv_with_fd(&mut message) {
            Ok(result) => result,
            Err(error) => {
                eprintln!("agentvfs: backend COW recv failed: {error}");
                return Err(error.into());
            }
        };
        if bytes == 0 {
            return Ok(());
        }
        if bytes != message.len() {
            return Err(std::io::Error::other("short COW command"));
        }
        let offset = u64::from_ne_bytes(message[1..9].try_into().unwrap());
        let len = u64::from_ne_bytes(message[9..17].try_into().unwrap());
        if len == 0 || len % AGENTVFS_COW_PAGE as u64 != 0 {
            return Err(std::io::Error::other(format!(
                "invalid COW mapping length: {len:#x}"
            )));
        }
        match message[0] {
            AGENTVFS_COW_CMD_REMAP => {
                let upper =
                    upper.ok_or_else(|| std::io::Error::other("COW REMAP lacks upper fd"))?;
                let (base, _size, region_offset) = regions
                    .iter()
                    .find(|(_, size, region_offset)| {
                        offset >= *region_offset
                            && offset
                                .checked_add(len)
                                .is_some_and(|end| end <= region_offset + size)
                    })
                    .copied()
                    .ok_or_else(|| std::io::Error::other("COW range outside mem table"))?;
                let address = base + offset - region_offset;
                let mapped = unsafe {
                    libc::mmap(
                        address as *mut libc::c_void,
                        len as usize,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED | libc::MAP_FIXED,
                        upper.as_raw_fd(),
                        offset as libc::off_t,
                    )
                };
                if mapped == libc::MAP_FAILED {
                    return Err(std::io::Error::last_os_error());
                }
                let mut response = [0u8; 17];
                response[0] = AGENTVFS_COW_EVT_MAPPED;
                response[1..9].copy_from_slice(&offset.to_ne_bytes());
                response[9..17].copy_from_slice(&len.to_ne_bytes());
                stream.write_all(&response)?;
            }
            AGENTVFS_COW_CMD_WAKE => {
                let (base, _size, region_offset) = regions
                    .iter()
                    .find(|(_, size, region_offset)| {
                        offset >= *region_offset
                            && offset
                                .checked_add(len)
                                .is_some_and(|end| end <= region_offset + size)
                    })
                    .copied()
                    .ok_or_else(|| std::io::Error::other("COW wake outside mem table"))?;
                let address = base + offset - region_offset;
                if let Err(error) =
                    agentvfs_cow_write_protect(uffd.as_raw_fd(), address, len, false)
                {
                    eprintln!("agentvfs: backend COW WP clear failed: {error}");
                    return Err(error);
                }
            }
            other => {
                return Err(std::io::Error::other(format!(
                    "unknown COW command {other}"
                )));
            }
        }
    }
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
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<std::os::fd::RawFd>() as _) as usize;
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
    fn map(
        &mut self,
        foffset: u64,
        moffset: u64,
        len: u64,
        flags: u64,
        fd: RawFd,
    ) -> std::io::Result<()> {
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
    let Some(backend) = backend else {
        return Ok(());
    };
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
// === AGENTVFS LOCAL CHANGE BEGIN: p118 notify-channel park/complete ===
// The device-initiated invalidation push channel (spec:
// docs/superpowers/specs/2026-10-17-agentvfs-p118-notify-channel-design.md).
// The guest pre-posts a pool of long-lived LISTEN requests on the hiprio
// queue; `process_queue`'s intercept parks them here (no handle_message,
// no add_used — the reply is owed later) and completes one when a batch
// arrives (first consumer: the AgentVfs swap paths, via the NotifySink
// adapter the backend installs into the mounted AgentVfs). The pool is
// bounded: NOTIFY_PARKED_CAP mirrors the guest's 4-deep post pool, and a
// LISTEN past the cap is completed on the spot with -EMFILE instead of
// parking (a malicious guest must not strand unbounded chains here).
//
// Locking: `inner` (parked + pending) is short-held and NEVER held across
// the vring guard; the vring-0 guard is taken only inside the completion
// gate, so at most one thread ever waits on it. `process_queue`'s park
// path already holds vring 0's guard (listens only arrive on the hiprio
// queue) and drains under it; the push path (swap thread) and the DESTROY
// teardown take the guard from the stashed clone. No path holds `inner`
// while taking the vring guard, so the order cannot invert against the
// worker's (guard → inner) order.
const NOTIFY_PENDING_CAP: usize = 64;

/// The parked-LISTEN pool cap. The patched guest pre-posts a pool of
/// `FUSE_AGENTVFS_NOTIFY_POOL` = 4 LISTENs and re-posts one only after
/// its completion (`fuse_agentvfs_notify_done`), so an honest guest never
/// has more than 4 in flight — the daemon enforces the same bound
/// host-side, because the guest alone controls how many chains it posts
/// and an unbounded `push_back` would let a malicious guest strand
/// unbounded host memory in parked chains. A LISTEN arriving at the cap
/// (`park`) is completed IMMEDIATELY with a deterministic -EMFILE
/// header-only error reply — never parked, no apply-ack debt, no state
/// pollution — and the guest's done path resolves any error completion
/// as free-and-never-repost, so a flood retires itself. The quiesce and
/// teardown drains are untouched by the cap: they resolve parked listens
/// without ever admitting new ones.
const NOTIFY_PARKED_CAP: usize = 4;

/// p124 wire-debug gate (`AGENTVFS_P124DEBUG=1`): tagged logs at the
/// channel enqueue/delivery points, mirroring the agentvfs-side
/// `[P124DEBUG]` batch-build lines. Cached once; a miss is free.
fn p124_debug() -> bool {
    static G: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *G.get_or_init(|| std::env::var("AGENTVFS_P124DEBUG").as_deref() == Ok("1"))
}

/// A parked LISTEN, minus its chain: everything the completion planner
/// needs. The chain rides alongside in `ParkedListen`.
#[derive(Clone, Copy, Debug)]
struct ListenCore {
    unique: u64,
    head_index: u16,
    max_payload: u64,
}

/// One parked LISTEN: the hiprio avail slot the daemon consumed without
/// replying. The chain is parked past the loop iteration SOUNDLY: it owns
/// its `GuestMemoryLoadGuard` (Arc-backed), so the guest memory it
/// references outlives the kick section. `None` only under test — the
/// fake-sink unit tests seed cores without chains and skip the write.
struct ParkedListen {
    core: ListenCore,
    chain: Option<DescriptorChain<GuestMemoryLoadGuard<AgentVfsMmap>>>,
}

/// What the receive path (`park`) did with one LISTEN. `Rejected` carries
/// the deterministic errno the guest is told (the wire value, negative)
/// and the exact framed reply bytes — the real path writes them into the
/// chain before returning the descriptor; tests assert them.
#[derive(Debug)]
enum ListenPark {
    /// Parked; the reply is owed later (batch arrival or teardown).
    Parked,
    /// The parked pool was full: the LISTEN was never parked, its
    /// descriptor was completed immediately with the header-only error
    /// reply, and no apply-ack state was touched.
    Rejected { errno: i32, reply: Vec<u8> },
}

/// The channel state: parked listens — bounded by [`NOTIFY_PARKED_CAP`]
/// (4, the guest's own pool; a LISTEN past the cap is completed
/// immediately with -EMFILE, never parked) — and event batches that
/// arrived with nothing parked (mount ramp, repost lag), capped at
/// [`NOTIFY_PENDING_CAP`] — overflow coalesces to ONE INVALIDATE_ALL
/// batch, the spec §3 honesty escape.
#[derive(Default)]
struct NotifyInner {
    parked: VecDeque<ParkedListen>,
    pending: VecDeque<agentvfs::notify::NotifyBatch>,
}

/// p124-ack: the completed-but-unapplied counter and its wakeup. The
/// counter is incremented per batch written to a parked listen and
/// decremented per re-post (a park of an already-posted cookie). The
/// condvar guards the wake against `NotifyInner`'s mutex (the waiter
/// sleeps holding it; park/teardown notify under it).
#[derive(Default)]
struct ApplyAck {
    in_flight: std::sync::atomic::AtomicUsize,
    cv: std::sync::Condvar,
}

impl ApplyAck {
    fn delivered(&self, n: usize) {
        self.in_flight
            .fetch_add(n, std::sync::atomic::Ordering::AcqRel);
    }

    /// One re-post arrived: one delivered batch is applied (the guest's
    /// `fuse_agentvfs_notify_done` applies the batch, THEN reposts).
    /// Holds `inner` across the decrement + notify so the waiter's
    /// predicate check and its condvar sleep cannot lose the wakeup.
    /// Clamped at zero: the INITIAL pool posts park with no delivered
    /// debt — an unclamped fetch_sub would wrap the counter and every
    /// subsequent wait would time out forever.
    fn ack_one(&self, inner: &Mutex<NotifyInner>) {
        let _guard = inner.lock().unwrap();
        if self.in_flight.load(std::sync::atomic::Ordering::Acquire) > 0 {
            self.in_flight
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            self.cv.notify_all();
        }
    }

    /// The channel is going down (teardown): nothing is applied-owed any
    /// more — the guest resolves every listen as channel-closed. Zeroes
    /// the debt and wakes all waiters (same lost-wakeup discipline).
    fn drain(&self, inner: &Mutex<NotifyInner>) {
        let _guard = inner.lock().unwrap();
        self.in_flight.store(0, std::sync::atomic::Ordering::SeqCst);
        self.cv.notify_all();
    }

    /// Block until every delivered batch is applied (the counter reads
    /// zero) or `deadline` passes. The zero check alone covers every
    /// short-circuit: nothing was ever delivered (never-live channel),
    /// and a torn-down channel had its debt drained to zero. Locking:
    /// the waiter sleeps holding `inner` (released inside wait_timeout);
    /// the notifiers hold `inner` across their state change + notify.
    fn wait(&self, inner: &Mutex<NotifyInner>, deadline: std::time::Instant) -> bool {
        let mut guard = inner.lock().unwrap();
        loop {
            if self.in_flight.load(std::sync::atomic::Ordering::Acquire) == 0 {
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (g, res) = self.cv.wait_timeout(guard, deadline - now).unwrap();
            guard = g;
            if res.timed_out() && self.in_flight.load(std::sync::atomic::Ordering::Acquire) != 0 {
                return false;
            }
        }
    }
}

/// The completion planner (pure; unit-tested): pair pending batches with
/// parked listens FIFO and encode each reply — `OutHeader ‖ batch` framed
/// by `agentvfs::notify::encode_reply` against the parked request's
/// `max_payload`. Consumes exactly min(parked, pending) of each.
fn plan_completions(
    parked: &mut VecDeque<ParkedListen>,
    pending: &mut VecDeque<agentvfs::notify::NotifyBatch>,
) -> Vec<(ParkedListen, Vec<u8>)> {
    let mut out = Vec::new();
    while let (Some(p), Some(batch)) = (parked.front(), pending.front()) {
        let core = p.core;
        if p124_debug() {
            warn!(
                "[P124DEBUG] channel deliver listen_unique={} bytes_budget={} records={} records={:?}",
                core.unique,
                core.max_payload,
                batch.records().len(),
                batch.records()
            );
        }
        let bytes = agentvfs::notify::encode_reply(core.unique, core.max_payload, batch);
        if p124_debug() {
            warn!(
                "[P124DEBUG] channel deliver encoded listen_unique={} wire_bytes={}",
                core.unique,
                bytes.len()
            );
        }
        out.push((parked.pop_front().expect("front just checked"), bytes));
        pending.pop_front().expect("front just checked");
    }
    out
}

/// The teardown planner: every parked listen resolves with
/// `error = -ECONNABORTED`, no body — the guest frees it and never
/// reposts (the "channel closed" shape).
fn plan_teardown(parked: &mut VecDeque<ParkedListen>) -> Vec<(ParkedListen, Vec<u8>)> {
    let mut out = Vec::new();
    while let Some(p) = parked.pop_front() {
        let bytes = agentvfs::notify::encode_teardown(p.core.unique);
        out.push((p, bytes));
    }
    out
}

/// The daemon-side channel: the queues of parked listens and pending
/// batches, the stashed queue-0 vring completions go through, and the
/// completion gate. Shared `Arc` between the backend (park/teardown) and
/// the sink adapter the mounted AgentVfs holds (push).
struct NotifyChannel {
    inner: Mutex<NotifyInner>,
    /// p124-ack: batches DELIVERED to the guest whose re-post (the guest
    /// reposts a LISTEN only after `fuse_agentvfs_notify_apply` walked
    /// the batch) has not arrived yet — completed-but-unapplied. The
    /// swap path waits on this going to zero so a rollback's reply can
    /// never outrun its own invalidation.
    ack: ApplyAck,
    // p120 channel-liveness flag: the shared flag the mounted AgentVfs
    // holds a clone of (installed with the sink). TRUE from the guest's
    // FIRST parked LISTEN — the late-but-safe arming signal: the INIT
    // bit alone proves only negotiation, a park proves the patched
    // guest actually uses the channel; a stock guest never parks, so a
    // notify-armed daemon against it never lifts the reply TTLs. FALSE
    // again from any teardown drain (DESTROY, daemon-shutdown,
    // quiesce-window) — a torn-down channel drops the lift and the
    // ATTR_UPDATE offers immediately; the TTL revalidation backstop is
    // the floor on both edges.
    live: Arc<AtomicBool>,
    /// The queue-0 vring, cloned out of the backend's stash at the first
    /// park (the kick that delivered the listen initialized the stash).
    /// Completions take its guard; the same guard shape the p12 save
    /// drain uses.
    vring0: std::sync::OnceLock<VringMutex<AgentVfsGuestMem>>,
    /// One completion driver at a time: the push path `try_lock`s it and
    /// leaves the batch pending on contention (a later push, park, or
    /// teardown drains it — the guest keeps ≤ [`NOTIFY_PARKED_CAP`] listens
    /// parked (enforced host-side; a past-cap LISTEN is completed with
    /// -EMFILE, not parked) and reposts on completion, so nothing waits
    /// forever).
    gate: Mutex<()>,
    /// Set across the device-state transfer's quiesce window: pushes keep
    /// queueing but do not complete (the transfer owns every vring guard;
    /// writing into guest RAM mid-transfer would race the image).
    paused: AtomicBool,
}

impl NotifyChannel {
    fn new() -> Self {
        NotifyChannel {
            inner: Mutex::new(NotifyInner::default()),
            ack: ApplyAck::default(),
            live: Arc::new(AtomicBool::new(false)),
            vring0: std::sync::OnceLock::new(),
            gate: Mutex::new(()),
            paused: AtomicBool::new(false),
        }
    }

    /// Park one listen (called from the intercept, under vring 0's guard
    /// — listens only arrive on the hiprio queue). A pending batch that
    /// was waiting for a parked listen drains immediately: the guest is
    /// always owed its invalidations at the first opportunity.
    ///
    /// The admission check and the `push_back` are one `inner` section —
    /// the pool can only ever be observed-and-mutated atomically (and the
    /// only park caller holds queue 0's guard, which every completion
    /// also takes). A LISTEN at [`NOTIFY_PARKED_CAP`] is rejected: its
    /// descriptor is completed on the spot with a deterministic -EMFILE
    /// header-only reply (never a silent drop), no live/ack/parked state
    /// is touched, and any owed pending batch still drains.
    fn park(
        &self,
        core: ListenCore,
        chain: Option<DescriptorChain<GuestMemoryLoadGuard<AgentVfsMmap>>>,
        vring0: &VringMutex<AgentVfsGuestMem>,
        vring_state: &mut std::sync::MutexGuard<'_, VringState<AgentVfsGuestMem>>,
    ) -> ListenPark {
        let _ = self.vring0.set(vring0.clone());
        let had_pending = {
            let mut inner = self.inner.lock().unwrap();
            // The parked-pool cap (host-side mirror of the guest's
            // 4-deep pool): a LISTEN past it is completed immediately,
            // deterministically, and never parked.
            if inner.parked.len() >= NOTIFY_PARKED_CAP {
                let had_pending = !inner.pending.is_empty();
                drop(inner);
                let errno = -libc::EMFILE;
                let reply = agentvfs::notify::encode_error(core.unique, errno);
                // Complete the rejected descriptor — write + used-ring
                // return, the exact completion every reply rides. With no
                // chain (fake-sink tests) nothing is written; the reply
                // bytes ride home on the return value.
                if let Some(chain) = chain {
                    complete_reply(
                        &ParkedListen {
                            core,
                            chain: Some(chain),
                        },
                        &reply,
                        vring_state,
                    );
                }
                // The channel's delivery duty is not the reject's to
                // wedge: a batch owed since before this LISTEN still
                // drains (same `had_pending` shape the park path uses).
                if had_pending {
                    self.complete_with_guard(vring_state);
                }
                debug!(
                    "agentvfs: notify: parked-pool full (cap {NOTIFY_PARKED_CAP}) — LISTEN unique={} rejected with {errno}",
                    core.unique
                );
                return ListenPark::Rejected { errno, reply };
            }
            inner.parked.push_back(ParkedListen { core, chain });
            !inner.pending.is_empty()
        };
        // p120 channel-liveness flag: the first parked listen (and every
        // one after — idempotent) is the TTL lift's arming edge on the
        // AgentVfs side. A REJECTED listen is not a parked one — arming
        // stays a park-only effect (at the cap the flag is already true
        // from the pool that filled it).
        self.live.store(true, Ordering::Release);
        agentvfs::census::stage_gauge(agentvfs::census::Stage::NotifyParked, 0);
        // p124-ack: a parked listen here is a RE-POST — the guest applied
        // the batch the completed cookie carried (fuse_agentvfs_notify_
        // done: apply, then repost). Retire one delivered batch and wake
        // the swap path's apply-ack waiter. The INITIAL pool posts never
        // had a delivery, so the saturating floor matters. A rejected
        // LISTEN is no such proof — it is skipped with everything else.
        self.ack.ack_one(&self.inner);
        if had_pending {
            self.complete_with_guard(vring_state);
        }
        ListenPark::Parked
    }

    /// p124-ack: block until every batch delivered to the guest has been
    /// applied (re-posted) or the timeout expires. True = drained (or
    /// nothing owed: never-live / torn-down). Never takes the vring
    /// guard; the waiter sleeps on ApplyAck's condvar holding `inner`
    /// (released while waiting) — park/teardown notify under that same
    /// mutex, so no wakeup is lost.
    fn wait_applied(&self, timeout: std::time::Duration) -> bool {
        self.ack
            .wait(&self.inner, std::time::Instant::now() + timeout)
    }

    /// p124: drop every QUEUED-UNDELIVERED attr-only batch (see
    /// `NotifyBatch::attr_only` / the `NotifySink` trait doc). Called at
    /// the daemon's swap point: the drained rollback SIGSTOPs the guest's
    /// notify worker, so the worker finds the swap's INVAL batch first at
    /// GO instead of replaying stale pre-swap attr refreshes ahead of it.
    /// INVAL/INVAL_ALL/mixed batches are never dropped; returns the
    /// dropped batch count. Short `inner` hold; no completion, no vring
    /// guard.
    fn drop_pending_attr_updates(&self) -> usize {
        let dropped = {
            let mut inner = self.inner.lock().unwrap();
            let before = inner.pending.len();
            inner.pending.retain(|b| !b.attr_only());
            before - inner.pending.len()
        };
        if dropped > 0 && p124_debug() {
            warn!("[P124DEBUG] dropped {dropped} queued ATTR_UPDATE batch(es) at the swap point");
        }
        dropped
    }

    /// Push one batch from the swap path (the sink adapter). Nonblocking
    /// by contract: the state lock is short-held, completion only happens
    /// under a `try_lock`ed gate; on contention the batch queues and a
    /// later drain (next push, next parked listen, teardown) delivers it.
    /// Overflow of the pending queue coalesces to ONE INVALIDATE_ALL
    /// batch — never a silent loss (spec §3).
    fn push(&self, batch: agentvfs::notify::NotifyBatch) {
        let complete_now = {
            let mut inner = self.inner.lock().unwrap();
            inner.pending.push_back(batch);
            if inner.pending.len() > NOTIFY_PENDING_CAP {
                warn!(
                    "[P124DEBUG] pending-queue OVERFLOW coalesced to INVALIDATE_ALL (cap {NOTIFY_PENDING_CAP})"
                );
                inner.pending.clear();
                inner
                    .pending
                    .push_back(agentvfs::notify::NotifyBatch::invalidate_all());
                agentvfs::census::stage_gauge(agentvfs::census::Stage::NotifyOverflowCoalesced, 0);
            }
            if p124_debug() {
                warn!(
                    "[P124DEBUG] channel enqueue pending={} parked={} head_records={}",
                    inner.pending.len(),
                    inner.parked.len(),
                    inner
                        .pending
                        .front()
                        .map(|b| b.records().len())
                        .unwrap_or(0)
                );
            }
            !inner.parked.is_empty()
        };
        if !complete_now || self.paused.load(Ordering::Acquire) {
            if p124_debug() {
                warn!(
                    "[P124DEBUG] channel enqueue held (complete_now={complete_now} paused={})",
                    self.paused.load(Ordering::Acquire)
                );
            }
            return;
        }
        self.try_complete();
    }

    /// The push-path completion: gate `try_lock` (contended → leave the
    /// batch pending), then the stashed queue-0 guard (blocking, bounded
    /// by one in-flight kick section), then drain under it.
    fn try_complete(&self) {
        let Ok(_gate) = self.gate.try_lock() else {
            return;
        };
        let Some(vring0) = self.vring0.get() else {
            return;
        };
        let mut vring_state = vring0.get_mut();
        self.complete_with_guard(&mut vring_state);
    }

    /// Drain parked × pending (or teardown everything) under a held
    /// queue-0 guard: build the reply `Writer` from the parked chain —
    /// byte-identical framing to any ordinary reply, same Writer type
    /// `handle_message` uses — then `add_used` + `signal_used_queue`,
    /// the same two calls the loop itself makes.
    fn complete_with_guard(
        &self,
        vring_state: &mut std::sync::MutexGuard<'_, VringState<AgentVfsGuestMem>>,
    ) {
        let pairs = {
            let mut inner = self.inner.lock().unwrap();
            let NotifyInner { parked, pending } = &mut *inner;
            plan_completions(parked, pending)
        };
        // p124-ack: every pair here is a BATCH delivered to the guest —
        // owed until its re-post parks again. Counted here, not in
        // `write_pairs`: the teardown/quiesce drains write through
        // `write_pairs` too, and their replies are error resolutions the
        // guest frees and never re-posts — counting those would rebuild
        // the debt `ApplyAck::drain` just zeroed and strand every later
        // apply-ack wait until the next teardown.
        if !pairs.is_empty() {
            self.ack.delivered(pairs.len());
        }
        self.write_pairs(pairs, vring_state);
    }

    /// Resolve every parked listen with -ECONNABORTED (DESTROY / queue
    /// teardown; spec §2). Takes the stashed queue-0 guard — call paths
    /// that already hold it (the intercept under hiprio) pass their guard
    /// to [`Self::complete_with_guard`] / teardown helpers instead.
    fn teardown(&self) {
        // p120 channel-liveness flag: a torn-down channel drops the
        // AgentVfs's TTL lift and ATTR_UPDATE offers immediately — the
        // backstop on the lift. Both exits clear: the vring-less path
        // (nothing ever completed through queue 0) and the full drain
        // below.
        self.live.store(false, Ordering::Release);
        // p124-ack: a torn-down channel owes nothing — the guest's parked
        // listens resolve as channel-closed (never applied, never
        // reposted). Zero the debt and wake any swap path waiting for it.
        self.ack.drain(&self.inner);
        if self.vring0.get().is_none() {
            // Nothing was ever parked; also the poison-free no-op when
            // the queue-0 stash never initialized.
            let mut inner = self.inner.lock().unwrap();
            inner.parked.clear();
            return;
        }
        let _gate = self.gate.lock().unwrap();
        let vring0 = self.vring0.get().expect("checked Some above");
        let mut vring_state = vring0.get_mut();
        let pairs = {
            let mut inner = self.inner.lock().unwrap();
            plan_teardown(&mut inner.parked)
        };
        self.write_pairs(pairs, &mut vring_state);
    }

    /// Write the planned replies into the parked chains and return the
    /// descriptors, mirroring `process_queue`'s tail exactly (including
    /// the EVENT_IDX notification dance). A chain whose `Writer` cannot
    /// be built is a broken guest descriptor: log, still release the
    /// slot (a wedged queue is the one unacceptable outcome). Ack
    /// accounting is the caller's: batch deliveries count toward the
    /// apply-ack debt ([`Self::complete_with_guard`]); teardown-shaped
    /// error resolutions do not.
    fn write_pairs(
        &self,
        pairs: Vec<(ParkedListen, Vec<u8>)>,
        vring_state: &mut std::sync::MutexGuard<'_, VringState<AgentVfsGuestMem>>,
    ) {
        for (parked, bytes) in &pairs {
            complete_reply(parked, bytes, vring_state);
        }
    }
}

/// The one-listen reply completion: write `bytes` into the parked chain —
/// byte-identical framing to any ordinary reply, same Writer type
/// `handle_message` replies through (the virtio Writer is unbuffered, one
/// `write_all` lands the whole framed reply) — then return the descriptor:
/// `add_used` + `signal_used_queue`, the same two calls the loop itself
/// makes. A chain whose `Writer` cannot be built is a broken guest
/// descriptor: log, still release the slot (a wedged queue is the one
/// unacceptable outcome). No chain (fake-sink unit tests): nothing is
/// written; the used-ring return degrades to the tolerated no-queue
/// error.
fn complete_reply(
    parked: &ParkedListen,
    bytes: &[u8],
    vring_state: &mut std::sync::MutexGuard<'_, VringState<AgentVfsGuestMem>>,
) {
    if let Some(chain) = parked.chain.as_ref() {
        let mem = chain.memory();
        let built = VirtioFsWriter::new(mem, chain.clone()).map(Writer::from);
        match built {
            Ok(mut writer) => {
                let write: std::io::Result<()> = std::io::Write::write_all(&mut writer, bytes);
                if let Err(e) = write {
                    warn!("agentvfs: notify: reply write failed: {e}");
                }
            }
            Err(e) => {
                warn!("agentvfs: notify: reply writer build failed: {e}");
            }
        }
    }
    if vring_state.add_used(parked.core.head_index, 0).is_err() {
        warn!("Couldn't return used descriptors to the ring");
    }
    vring_state.signal_used_queue().unwrap();
}

/// The sink endpoint installed into the mounted AgentVfs: turns the swap
/// paths' batches into channel pushes (the vfs→backend direction; the
/// downcast + install follows the DAX handler precedent).
struct NotifySinkAdapter {
    channel: Arc<NotifyChannel>,
}

impl agentvfs::notify::NotifySink for NotifySinkAdapter {
    fn push(&self, batch: agentvfs::notify::NotifyBatch) {
        self.channel.push(batch);
    }

    fn drop_pending_attr_updates(&self) -> usize {
        self.channel.drop_pending_attr_updates()
    }

    fn wait_applied(&self, timeout: std::time::Duration) -> bool {
        self.channel.wait_applied(timeout)
    }
}
// === AGENTVFS LOCAL CHANGE END ===
// === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15) ===
// Field-level synchronization replaces the outer `Mutex<VhostUserFsBackend>`
// (upstream shape): N vring worker threads — one per request queue, hiprio
// folded into worker 0 — run `process_queue` CONCURRENTLY, so every field a
// kick touches is synchronized on its own. The Phase 6 save drain no longer
// rides that mutex; it is the explicit quiesce/inflight protocol below (see
// set_device_state_fd).
struct VhostUserFsBackend {
    // Phase 15: bool → AtomicBool (set once at feature-negotiation time,
    // read per chain).
    event_idx: AtomicBool,
// === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: per-worker exit eventfds (Phase 15) ===
    // One eventfd pair per worker thread (upstream: a single shared pair):
    // the crate consults `exit_event(thread_index)` per worker and signals
    // each thread's notifier on stop, so one shared pair would wake only
    // the first reader and strand the other workers.
    kill_evts: Vec<(EventConsumer, EventNotifier)>,
    // === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging bitmap (Phase 6) ===
    // Guest memory carries the replaceable dirty bitmap (upstream: the
    // default unit bitmap) so SET_LOG_BASE can install the mmap'd log.
    // Phase 15: set once at SET_MEM_TABLE, cloned out per kick.
    mem: Mutex<Option<AgentVfsGuestMem>>,
    // === AGENTVFS LOCAL CHANGE END ===
    server: Arc<Server<Arc<Vfs>>>,
    // handle request from slave to master
    // === AGENTVFS LOCAL CHANGE BEGIN: virtio-fs DAX SHMEM backend request channel ===
    // Shared so the per-request FsCacheReqHandler can hold a clone of the
    // backend socket while the message loop keeps the original.
    vu_req: Arc<Mutex<Option<Backend>>>,
    // Lazy DAX detection: this backend is constructed BEFORE the root fs is
    // mounted, so the flag is probed on first use and then cached (a mount
    // never loses DAX mid-flight).
    dax_enabled: AtomicBool,
    vfs: Arc<Vfs>,
    // === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: vring stash for the save drain (2026-08-09; per-queue OnceLock slots in Phase 15) ===
    // The live vrings, cloned out of `handle_event`'s argument (the clones
    // share the underlying ring state) so the device-state SAVE can drain
    // submitted-but-unprocessed requests before the fs commit. One
    // OnceLock slot per queue index: with multi-queue serving each
    // worker's `vrings` slice covers only its own queues, and only the
    // owning worker ever initializes its slot — so the steady-state stash
    // touch is a lock-free read, not a shared mutex. See
    // set_device_state_fd.
    vrings: Box<[std::sync::OnceLock<VringMutex<AgentVfsGuestMem>>]>,
    // === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: quiesce drain flag (Phase 15) ===
    // The device-state transfer's quiescence flag: workers check it UNDER
    // their vring guard and leave avail chains in the ring when it is
    // set; the transfer sets it and then acquires every stashed vring
    // guard before committing. That guard rendezvous IS the in-flight
    // drain — a worker that passed the check before the flag landed still
    // holds its guard, and the transfer cannot acquire it until the
    // section ends — so no separate in-flight counter is needed (and none
    // is wanted: it would be a shared mutex across all workers on the
    // per-kick path).
    quiesce: AtomicBool,
    // Total queue count (hiprio + request queues): the SAVE drain waits
    // for that many stash slots — a queue whose first kick is still
    // sitting in its worker's epoll publishes its slot within moments
    // (the worker stashes, then bails on quiesce), and a slot that never
    // appears belongs to a queue that never carried a request.
    num_queues: usize,
    // === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: vring adaptive poll (p73 C) ===
    // Spin budget (µs) applied at the end of a kick section: keep polling
    // the avail ring instead of returning to the eventfd sleep. 0 = off
    // (stock behavior, bit-for-bit). AGENTVFS_VRING_POLL_US at construction;
    // the p74 flip (§4bj) makes 250 the default — `=0` opts out.
    poll_us: u64,
    // === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: p118 notify-channel park/complete ===
    // The park/complete channel + its arming state. The channel is created
    // unconditionally (cheap; inert until a LISTEN is parked); `notify_
    // enabled` is the probe-ONCE cache of the mounted AgentVfs's
    // `notify_enabled()` (the mount lands before the first FUSE request,
    // so the first probe's answer is final). Unlike dax_on it caches BOTH
    // outcomes: notify is default-OFF, so caching only the positive would
    // re-probe the Vfs map on every request of the default posture.
    // Arming also installs the sink the swap paths push through.
    notify: Arc<NotifyChannel>,
    notify_enabled: std::sync::OnceLock<bool>,
    // === AGENTVFS LOCAL CHANGE END ===
}

// === AGENTVFS LOCAL CHANGE BEGIN: vring adaptive poll (p73 C) ===
/// The spin budget (µs), default 250 since the §4bj flip (2026-08-29):
/// the A/B priced the host cost at ~0.2 of one core while the workload is
/// fs-dense and zero when the guest goes quiet (the budget expires 250 µs
/// after the last kick), against serve −23% / wall −5.6% (§4bf) — and the
/// post-compound re-run confirmed both. `AGENTVFS_VRING_POLL_US=0` opts
/// out; unset or unparseable selects the default.
fn vring_poll_us_from_env() -> u64 {
    parse_vring_poll_us(std::env::var("AGENTVFS_VRING_POLL_US").ok())
}

fn parse_vring_poll_us(v: Option<String>) -> u64 {
    v.and_then(|s| s.parse().ok()).unwrap_or(250)
}
// === AGENTVFS LOCAL CHANGE END ===
impl VhostUserFsBackend {
    // === AGENTVFS LOCAL CHANGE BEGIN: DAX enablement probe ===
    // Inserted at the head of the shared impl: `dax_on` (Phase 13)
    // probes-and-caches the mount's DAX flag.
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
    // === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: p118 notify-channel park/complete ===
    /// Probe-ONCE notify arming: true when the mounted root fs is an
    /// AgentVfs with the notify knob on (`AGENTVFS_NOTIFY=1`). First
    /// arming also installs the sink — the swap paths' push endpoint —
    /// into the AgentVfs, completing the vfs↔backend channel wiring
    /// (p120: together with the channel's liveness flag, which the AgentVfs
    /// reads for the conditional reply-TTL lift and the ATTR_UPDATE
    /// offers; the flag itself only turns true at the first parked
    /// listen — `park` — and false again at every teardown drain).
    /// The negative outcome is cached too (the default posture is OFF);
    /// the probe is final because the mount always lands before the
    /// first FUSE request. Inert for stock guests: without a parked
    /// listen every push just queues (and an unpushed queue drains at
    /// teardown).
    fn notify_on(&self) -> bool {
        *self.notify_enabled.get_or_init(|| {
            let fs = self.vfs.first_mounted_backend();
            let on = fs
                .as_ref()
                .and_then(|f| {
                    f.deref()
                        .as_any()
                        .downcast_ref::<agentvfs::AgentVfs>()
                        .map(|av| av.notify_enabled())
                })
                .unwrap_or(false);
            if on {
                if let Some(avfs) = fs
                    .as_ref()
                    .and_then(|f| f.deref().as_any().downcast_ref::<agentvfs::AgentVfs>())
                {
                    avfs.install_notify_sink(
                        Arc::new(NotifySinkAdapter {
                            channel: self.notify.clone(),
                        }),
                        self.notify.live.clone(),
                    );
                }
                info!("agentvfs: vhost-user notify channel armed");
            }
            on
        })
    }
    // === AGENTVFS LOCAL CHANGE END ===
    // There's no way to recover if error happens during processing a virtq, let the caller
    // to handle it.
    // === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging bitmap (Phase 6) ===
    // Signature re-wrapped so the vring state can carry the
    // bitmap-carrying guest memory (upstream: `MutexGuard<VringState>`).
    // Phase 15: `&self` — every field touched here is synchronized on its
    // own, and N workers run this concurrently on disjoint vrings.
    // p118: `queue_index` (0 = hiprio) — the notify intercept parks only
    // queue-0 LISTENs (its completions go to queue 0's used ring; a LISTEN
    // on a request queue falls through to the server's ENOSYS, and the
    // DESTROY drain must never run on queue 0 — its teardown takes the
    // queue-0 stash guard, which the queue-0 worker already holds).
    fn process_queue(
        &self,
        vring_state: &mut MutexGuard<VringState<AgentVfsGuestMem>>,
        queue_index: usize,
    ) -> std::io::Result<bool> {
    // === AGENTVFS LOCAL CHANGE END ===
        // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): process_queue preamble — guest memory cloned from its per-field mutex, per-kick event_idx snapshot ===
        let mut used_any = false;
        // Phase 15: set once at SET_MEM_TABLE; clone the atomic memory
        // handle out from under its per-field mutex.
        let guest_mem = match self.mem.lock().unwrap().clone() {
            Some(m) => m,
            None => return Err(Error::QueueMemoryUnset.into()),
        };
        let event_idx = self.event_idx.load(Ordering::Acquire);

        // === AGENTVFS LOCAL CHANGE END ===
        // === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging bitmap (Phase 6) ===
        let avail_chains: Vec<DescriptorChain<GuestMemoryLoadGuard<AgentVfsMmap>>> = vring_state
        // === AGENTVFS LOCAL CHANGE END ===
        // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): drain-loop head (blank-line junctions around the inserted p118 intercept) ===
            .get_queue_mut()
            .iter(guest_mem.memory())
            .map_err(|_| Error::IterateQueue)?
            .collect();

        for chain in avail_chains {
            used_any = true;

            let head_index = chain.head_index();

        // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: p118 notify-channel intercept ===
            // Park the guest's long-lived LISTENs BEFORE the Server call:
            // no handle_message, no add_used — the reply is owed later,
            // when a batch arrives or the channel tears down. The header
            // peek reads through a throwaway Reader (consuming the real
            // one would desync handle_message); the parked chain stays
            // intact for the reply construction. Disarmed mounts skip the
            // peek entirely: bit-for-bit the stock loop. A peek that
            // cannot even read the header falls through to the stock
            // path — the server owns the proper error reply for a broken
            // chain.
            // Queue discipline: LISTENs only park off the HIPRIO queue
            // (queue 0) — completions write to queue 0's used ring, so a
            // listen arriving on a request queue is the wrong-ring hazard;
            // it falls through to the server's ENOSYS and the guest learns
            // the channel is unusable. The DESTROY drain is the inverse:
            // it must run on a REQUEST queue (its teardown takes the
            // queue-0 stash guard, which a queue-0 worker already holds),
            // and 6.17 maps DESTROY there (fs/fuse virtio_fs_send_req →
            // mq_map); a DESTROY surfacing on queue 0 gets a warn and the
            // stock path (the parked listens then resolve at daemon exit).
            if self.notify_on() {
                if let Ok(mut peek) = Reader::from_descriptor_chain(chain.memory(), chain.clone()) {
                    let header: fuse_backend_rs::abi::fuse_abi::InHeader =
                        peek.read_obj().unwrap_or_default();
                    if header.opcode
                        == fuse_backend_rs::abi::fuse_abi::Opcode::AgentvfsNotifyListen as u32
                    {
                        if queue_index != 0 {
                            // Wrong ring: a parked listen is completed
                            // through queue 0's used ring, so parking a
                            // request-queue chain would corrupt it. Fall
                            // through — the server's unknown-opcode ENOSYS
                            // answers the guest honestly.
                            warn!("agentvfs: notify: LISTEN on request queue {queue_index} — declining to park");
                        } else {
                        // The in-body carries the reply capacity; a body
                        // that will not read degrades to 0 — every reply
                        // then truncates to the ENOBUFS escape (16-byte
                        // header only; the guest sees a failed request and
                        // reposts). The chain's real writable bound is the
                        // Writer's regardless.
                        let max_payload: u64 = peek
                            .read_obj::<fuse_backend_rs::abi::fuse_abi::NotifyListenIn>()
                            .map(|l| l.max_payload)
                            .unwrap_or(0);
                        let core = ListenCore {
                            unique: header.unique,
                            head_index,
                            max_payload,
                        };
                        if self.quiesce.load(Ordering::Acquire) {
                            // The device-state transfer owns the queues:
                            // the p12 fence needs every consumed chain
                            // completed before the commit, so a listen
                            // surfacing here resolves immediately as
                            // "channel closed" instead of parking past
                            // the image.
                            // p120: this resolves EVERY parked listen as
                            // closed (the save drain routes the intercept
                            // here per queue), so it is also a teardown
                            // drain — the AgentVfs's TTL lift drops with
                            // the channel, same as `teardown()`'s own
                            // clear. The apply-ack debt closes here too:
                            // these error resolutions are freed, never reposted.
                            self.notify.live.store(false, Ordering::Release);
                            self.notify.ack.drain(&self.notify.inner);
                            let mut inner = self.notify.inner.lock().unwrap();
                            inner.parked.push_back(ParkedListen {
                                core,
                                chain: Some(chain),
                            });
                            let pairs = plan_teardown(&mut inner.parked);
                            drop(inner);
                            self.notify.write_pairs(pairs, vring_state);
                        } else {
                            // The stashed queue-0 vring: completions take
                            // its guard (initialized by the very kick
                            // that delivered this listen). Park owns the
                            // parked-pool reject too: at the cap it
                            // completes this descriptor immediately with
                            // a deterministic -EMFILE (see
                            // NOTIFY_PARKED_CAP) instead of parking.
                            let vring0 = self.vrings[0].get().expect("hiprio stash at park");
                            if let ListenPark::Rejected { errno, reply } =
                                self.notify.park(core, Some(chain), vring0, vring_state)
                            {
                                debug_assert_eq!(errno, -libc::EMFILE);
                                debug_assert_eq!(reply.len(), 16);
                            }
                        }
                        // The avail slot is consumed; the reply is owed
                        // later. On to the next chain.
                        continue;
                        }
                    }
                    if header.opcode == fuse_backend_rs::abi::fuse_abi::Opcode::Destroy as u32 {
                        if queue_index != 0 {
                            // Teardown: resolve every parked listen with
                            // -ECONNABORTED before the DESTROY is served
                            // (kill condition 4 — the guest's umount drain
                            // waits on them), then let the DESTROY proceed
                            // byte-for-byte as stock (this arm falls
                            // through). The teardown takes the stashed
                            // queue-0 guard; the save drain releases per
                            // queue (see set_device_state_fd) so this cannot
                            // cycle against it. Gated OFF queue 0: the
                            // queue-0 worker already holds that guard (a
                            // 6.17 DESTROY maps to a request queue anyway).
                            self.notify.teardown();
                        } else {
                            warn!("agentvfs: notify: DESTROY on the hiprio queue — skipping the listen drain");
                        }
                    }
                }
            }
            // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): per-chain reader/writer (blank-line junctions around the inserted p118 intercept) ===

            let mem = chain.memory();
            let reader = Reader::from_descriptor_chain(mem, chain.clone())
                .map_err(Error::InvalidDescriptorChain)?;
            let writer = VirtioFsWriter::new(mem, chain.clone())
                .map(|w| w.into())
                .map_err(Error::InvalidDescriptorChain)?;

            // === AGENTVFS LOCAL CHANGE END ===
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
            let vu_req_ref: Option<&mut dyn FsCacheReqHandler> =
                handler.as_mut().map(|h| h as &mut dyn FsCacheReqHandler);
            // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): handle_message with the DAX-capable vu_req_ref; local event_idx snapshot ===

            self.server
                .handle_message(reader, writer, vu_req_ref, None)
                .map_err(Error::ProcessQueue)?;

            if event_idx {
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

            // === AGENTVFS LOCAL CHANGE END ===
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
    // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15) ===
    // Bare Arc (Phase 6 had Arc<Mutex<_>> so the transfer thread could hold
    // the in-flight drain mutex): the crate now calls `handle_event` from N
    // worker threads and the backend's fields are each synchronized, so an
    // outer mutex would be the single serializer the extra queues were
    // added to remove. The drain is the quiesce/inflight protocol on the
    // backend; see set_device_state_fd.
    backend: Arc<VhostUserFsBackend>,
    // Request-queue count (hiprio excluded) and the crate's queue→worker
    // bitmask: one worker thread per request queue, hiprio folded into
    // worker 0. See `queues_per_thread`.
    num_request_queues: usize,
    queues_per_thread: Vec<u64>,
    // === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs device state (Phase 6) ===
    device_state: DeviceStateTransfer,
    // === AGENTVFS LOCAL CHANGE END ===
    // === AGENTVFS LOCAL CHANGE BEGIN: cooperative uffd registration (Phase 9d) ===
    // Set when AGENTVFS_MEMSERVE_SOCK named a handler at SET_MEM_TABLE
    // time; keeps the uffd and the handshake socket alive until the
    // daemon exits. Mutex because `update_memory` is `&self` (Phase 15).
    memserve_reg: Mutex<Option<AgentVfsMemserveReg>>,
    // === AGENTVFS LOCAL CHANGE END ===
}

impl VhostUserFsBackendHandler {
    // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): constructor takes the request-queue count ===
    fn new(vfs: Arc<Vfs>, num_request_queues: usize) -> std::io::Result<Self> {
    // === AGENTVFS LOCAL CHANGE END ===
        // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs device state (Phase 6) ===
        // Stash a clone for the device-state transfer thread before `vfs`
        // moves into `Server::new` below.
        let device_state_vfs = vfs.clone();
        // === AGENTVFS LOCAL CHANGE END ===
        // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15) ===
        let queues_per_thread = queue_worker_map(num_request_queues);
        // One exit eventfd pair per worker thread (see the field note on
        // the backend); `exit_event(thread_index)` hands out clones.
        let mut kill_evts = Vec::with_capacity(num_request_queues);
        for _ in 0..num_request_queues {
            kill_evts.push(
                vmm_sys_util::event::new_event_consumer_and_notifier(
                    vmm_sys_util::event::EventFlag::NONBLOCK,
                )
                .map_err(Error::Epoll)?,
            );
        }
        // === AGENTVFS LOCAL CHANGE END ===
        // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): backend init — atomic event_idx, per-worker kill_evts, mutexed mem ===
        let backend = VhostUserFsBackend {
            event_idx: AtomicBool::new(false),
            kill_evts,
            mem: Mutex::new(None),
            server: Arc::new(Server::new(vfs.clone())),
            // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: virtio-fs DAX SHMEM backend request channel ===
            // Lazy detection (the mount lands after this constructor):
            // probed on first use via dax_on().
            vu_req: Arc::new(Mutex::new(None)),
            dax_enabled: AtomicBool::new(false),
            vfs,
            // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: vring stash for the save drain (2026-08-09; per-queue OnceLock slots in Phase 15) ===
            vrings: (0..1 + num_request_queues)
                .map(|_| std::sync::OnceLock::new())
                .collect(),
            // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: quiesce drain flag (Phase 15) ===
            quiesce: AtomicBool::new(false),
            num_queues: 1 + num_request_queues,
            // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: vring adaptive poll (p73 C) ===
            poll_us: vring_poll_us_from_env(),
            // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: p118 notify-channel park/complete ===
            notify: Arc::new(NotifyChannel::new()),
            notify_enabled: std::sync::OnceLock::new(),
            // === AGENTVFS LOCAL CHANGE END ===
        };

        Ok(VhostUserFsBackendHandler {
            // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15) ===
            backend: Arc::new(backend),
            num_request_queues,
            queues_per_thread,
            // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs device state (Phase 6) ===
            device_state: DeviceStateTransfer {
                vfs: device_state_vfs,
                outcome: Mutex::new(None),
            },
            // === AGENTVFS LOCAL CHANGE END ===
            // === AGENTVFS LOCAL CHANGE BEGIN: cooperative uffd registration (Phase 9d) ===
            memserve_reg: Mutex::new(None),
            // === AGENTVFS LOCAL CHANGE END ===
        })
    }
    // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15) ===

    /// One kick's processing section — runs under the vring guard and the
    /// in-flight accounting of `handle_event` (the section boundaries are
    /// the drain protocol's unit of quiescence).
    fn process_kick(
        &self,
        vring_state: &mut MutexGuard<VringState<AgentVfsGuestMem>>,
        queue_index: usize,
    ) -> VhostUserBackendResult<()> {
        if self.backend.event_idx.load(Ordering::Acquire) {
            // vm-virtio's Queue implementation only checks avail_index
            // once, so to properly support EVENT_IDX we need to keep
            // calling process_queue() until it stops finding new
            // requests on the queue.
            loop {
                vring_state.disable_notification().unwrap();
                self.backend.process_queue(vring_state, queue_index)?;
                if !vring_state.enable_notification().unwrap() {
                    break;
                }
            }
        } else {
            // Without EVENT_IDX, a single call is enough.
            self.backend.process_queue(vring_state, queue_index)?;
        }
        // --- p73 C: vring adaptive poll (a sub-region of the enclosing
        // Phase 15 block; the sync checker cannot nest marker pairs, so
        // this one is deliberately plain commentary) ---
        // The queue just went quiet; spin-poll it for up to poll_us before
        // returning to the eventfd sleep. Notifications stay ENABLED during
        // the spin (the drain loop above re-enabled them), so a concurrent
        // kick still wakes the worker — polling only shortens the path for
        // arrivals inside the budget window. Safe at any budget.
        let budget = self.backend.poll_us;
        if budget > 0 {
            let deadline = std::time::Instant::now() + std::time::Duration::from_micros(budget);
            loop {
                agentvfs::census::stage_gauge(agentvfs::census::Stage::VringPollSpin, 0);
                if self.backend.process_queue(vring_state, queue_index)? {
                    agentvfs::census::stage_gauge(agentvfs::census::Stage::VringPollHit, 0);
                    break; // found work; the next kick section continues it
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::hint::spin_loop();
            }
        }
        // --- p73 C end ---
        Ok(())
    }
    // === AGENTVFS LOCAL CHANGE END ===
}

// === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15) ===
// The direct (non-Mut) trait: every method takes `&self`. The crate's
// blanket `impl VhostUserBackend for RwLock<T: VhostUserBackendMut>` takes
// a WRITE guard around `handle_event`, which would serialize the N vring
// workers this phase adds; field-level interior mutability sidesteps it.
impl VhostUserBackend for VhostUserFsBackendHandler {
// === AGENTVFS LOCAL CHANGE END ===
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

    // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): num_queues — 1 hiprio + N request queues (upstream: the NUM_QUEUES constant) ===
    fn num_queues(&self) -> usize {
        // === AGENTVFS LOCAL CHANGE === (Phase 15): 1 hiprio + N request
        // queues (upstream: the NUM_QUEUES = 2 constant).
        1 + self.num_request_queues
    }
    // === AGENTVFS LOCAL CHANGE END ===

    fn max_queue_size(&self) -> usize {
        QUEUE_SIZE
    }
    // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15) ===

    // One worker thread per request queue, hiprio folded into worker 0
    // (crate default: a single worker for all queues). The crate spawns
    // one `vring_worker` per entry and hands each its masked vrings.
    fn queues_per_thread(&self) -> Vec<u64> {
        self.queues_per_thread.clone()
    }
    // === AGENTVFS LOCAL CHANGE END ===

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
        let mut feats = VhostUserProtocolFeatures::MQ
            | VhostUserProtocolFeatures::BACKEND_REQ
            | VhostUserProtocolFeatures::DEVICE_STATE
            | VhostUserProtocolFeatures::LOG_SHMFD;
        if self.backend.dax_on() {
            // SHMEM: the map/unmap channel. REPLY_ACK: forces the
            // SHMEM_MAP sender to wait for the VMM's ack — the fence that
            // makes the restore-time re-map complete before the guest can
            // resume and touch the window.
            feats |= VhostUserProtocolFeatures::SHMEM | VhostUserProtocolFeatures::REPLY_ACK;
        }
        feats
        // === AGENTVFS LOCAL CHANGE END ===
    }

    // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): set_event_idx and update_memory take &self (per-field synchronization) ===
    fn set_event_idx(&self, _enabled: bool) {
        // Upstream behavior preserved: the flag is only ever driven to
        // `true` here (frontends that negotiate EVENT_IDX set it once).
        self.backend.event_idx.store(true, Ordering::Release);
    }

    fn update_memory(
        &self,
    // === AGENTVFS LOCAL CHANGE END ===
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
        if std::env::var_os(AGENTVFS_COW_BACKEND_SOCK_ENV).is_some() {
            let mut memserve_reg = self.memserve_reg.lock().unwrap();
            if memserve_reg.is_some() {
                warn!("agentvfs: second SET_MEM_TABLE with {AGENTVFS_COW_BACKEND_SOCK_ENV} set; keeping the first COW registration");
            } else {
                match agentvfs_cow_register(&mem) {
                    Ok(reg) => {
                        *memserve_reg = reg;
                        info!("agentvfs: mem-table VMAs registered with COW coordinator ({AGENTVFS_COW_BACKEND_SOCK_ENV})");
                    }
                    Err(e) => {
                        eprintln!("agentvfs: {AGENTVFS_COW_BACKEND_SOCK_ENV} is set but COW registration failed: {e} — exiting: an unregistered backend would silently corrupt the restored guest");
                        std::process::exit(1);
                    }
                }
            }
        } else if std::env::var_os(AGENTVFS_MEMSERVE_SOCK_ENV).is_some() {
            let mut memserve_reg = self.memserve_reg.lock().unwrap();
            if memserve_reg.is_some() {
                warn!("agentvfs: second SET_MEM_TABLE with {AGENTVFS_MEMSERVE_SOCK_ENV} set; keeping the first uffd registration");
            } else {
                match agentvfs_memserve_register(&mem) {
                    Ok(reg) => {
                        *memserve_reg = reg;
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
        // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): update_memory stores into the mutexed mem slot; set_backend_req_fd takes &self ===
        *self.backend.mem.lock().unwrap() = Some(mem);
        Ok(())
    }

    fn set_backend_req_fd(&self, vu_req: Backend) {
    // === AGENTVFS LOCAL CHANGE END ===
        // === AGENTVFS LOCAL CHANGE BEGIN: virtio-fs DAX SHMEM backend request channel ===
        let be = &self.backend;
        *be.vu_req.lock().unwrap() = Some(vu_req);
        info!(
            "agentvfs: backend-req channel up (dax_enabled={})",
            be.dax_on()
        );
        // Channel-after-blob order: a state blob carrying DAX mappings is
        // still pending — re-establish them now (no-op otherwise).
        if be.dax_on() {
            if let Err(e) = maybe_restore_dax_mappings(&be.vu_req, &self.device_state.vfs) {
                eprintln!("agentvfs: DAX mapping restore at channel setup failed: {e}");
            }
        }
        // === AGENTVFS LOCAL CHANGE END ===
    }

        // === AGENTVFS LOCAL CHANGE BEGIN: per-worker exit eventfds (Phase 15) ===
    fn exit_event(&self, thread_index: usize) -> Option<(EventConsumer, EventNotifier)> {
        // FIXME: need to patch vhost-user-backend to return KILL_EVENT
        // so that daemon stop event gets popped up.
        // One pair per worker thread — the crate consults this per worker
        // and signals each thread's own notifier on stop; a single shared
        // eventfd would be drained by the first reader and strand the rest.
        let (consumer, notifier) = &self.backend.kill_evts[thread_index];
        Some((consumer.try_clone().unwrap(), notifier.try_clone().unwrap()))
        // === AGENTVFS LOCAL CHANGE END ===
    }

    // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): handle_event takes &self ===
    fn handle_event(
        &self,
        device_event: u16,
        evset: EventSet,
    // === AGENTVFS LOCAL CHANGE END ===
        // === AGENTVFS LOCAL CHANGE BEGIN: dirty-page logging bitmap (Phase 6) ===
        vrings: &[VringMutex<AgentVfsGuestMem>],
        // === AGENTVFS LOCAL CHANGE END ===
        // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): live thread_id (selects the worker's queue-mask row) ===
        thread_id: usize,
    // === AGENTVFS LOCAL CHANGE END ===
    ) -> VhostUserBackendResult<()> {
        if evset != EventSet::IN {
            return Err(Error::HandleEventNotEpollIn.into());
        }

        // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15) ===
        // The crate pins each vring to exactly one worker via the
        // `queues_per_thread` bitmask, so no two workers race a ring; the
        // device-state transfer thread is the only other contender.
        // device_event is the ring's position in THIS worker's slice (the
        // crate registers the kick with the slice position as the event
        // token); the global queue index — the stash slot — is the
        // (slice_pos + 1)-th set bit of the worker's mask.
        let worker_mask = self.queues_per_thread[thread_id];
        let slice_pos = device_event as usize;
        if slice_pos >= worker_mask.count_ones() as usize {
            return Err(Error::HandleEventUnknownEvent.into());
        }
        let vring_index = queue_index_of(worker_mask, slice_pos);
        if vring_index == HIPRIO_QUEUE_EVENT as usize {
            debug!("HIPRIO_QUEUE_EVENT");
        }

        // Per-queue vring stash for the save drain (2026-08-09; OnceLock
        // slots in Phase 15 — each slot is initialized only by the owning
        // worker, so the steady-state touch here is a lock-free read). The
        // clones share the underlying ring state with the event loop's
        // handles. Stash BEFORE the quiesce check: a kick consumed while
        // the transfer waits still publishes its vring slot.
        let _ = self.backend.vrings[vring_index].get_or_init(|| vrings[slice_pos].clone());
        // === AGENTVFS LOCAL CHANGE END ===
        // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): vring taken by slice position (upstream: match on device_event) ===

        let mut vring_state = vrings[slice_pos].get_mut();

        // === AGENTVFS LOCAL CHANGE END ===
        // === AGENTVFS LOCAL CHANGE BEGIN: quiesce drain flag (Phase 15) ===
        // The quiesce check is UNDER this vring's guard and every
        // processing section runs to completion holding it; the transfer
        // thread sets quiesce and must then acquire every stashed vring
        // guard before it can commit — so a worker that passed the check
        // before the flag landed still holds this guard, and the transfer
        // blocks on it until the section ends. The guard rendezvous is the
        // whole in-flight drain; no counter rides the per-kick path.
        if self.backend.quiesce.load(Ordering::Acquire) {
            // Leave avail chains in the ring; the transfer's drain
            // process_queue picks them up before the fs commit.
            return Ok(());
        }
        self.process_kick(&mut vring_state, vring_index)
        // === AGENTVFS LOCAL CHANGE END ===
    }
    // === AGENTVFS LOCAL CHANGE BEGIN: AgentVfs device state (Phase 6; Phase 15 drain) ===
    /// Phase 6 (Track A) `VHOST_USER_SET_DEVICE_STATE_FD`: validate the
    /// phase, then spawn the transfer thread and reply `Ok(None)`
    /// immediately — QEMU does not touch the pipe until the reply lands,
    /// so transfer I/O on this request thread would deadlock. Phase 15:
    /// the thread drains via the backend's quiesce flag + vring-guard
    /// rendezvous (QEMU already stopped the vrings) instead of holding a
    /// backend-wide mutex across the transfer; the outcome is recorded
    /// in the slot for `check_device_state`.
    fn set_device_state_fd(
        &self,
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
                // --- drain in-flight requests across the save (2026-08-09; quiesce/inflight protocol, Phase 15) ---
                // (plain commentary, not a marker pair: the enclosing
                // Phase 6/15 device-state block already covers this span
                // and the sync checker cannot nest)
                // The fence is unchanged: finish every submitted request
                // before the commit, so at the queue-state fence
                // {requests complete} == {completions in the image} ==
                // {writes in the commit} — a completion landing in guest
                // RAM after the fs commit would be a lost write (visible
                // post-restore, absent from the checkpoint). Phase 15
                // replaces the backend-wide mutex (which would serialize
                // the N workers this phase adds) with an explicit
                // protocol: `quiesce` blocks NEW processing sections (the
                // workers check it under their vring guard), and the
                // per-vring guard rendezvous below waits out sections
                // already inside — a worker that passed the check before
                // the flag landed still holds its vring guard, which this
                // thread must acquire — and picks up chains
                // submitted-but-unprocessed (kick consumed just before
                // the frontend's vring disable). Commit-side half only: a
                // guest page dirty in the image may be re-flushed
                // post-restore as a NEW request — made safe by the
                // positional O_APPEND write path in agentvfs vfs.rs.
                backend.quiesce.store(true, Ordering::Release);
                if direction == VhostTransferStateDirection::SAVE {
                    // Wait (bounded) for every queue's vring slot: a
                    // request queue's FIRST kick can still be sitting in
                    // its worker's epoll when the guest stops; the worker
                    // consumes it promptly (stashes, then bails on
                    // quiesce). A slot that never appears belongs to a
                    // queue that never carried a request — safe to skip.
                    let want = backend.num_queues;
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(100);
                    loop {
                        let have = backend.vrings.iter().filter(|c| c.get().is_some()).count();
                        if have >= want {
                            break;
                        }
                        if std::time::Instant::now() >= deadline {
                            warn!("agentvfs: device-state save: {have}/{want} vrings stashed after 100ms; draining what arrived (never-kicked queues carry no requests)");
                            break;
                        }
                        thread::sleep(std::time::Duration::from_millis(2));
                    }
                    // Guards in queue-index order (slot order), ONE QUEUE
                    // AT A TIME (p118): each worker holds at most its own
                    // vring's guard, so waiting out live sections cannot
                    // deadlock either way — but the p118 DESTROY teardown
                    // (a worker inside its queue-K section) takes the
                    // stashed queue-0 guard to resolve parked listens.
                    // Holding 0 while waiting for K here would cycle
                    // against it; draining per queue never holds one
                    // guard while waiting for another.
                    for (i, slot) in backend.vrings.iter().enumerate() {
                        let Some(v) = slot.get() else {
                            continue;
                        };
                        let mut g = v.get_mut();
                        if let Err(e) = backend.process_queue(&mut g, i) {
                            warn!("agentvfs: device-state save: drain of queue {i} failed: {e}");
                        }
                    }
                }
                // --- drain protocol end ---
                // --- p118 notify-channel pause (sub-region, plain commentary as above) ---
                // The transfer owns every vring guard across the commit;
                // the notify channel's push-path completion writes into
                // guest RAM through the stashed queue-0 guard, so it must
                // not run mid-transfer — push keeps queueing, completion
                // resumes (and drains) when the transfer ends.
                backend.notify.paused.store(true, Ordering::Release);
                let result = match direction {
                    VhostTransferStateDirection::SAVE => {
                        nydus::agentvfs_device_state_save(&vfs, &mut file)
                    }
                    VhostTransferStateDirection::LOAD => {
                        let r = nydus::agentvfs_device_state_load(&vfs, &mut file);
                        // --- virtio-fs DAX restore re-map (sub-region, plain commentary) ---
                        // Blob-after-channel order: re-establish the blob's
                        // DAX mappings while the guest is still stopped. A
                        // failure must fail the LOAD loudly — a missed
                        // re-map serves the restored guest zero pages.
                        // (Channel-after-blob order is handled in
                        // set_backend_req_fd.)
                        if r.is_ok() && backend.dax_on() {
                            if let Err(e) =
                                maybe_restore_dax_mappings(&backend.vu_req, &vfs)
                            {
                                backend.notify.paused.store(false, Ordering::Release);
                                backend.quiesce.store(false, Ordering::Release);
                                return Err(std::io::Error::other(format!(
                                    "agentvfs: DAX mapping restore failed: {e}"
                                )));
                            }
                        }
                        // --- DAX restore re-map end ---
                        r
                    }
                };
                // Phase 15: transfer done — workers may resume sections.
                // p118: resume notify completions; anything that queued
                // while paused drains on the next push/park/teardown.
                backend.notify.paused.store(false, Ordering::Release);
                backend.quiesce.store(false, Ordering::Release);
                // --- p118 notify-channel pause end ---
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
    // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): request-queue count parameter ===
    // === AGENTVFS LOCAL CHANGE === (Phase 15): request-queue count
    // (hiprio excluded); 1 reproduces the upstream single-worker shape.
    num_request_queues: usize,
    // === AGENTVFS LOCAL CHANGE END ===
) -> std::io::Result<Arc<dyn NydusDaemon>> {
    let vu_daemon = VhostUserDaemon::new(
        String::from("vhost-user-fs-backend"),
        // === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15): bare Arc handler — the crate's RwLock shim write-locks handle_event ===
        // === AGENTVFS LOCAL CHANGE === (Phase 15): bare Arc, not
        // Arc<RwLock<_>> — the crate's RwLock shim write-locks
        // `handle_event`, which would serialize the N vring workers.
        Arc::new(VhostUserFsBackendHandler::new(
            vfs.clone(),
            num_request_queues,
        )?),
        // === AGENTVFS LOCAL CHANGE END ===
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
// === AGENTVFS LOCAL CHANGE BEGIN: multi-queue serving (Phase 15) ===

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vring_poll_us_default_and_optout() {
        // §4bj flip: unset/garbage -> 250 (default-on); explicit 0 opts
        // out; an explicit value is honored.
        assert_eq!(parse_vring_poll_us(None), 250);
        assert_eq!(parse_vring_poll_us(Some("garbage".into())), 250);
        assert_eq!(parse_vring_poll_us(Some("0".into())), 0);
        assert_eq!(parse_vring_poll_us(Some("100".into())), 100);
    }

    #[test]
    fn queue_worker_map_shape() {
        // N = 1: the upstream single-worker shape — hiprio + request queue
        // on one worker thread.
        assert_eq!(queue_worker_map(1), vec![0b11]);
        // N = 2: hiprio + req0 on worker 0, req1 on worker 1.
        assert_eq!(queue_worker_map(2), vec![0b11, 0b100]);
        // N = 4: one worker per request queue, hiprio folded into worker 0.
        assert_eq!(queue_worker_map(4), vec![0b11, 0b100, 0b1000, 0b10000]);
        // Every queue covered exactly once across the map.
        for n in 1..=MAX_REQUEST_QUEUES {
            let map = queue_worker_map(n);
            assert_eq!(map.len(), n);
            let mut covered = 0u64;
            for m in &map {
                assert_eq!(covered & m, 0, "queue served by two workers");
                covered |= m;
            }
            assert_eq!(covered, (1u64 << (n + 1)) - 1, "queue left unserved");
        }
    }

    #[test]
    fn queue_index_math() {
        // Worker 0 (hiprio + req0, mask 0b11): slice pos 0 → queue 0
        // (hiprio), slice pos 1 → queue 1.
        assert_eq!(queue_index_of(0b11, 0), 0);
        assert_eq!(queue_index_of(0b11, 1), 1);
        // Single-queue workers: slice pos 0 → their request queue.
        assert_eq!(queue_index_of(0b100, 0), 2);
        assert_eq!(queue_index_of(0b10000, 0), 4);
        // Round-trip: for every worker of every geometry, the slice
        // positions enumerate exactly the mask's set bits, ascending.
        for n in 1..=MAX_REQUEST_QUEUES {
            for (t, mask) in queue_worker_map(n).iter().enumerate() {
                let queues: Vec<usize> = (0..mask.count_ones() as usize)
                    .map(|pos| queue_index_of(*mask, pos))
                    .collect();
                let expect: Vec<usize> = if t == 0 { vec![0, 1] } else { vec![t + 1] };
                assert_eq!(queues, expect);
            }
        }
    }
}
// === AGENTVFS LOCAL CHANGE END ===
// === AGENTVFS LOCAL CHANGE BEGIN: p118 notify-channel unit tests ===

// Host-only, no VM, no real chains: the channel logic (park/complete
// pairing, overflow coalescing, teardown drain, payload truncation) over
// fake-sink state — seeded parked cores with `chain: None` (the write
// half is skipped; the framing is asserted on the planned bytes) — plus
// the wire format round-trip against the agentvfs-side encoder/decoder.
#[cfg(test)]
mod notify_tests {
    use super::*;
    use agentvfs::notify::NotifySink;

    fn core(unique: u64, max_payload: u64) -> ListenCore {
        ListenCore {
            unique,
            head_index: 7,
            max_payload,
        }
    }

    fn parked(core: ListenCore) -> ParkedListen {
        ParkedListen { core, chain: None }
    }

    fn entries_batch(names: &[&str], parent: u64) -> agentvfs::notify::NotifyBatch {
        let mut b = agentvfs::notify::NotifyBatch::new();
        for n in names {
            b.push_entry(parent, n.as_bytes());
        }
        b
    }

    #[test]
    fn drop_pending_attr_updates_drops_only_attr_only() {
        fn attr_batch(nodeid: u64) -> agentvfs::notify::NotifyBatch {
            let mut b = agentvfs::notify::NotifyBatch::new();
            b.push_attr_update(nodeid, agentvfs::notify::Attr::default(), 30);
            b
        }
        let ch = NotifyChannel::new();
        // Nothing parked: every push queues.
        ch.push(attr_batch(9));
        ch.push(entries_batch(&["a", "b"], 7));
        ch.push(agentvfs::notify::NotifyBatch::invalidate_all());
        let mut mixed = agentvfs::notify::NotifyBatch::new();
        mixed.push_entry(1, b"y");
        mixed.push_attr_update(2, agentvfs::notify::Attr::default(), 30);
        ch.push(mixed);
        assert_eq!(ch.inner.lock().unwrap().pending.len(), 4);

        let dropped = ch.drop_pending_attr_updates();
        assert_eq!(dropped, 1, "exactly the attr-only batch is dropped");
        {
            let inner = ch.inner.lock().unwrap();
            assert_eq!(inner.pending.len(), 3);
            assert_eq!(
                inner.pending[0].records()[0],
                agentvfs::notify::NotifyRecord::InvalEntry {
                    parent: 7,
                    name: b"a".to_vec()
                }
            );
            assert!(
                inner.pending[1].is_invalidate_all(),
                "the coarse escape stays"
            );
            assert!(!inner.pending[2].attr_only(), "mixed batches stay");
        }
        // A second drop is a no-op.
        assert_eq!(ch.drop_pending_attr_updates(), 0);
    }

    /// p124-ack: the wait blocks on a delivered debt, a re-post (ack_one)
    /// wakes it true, a timeout expires false, the teardown drain wakes
    /// true, and a nothing-delivered channel short-circuits true.
    #[test]
    fn apply_ack_wait_repost_timeout_and_drain() {
        let ch = NotifyChannel::new();
        // Nothing delivered: instant true.
        assert!(ch.wait_applied(std::time::Duration::from_millis(10)));

        // Delivered debt: a 30 ms wait expires false.
        ch.ack.delivered(1);
        let t0 = std::time::Instant::now();
        assert!(!ch.wait_applied(std::time::Duration::from_millis(30)));
        assert!(t0.elapsed() >= std::time::Duration::from_millis(25));

        // A re-post (ack_one) wakes the waiter true, well under the bound.
        let ch2 = Arc::new(NotifyChannel::new());
        ch2.ack.delivered(1);
        let wch2 = Arc::clone(&ch2);
        let waiter2 =
            std::thread::spawn(move || wch2.wait_applied(std::time::Duration::from_millis(2000)));
        std::thread::sleep(std::time::Duration::from_millis(20));
        ch2.ack.ack_one(&ch2.inner);
        assert!(waiter2.join().unwrap(), "the re-post ack wakes the waiter");

        // The teardown drain wakes the waiter true as well.
        let ch3 = Arc::new(NotifyChannel::new());
        ch3.ack.delivered(1);
        let wch3 = Arc::clone(&ch3);
        let waiter3 =
            std::thread::spawn(move || wch3.wait_applied(std::time::Duration::from_millis(2000)));
        std::thread::sleep(std::time::Duration::from_millis(20));
        ch3.ack.drain(&ch3.inner);
        assert!(
            waiter3.join().unwrap(),
            "the teardown drain wakes the waiter"
        );
    }

    /// p124-ack: the INITIAL pool posts park with zero delivered debt —
    /// the clamped decrement must not wrap the counter (an unclamped
    /// fetch_sub wrapped AtomicUsize to usize::MAX and every subsequent
    /// apply-ack wait timed out forever on real cells).
    #[test]
    fn apply_ack_pool_posts_do_not_wrap_the_counter() {
        let ch = NotifyChannel::new();
        for _ in 0..4 {
            ch.ack.ack_one(&ch.inner); // the pool posts: zero debt
        }
        assert_eq!(
            ch.ack.in_flight.load(std::sync::atomic::Ordering::Acquire),
            0,
            "no wrap"
        );
        // And the wait still works after the poisoned-counter shape: a
        // delivered batch times out, its re-post acks it.
        ch.ack.delivered(1);
        assert!(!ch.wait_applied(std::time::Duration::from_millis(20)));
        ch.ack.ack_one(&ch.inner);
        assert!(ch.wait_applied(std::time::Duration::from_millis(20)));
    }

    #[test]
    fn completion_pairs_fifo_and_frames_the_reply() {
        let mut parked_q: VecDeque<ParkedListen> = VecDeque::new();
        parked_q.push_back(parked(core(11, 4096)));
        parked_q.push_back(parked(core(22, 4096)));
        parked_q.push_back(parked(core(33, 4096))); // no batch for this one
        let mut pending: VecDeque<agentvfs::notify::NotifyBatch> = VecDeque::new();
        pending.push_back(entries_batch(&["a", "bb"], 1));
        pending.push_back(entries_batch(&["c"], 2));

        let pairs = plan_completions(&mut parked_q, &mut pending);
        assert_eq!(pairs.len(), 2, "min(parked, pending) pairs");
        assert_eq!(pairs[0].0.core.unique, 11);
        assert_eq!(pairs[1].0.core.unique, 22);
        assert_eq!(parked_q.len(), 1, "the unmatched listen stays parked");
        assert!(pending.is_empty());

        let dec = agentvfs::notify::decode_reply(&pairs[0].1).expect("framed reply");
        assert_eq!(dec.unique, 11);
        assert_eq!(dec.error, 0);
        assert_eq!(dec.batch.records().len(), 2);
        assert!(!dec.batch.is_invalidate_all());
    }

    #[test]
    fn reply_truncated_to_max_payload_flips_to_invalidate_all() {
        let mut parked_q: VecDeque<ParkedListen> = VecDeque::new();
        parked_q.push_back(parked(core(5, 64))); // OutHeader+batch hdr + one name
        let mut pending: VecDeque<agentvfs::notify::NotifyBatch> = VecDeque::new();
        pending.push_back(entries_batch(&["aaaa", "bbbb"], 1));
        let pairs = plan_completions(&mut parked_q, &mut pending);
        let dec = agentvfs::notify::decode_reply(&pairs[0].1).unwrap();
        assert!(
            dec.batch.is_invalidate_all(),
            "a record that cannot fit is never silently dropped"
        );
        assert!(pairs[0].1.len() <= 64, "the reply respects max_payload");
    }

    #[test]
    fn teardown_drains_every_parked_listen_with_econnaborted() {
        let mut parked_q: VecDeque<ParkedListen> = VecDeque::new();
        parked_q.push_back(parked(core(1, 4096)));
        parked_q.push_back(parked(core(2, 4096)));
        let pairs = plan_teardown(&mut parked_q);
        assert_eq!(pairs.len(), 2);
        assert!(parked_q.is_empty());
        for (p, bytes) in &pairs {
            assert_eq!(bytes.len(), 16, "header only");
            let dec = agentvfs::notify::decode_reply(bytes).unwrap();
            assert_eq!(dec.unique, p.core.unique);
            assert_eq!(dec.error, -libc::ECONNABORTED);
            assert!(dec.batch.is_empty());
        }
    }

    #[test]
    fn p120_live_flag_arms_at_teardown_drops() {
        // The p120 liveness flag rides the channel: FALSE at creation
        // (a stock guest against an armed daemon never lifts), TRUE from
        // a park (proxied here by the store the park writes — the full
        // park needs a live vring; the flag edge itself is one store at
        // the same site), FALSE again after any teardown drain — the
        // backstop that drops the AgentVfs's TTL lift with the channel.
        let chan = NotifyChannel::new();
        assert!(!chan.live.load(Ordering::Acquire));
        chan.live.store(true, Ordering::Release);
        // The vring-less teardown path (nothing ever completed through
        // queue 0) clears too.
        chan.teardown();
        assert!(
            !chan.live.load(Ordering::Acquire),
            "teardown drops the lift"
        );
    }

    #[test]
    fn push_queues_without_parked_and_coalesces_on_overflow() {
        let chan = NotifyChannel::new();
        // Nothing parked: the batch queues (mount ramp / repost lag).
        chan.push(entries_batch(&["x"], 1));
        assert_eq!(chan.inner.lock().unwrap().pending.len(), 1);
        assert!(chan.vring0.get().is_none(), "never parked → no completion");

        // Up to the cap everything queues as-is (one batch is already
        // queued from above)...
        for i in 0..NOTIFY_PENDING_CAP - 1 {
            chan.push(entries_batch(&[&format!("p{i}")], 1));
        }
        assert_eq!(chan.inner.lock().unwrap().pending.len(), NOTIFY_PENDING_CAP);
        // ...the next arrival overflows the cap and coalesces the whole
        // queue to ONE INVALIDATE_ALL batch (spec §3: never a silent loss).
        chan.push(entries_batch(&["overflow"], 1));
        {
            let inner = chan.inner.lock().unwrap();
            assert_eq!(inner.pending.len(), 1, "coalesced");
            let batch = inner.pending.front().unwrap();
            assert!(batch.is_invalidate_all(), "the escape batch is flagged");
            assert!(batch.records().is_empty());
        }
        // Post-coalesce arrivals queue normally again (the next overflow
        // would collapse again); the escape stays at the front.
        for i in 0..5 {
            chan.push(entries_batch(&[&format!("q{i}")], 1));
        }
        {
            let inner = chan.inner.lock().unwrap();
            assert_eq!(inner.pending.len(), 6);
            assert!(inner.pending.front().unwrap().is_invalidate_all());
        }
    }

    #[test]
    fn push_with_parked_but_no_vring_leaves_batch_pending() {
        let chan = NotifyChannel::new();
        // Seed a parked listen without a chain (fake-sink mode): the
        // push sees parked non-empty, attempts completion, but the
        // vring stash was never set (test shortcut) — the batch must
        // stay pending, never lost.
        chan.inner
            .lock()
            .unwrap()
            .parked
            .push_back(parked(core(9, 4096)));
        chan.push(entries_batch(&["y"], 1));
        let inner = chan.inner.lock().unwrap();
        assert_eq!(inner.pending.len(), 1);
        assert_eq!(inner.parked.len(), 1);
    }

    #[test]
    fn paused_channel_queues_but_does_not_complete() {
        let chan = NotifyChannel::new();
        chan.inner
            .lock()
            .unwrap()
            .parked
            .push_back(parked(core(9, 4096)));
        chan.paused.store(true, Ordering::Release);
        chan.push(entries_batch(&["z"], 1));
        // Still queued; the transfer window's push did not write.
        assert_eq!(chan.inner.lock().unwrap().pending.len(), 1);
    }

    #[test]
    fn sink_adapter_forwards_to_the_channel() {
        let chan = Arc::new(NotifyChannel::new());
        let adapter = NotifySinkAdapter {
            channel: chan.clone(),
        };
        adapter.push(entries_batch(&["w"], 1));
        assert_eq!(chan.inner.lock().unwrap().pending.len(), 1);
        // The trait object the vfs holds is object-safe + shareable.
        let sink: std::sync::Arc<dyn agentvfs::notify::NotifySink> = Arc::new(adapter);
        sink.push(entries_batch(&["w2"], 1));
        assert_eq!(chan.inner.lock().unwrap().pending.len(), 2);
    }

    #[test]
    fn listen_wire_opcode_and_flag_are_the_spec_values() {
        // The §1 constants, pinned against the guest patch's defines.
        assert_eq!(
            fuse_backend_rs::abi::fuse_abi::Opcode::AgentvfsNotifyListen as u32,
            0x4147_0002
        );
        assert_eq!(fuse_backend_rs::abi::fuse_abi::AGENTVFS_NOTIFY, 1_u64 << 41);
        // p126: the lazy-invalidation negotiation bit (flags2 bit 42),
        // pinned against fuse-notify-lazy-inval.patch's define.
        assert_eq!(
            fuse_backend_rs::abi::fuse_abi::AGENTVFS_NOTIFY_LAZY,
            1_u64 << 42
        );
        assert_eq!(
            fuse_backend_rs::abi::fuse_abi::FsOptions::AGENTVFS_NOTIFY,
            fuse_backend_rs::abi::fuse_abi::FsOptions::from_bits_truncate(1_u64 << 41)
        );
        assert_eq!(
            fuse_backend_rs::abi::fuse_abi::FsOptions::AGENTVFS_NOTIFY_LAZY,
            fuse_backend_rs::abi::fuse_abi::FsOptions::from_bits_truncate(1_u64 << 42)
        );
        // Round-trips through the From<u32> clamp arm.
        let op = fuse_backend_rs::abi::fuse_abi::Opcode::from(0x4147_0002u32);
        assert!(matches!(
            op,
            fuse_backend_rs::abi::fuse_abi::Opcode::AgentvfsNotifyListen
        ));
        let hdr = fuse_backend_rs::abi::fuse_abi::NotifyListenIn { max_payload: 64 };
        assert_eq!(hdr.max_payload, 64);
    }

    /// A real, inert queue-0 vring so the tests drive the REAL park entry
    /// (the receive-path call process_queue makes) instead of seeding
    /// `inner` directly. Empty guest memory (the daemon's own construction
    /// shape) is enough: `park`'s completions tolerate the no-queue
    /// `add_used` error (warn-only) and `signal_used_queue` is a no-op
    /// without a call fd. Chains stay `None` (fake-sink): the reply bytes
    /// are asserted off `ListenPark::Rejected`'s carry instead of guest
    /// RAM.
    fn fake_vring0() -> VringMutex<AgentVfsGuestMem> {
        let mem: AgentVfsGuestMem = GuestMemoryAtomic::new(GuestMemoryMmap::new());
        VringMutex::new(mem, QUEUE_SIZE as u16).expect("fake vring")
    }

    /// One LISTEN arrival through the real `park`, with no chain
    /// (fake-sink: the reject carries its would-be reply bytes).
    fn park_listen(
        chan: &NotifyChannel,
        vring: &VringMutex<AgentVfsGuestMem>,
        unique: u64,
    ) -> ListenPark {
        let mut guard = vring.get_mut();
        chan.park(core(unique, 4096), None, vring, &mut guard)
    }

    fn parked_uniques(chan: &NotifyChannel) -> Vec<u64> {
        chan.inner
            .lock()
            .unwrap()
            .parked
            .iter()
            .map(|p| p.core.unique)
            .collect()
    }

    fn ack_in_flight(chan: &NotifyChannel) -> usize {
        chan.ack
            .in_flight
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// The cap's protocol shape: four concurrent LISTENs park (the
    /// patched guest's whole pool), the 5th is completed immediately with
    /// a deterministic -EMFILE header-only reply and never parks, the
    /// existing four (FIFO), the pending queue, and the apply-ack debt
    /// are untouched, and teardown still drains the pool — leaving zero
    /// debt (an error reply is never a delivered batch).
    #[test]
    fn listen_park_cap_four_park_fifth_rejects_emfile_clean() {
        let chan = NotifyChannel::new();
        let vring = fake_vring0();

        for i in 0..4u64 {
            assert!(
                matches!(park_listen(&chan, &vring, 100 + i), ListenPark::Parked),
                "listen {i} of the honest pool parks"
            );
        }
        assert_eq!(parked_uniques(&chan), vec![100, 101, 102, 103]);
        assert!(chan.inner.lock().unwrap().pending.is_empty());
        assert_eq!(ack_in_flight(&chan), 0);
        assert!(
            chan.live.load(Ordering::Acquire),
            "parking arms the live flag"
        );

        // The 5th concurrent LISTEN (a malicious extra post): rejected.
        let fifth = park_listen(&chan, &vring, 999);
        let (errno, reply) = match fifth {
            ListenPark::Rejected { errno, reply } => (errno, reply),
            ListenPark::Parked => panic!("the 5th concurrent LISTEN must not park"),
        };
        assert_eq!(errno, -libc::EMFILE);
        let dec = agentvfs::notify::decode_reply(&reply).expect("framed reply");
        assert_eq!(dec.unique, 999);
        assert_eq!(dec.error, -libc::EMFILE);
        assert!(dec.batch.is_empty());
        assert_eq!(
            reply.len(),
            std::mem::size_of::<fuse_backend_rs::abi::fuse_abi::OutHeader>(),
            "header-only error reply"
        );

        // No pollution: the original four still parked, FIFO intact,
        // nothing queued by the reject.
        assert_eq!(parked_uniques(&chan), vec![100, 101, 102, 103]);
        assert!(chan.inner.lock().unwrap().pending.is_empty());
        // The reject carries no delivered/apply-ack debt in either
        // direction: no batch was delivered, and a reject is not a
        // re-post proof.
        assert_eq!(ack_in_flight(&chan), 0);
        assert!(
            chan.live.load(Ordering::Acquire),
            "a reject never disarms the channel"
        );

        // Normal teardown still drains the full pool (the cap never
        // wedges the drain) and leaves zero apply-ack debt.
        chan.teardown();
        {
            let inner = chan.inner.lock().unwrap();
            assert!(inner.parked.is_empty());
            assert!(inner.pending.is_empty());
        }
        assert!(
            chan.wait_applied(std::time::Duration::from_millis(10)),
            "teardown leaves zero apply-ack debt"
        );
        assert!(
            !chan.live.load(Ordering::Acquire),
            "teardown drops the lift"
        );
    }

    /// The reject leaves the delivery rotation and the apply-ack ledger
    /// exactly as it found them: a later batch pairs FIFO with the FIRST
    /// original listen (the rejected request never re-enters), creating
    /// exactly one debt, which the honest re-post clears.
    #[test]
    fn listen_park_reject_leaves_delivery_rotation_and_ack_intact() {
        let chan = NotifyChannel::new();
        let vring = fake_vring0();

        for i in 0..4u64 {
            park_listen(&chan, &vring, 10 + i);
        }
        let rej = park_listen(&chan, &vring, 555);
        assert!(
            matches!(&rej, ListenPark::Rejected { errno, .. } if *errno == -libc::EMFILE),
            "the over-pool LISTEN is rejected with -EMFILE: {rej:?}"
        );

        // The owed batch completes into the FIRST parked listen — the
        // reject is not in the rotation — and creates exactly one debt.
        chan.push(entries_batch(&["a", "b"], 1));
        {
            let inner = chan.inner.lock().unwrap();
            assert!(inner.pending.is_empty(), "the owed batch completed");
            assert_eq!(inner.parked.len(), 3, "exactly one listen resolved");
        }
        assert_eq!(parked_uniques(&chan), vec![11, 12, 13]);
        assert_eq!(ack_in_flight(&chan), 1, "one delivered batch owed");

        // The honest re-post acks exactly that debt and parks again —
        // the reject neither created nor consumed one.
        assert!(matches!(park_listen(&chan, &vring, 77), ListenPark::Parked));
        assert_eq!(ack_in_flight(&chan), 0);
        assert_eq!(parked_uniques(&chan), vec![11, 12, 13, 77]);
    }

    /// An owed batch that was still pending when the reject landed
    /// (here staged through the paused transfer window — the gate-
    /// contention shape is its runtime twin) still drains on the
    /// reject: the cap must never wedge the channel's delivery duty.
    #[test]
    fn listen_park_reject_drains_owed_pending_batches() {
        let chan = NotifyChannel::new();
        let vring = fake_vring0();

        for i in 0..4u64 {
            park_listen(&chan, &vring, 20 + i);
        }
        // Hold the batch behind the paused gate (the transfer-window
        // shape): push queues, does not complete.
        chan.paused.store(true, Ordering::Release);
        chan.push(entries_batch(&["owed"], 1));
        assert_eq!(chan.inner.lock().unwrap().pending.len(), 1);
        chan.paused.store(false, Ordering::Release);

        // Pool still full: this LISTEN is rejected — and the reject's
        // pending drain delivers the owed batch to the first parked
        // listen.
        let rej = park_listen(&chan, &vring, 888);
        assert!(
            matches!(&rej, ListenPark::Rejected { errno, .. } if *errno == -libc::EMFILE),
            "the over-pool LISTEN is rejected with -EMFILE: {rej:?}"
        );
        {
            let inner = chan.inner.lock().unwrap();
            assert!(inner.pending.is_empty(), "the owed batch drained");
            assert_eq!(inner.parked.len(), 3);
        }
        assert_eq!(parked_uniques(&chan), vec![21, 22, 23]);
        assert_eq!(
            ack_in_flight(&chan),
            1,
            "the drained batch is owed until its re-post"
        );
    }

    /// The wire shape the reject rides: `encode_error` is the generic
    /// header-only error reply, and `encode_teardown` is exactly its
    /// -ECONNABORTED flavor (byte-identical to the pre-helper encoder).
    #[test]
    fn encode_error_is_the_generic_header_only_error_reply() {
        let wire = agentvfs::notify::encode_error(0xabc, -libc::EMFILE);
        assert_eq!(wire.len(), 16);
        let dec = agentvfs::notify::decode_reply(&wire).unwrap();
        assert_eq!(dec.unique, 0xabc);
        assert_eq!(dec.error, -libc::EMFILE);
        assert!(dec.batch.is_empty());
        assert_eq!(dec.total_len, 16);
        // Teardown is the same shape with -ECONNABORTED.
        assert_eq!(
            agentvfs::notify::encode_teardown(42),
            agentvfs::notify::encode_error(42, -libc::ECONNABORTED)
        );
    }
}
// === AGENTVFS LOCAL CHANGE END ===
