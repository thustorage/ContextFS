//! Phase 9d serve half: `memsnap serve --firecracker` — an external
//! userfaultfd handler that serves Firecracker guest RAM lazily from the
//! CAS image, plus the cooperative-registration half of the
//! unregistered-mapper hazard fix. Spec: docs/superpowers/specs/
//! 2026-08-02-agentvfs-phase9d-fc-memory-cas-design.md
//!
//! Two uffds, one handler. Shmem uffd delivery is VMA-scoped, so each
//! mapper of the guest-RAM memfd registers its OWN VMAs with its OWN uffd
//! and hands the fd + region descriptors to this process over a unix
//! socket:
//!
//! - the Firecracker handshake (`--sock`): `PUT /snapshot/load` with
//!   `MemBackendType::Uffd` registers the VMM's VMAs and sends a **bare
//!   JSON array** of `GuestRegionUffdMapping{base_host_virt_addr, size,
//!   offset, page_size, page_size_kib}` plus the uffd fd via SCM_RIGHTS
//!   (`persist.rs:648-699`). The protocol is one-way — Firecracker never
//!   reads the socket, so the nydus block_uffd Zerocopy policy (replies
//!   over the socket) would hang the guest; only UFFDIO_COPY/ZEROPAGE are
//!   used here.
//! - the nydusd handoff (`--backend-sock`): the vendored nydusd's marked
//!   block creates its own uffd, registers its mem-table VMAs (the same
//!   memfd through its own mappings — the hazard fix), and sends the same
//!   descriptor shape + fd from `update_memory` (SET_MEM_TABLE), before
//!   any SET_VRING_ENABLE(1).
//!
//! Each fault resolves (fd, addr) -> region -> memfd offset -> manifest
//! slot (`slot p` == file offset `p*4096`, the cumulative arithmetic both
//! senders use) -> chunk: zero slots get UFFDIO_ZEROPAGE, others
//! UFFDIO_COPY of the `b"chunk"` record payload (8-byte le64 framing +
//! one page). A page populated through either uffd lands in the shared
//! memfd page cache, so it materializes exactly once.
//!
//! Robustness contract: unknown event types are logged and ignored; a
//! fault outside the registered regions or past the manifest is fatal
//! (content would have to be fabricated otherwise — never do that); an
//! EEXIST from COPY/ZEROPAGE means the other path already populated the
//! page and is skipped — but only after a UFFDIO_WAKE of the range: the
//! kernel wakes only the uffd ctx whose copy landed, so a skip without
//! the wake would park THIS ctx's faulting thread forever (the Gate 12
//! warmup-9 flake, pinned by fill_extent's wake_range + its unit test); a
//! dead peer (handshake socket HUP, uffd HUP/EOF)
//! ends only its stream. The loop exits when every established stream is
//! dead, or after `--count` served faults.
//!
//! Phase 9e adds the cross-host half: chunk resolution rides the same
//! `SharedChunks` indirection as 9.7's QEMU serve, so `memsnap serve
//! --firecracker --fetch` swaps the `LocalChunks` resolver for
//! `FetchingChunks` (local-first, fetch-on-miss from the remote export
//! artifact, coalesced + verified + adopted, bounded retry then fatal) —
//! ONE fetch path shared by the firecracker and backend streams (a
//! backend DMA fault fetches exactly like a guest fault). No serve-loop
//! change: `fill_fault` already resolves through the resolver; a fetch
//! error is fatal to the serve, which stalls the guest. Spec:
//! docs/superpowers/specs/2026-08-02-agentvfs-phase9e-fc-cross-host-design.md
//!
//! Phase 12 (Track C, Design 9) defers the manifest for warm pools:
//! `--assign-sock` in place of `--manifest` makes the CLI bind both
//! handshake listeners plus an assign listener up front (a completed
//! connect(2) on `--assign-sock` is the pool manager's slot-ready signal;
//! the first connection IS the assign channel) and block for ONE
//! newline-JSON assign line `{manifest, hints?, hints_file?, prefault?}` —
//! the FcAssign codec below, riding memserve's read_ctl_line/pool_reply_*
//! wire shape for consistency with the QEMU pool. The manifest resolves
//! (store/fetch pre-warm/hints validated loud: `{"ok":false,"error":...}` +
//! nonzero exit on failure, `{"ok":true}` once armed) BEFORE the accept
//! loop starts — the 9d constraint that the manifest precede the consumer's
//! PUT /snapshot/load is enforced by construction: both handshakes are
//! restore-driven, so a handshake that beats the assign parks in the kernel
//! backlog and is processed after resolution (logged), never served without
//! a manifest. `--manifest` up front keeps the Phase 9d behavior bit-for-bit
//! (no assign listener). Spec:
//! docs/superpowers/specs/2026-08-04-agentvfs-phase12-fork-window-design.md

use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::error::{CasError, Result};
use crate::hash::Hash;
use crate::memsnap::{
    decode_manifest, zero_chunk_hash, Manifest, MANIFEST_VERSION_FC, MMAN_TAG, PAGE_SIZE,
};
use crate::memserve::{fill_extent_ioctl, prefault_copy_slots, SharedChunks, TouchedSet};
use crate::pack_store::MemStore;

const UFFD_EVENT_PAGEFAULT: u8 = 0x12;
const UFFDIO_COPY: u64 = 0xC028_AA03;
const UFFDIO_ZEROPAGE: u64 = 0xC020_AA04;
/// _IOR(0xAA, 0x02, struct uffdio_range) — linux/userfaultfd.h, same pin as
/// above (the header's _IOR-where-_IOW-was-meant quirk included).
const UFFDIO_WAKE: u64 = 0x8010_AA02;
/// sizeof(struct uffd_msg) on x86_64: event byte + padding + the
/// pagefault union arm {flags, address, feat}.
const UFFD_MSG_LEN: usize = 32;
/// One handshake message carries the JSON array + exactly one fd.
const RECV_BUF_SIZE: usize = 4096;

fn err(what: impl Into<String>) -> CasError {
    CasError::Corrupt(format!("memserve_fc: {}", what.into()))
}

// -- region descriptors (the wire shape) --------------------------------------

/// One guest-RAM region descriptor: the Firecracker handshake's
/// `GuestRegionUffdMapping` shape, reused verbatim for the nydusd
/// mem-table handoff. `offset` is the region's base offset inside the
/// guest-RAM memfd — the same cumulative arithmetic the 9d manifest's
/// page space uses (slot p == memfd offset p*4096).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionMapping {
    pub base: u64,
    pub size: u64,
    pub offset: u64,
}

#[derive(serde::Deserialize)]
struct WireRegion {
    base_host_virt_addr: u64,
    size: u64,
    offset: u64,
    // Firecracker sends page_size/page_size_kib; the serve always works in
    // 4 KiB pages (the manifest's chunk size), so both are parsed-then-
    // ignored like the vendored block_uffd's VmaRegion does.
    #[serde(default)]
    #[allow(dead_code)]
    page_size: u64,
    #[serde(default)]
    #[allow(dead_code)]
    page_size_kib: u64,
}

/// Parse a handshake message body: a bare JSON array of region
/// descriptors (Firecracker wire-compatible; the nydusd handoff sends the
/// same shape). Rejects anything else loudly — a mis-parsed region table
/// would mis-serve every fault.
pub fn parse_regions(json: &[u8]) -> Result<Vec<RegionMapping>> {
    let v: serde_json::Value =
        serde_json::from_slice(json).map_err(|e| err(format!("handshake is not JSON: {e}")))?;
    if !v.is_array() {
        return Err(err("handshake is not a bare region array"));
    }
    let wire: Vec<WireRegion> =
        serde_json::from_value(v).map_err(|e| err(format!("bad region descriptor: {e}")))?;
    if wire.is_empty() {
        return Err(err("handshake carries no regions"));
    }
    let mut out = Vec::with_capacity(wire.len());
    for r in wire {
        if r.size == 0 || r.size % PAGE_SIZE != 0 || r.offset % PAGE_SIZE != 0 {
            return Err(err(format!(
                "region {:#x}+({:#x} off {:#x}): size/offset not page-aligned non-zero",
                r.base_host_virt_addr, r.size, r.offset
            )));
        }
        if r.base_host_virt_addr.checked_add(r.size).is_none() {
            return Err(err("region base+size overflows"));
        }
        out.push(RegionMapping {
            base: r.base_host_virt_addr,
            size: r.size,
            offset: r.offset,
        });
    }
    Ok(out)
}

/// Serialize the region array (the exact Firecracker field names — the
/// vendored nydusd's marked block sends this shape; pub so the crate's
/// tests round-trip the production parser against the production
/// serializer).
pub fn regions_to_json(regions: &[RegionMapping]) -> Vec<u8> {
    let wire: Vec<serde_json::Value> = regions
        .iter()
        .map(|r| {
            serde_json::json!({
                "base_host_virt_addr": r.base,
                "size": r.size,
                "offset": r.offset,
                "page_size": PAGE_SIZE,
                "page_size_kib": PAGE_SIZE / 1024,
            })
        })
        .collect();
    serde_json::to_vec(&wire).expect("region array serializes")
}

// -- SCM_RIGHTS (lifted from the vendored block_uffd.rs, minus sendfd) --------

/// Receive one handshake message: a single recvmsg carrying the JSON
/// region array and the peer's uffd fd via SCM_RIGHTS. The fd is set
/// O_NONBLOCK (the poll loop drains it). Extra fds are closed.
/// `UnexpectedEof` means the peer went away before handshaking.
pub fn recv_handshake(sock: &UnixStream) -> Result<(Vec<RegionMapping>, RawFd)> {
    let mut data = [0u8; RECV_BUF_SIZE];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr() as *mut libc::c_void,
        iov_len: data.len(),
    };
    let mut cbuf = [0u8; 128];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = cbuf.len();
    let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, 0) };
    if n < 0 {
        return Err(CasError::Io(std::io::Error::last_os_error()));
    }
    if n == 0 {
        return Err(CasError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "peer closed before the handshake",
        )));
    }

    let mut fds: Vec<RawFd> = Vec::new();
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let nfd = ((*cmsg).cmsg_len - libc::CMSG_LEN(0) as usize)
                    / std::mem::size_of::<RawFd>();
                for i in 0..nfd {
                    fds.push((libc::CMSG_DATA(cmsg) as *const RawFd).add(i).read());
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    let Some(&uffd) = fds.first() else {
        return Err(err("handshake carried no uffd fd"));
    };
    for &extra in &fds[1..] {
        unsafe { libc::close(extra) };
    }
    let regions = match parse_regions(&data[..n as usize]) {
        Ok(r) => r,
        Err(e) => {
            unsafe { libc::close(uffd) };
            return Err(e);
        }
    };
    // The poll loop drains non-blocking; Firecracker already sets it, the
    // nydusd path does not — pin it here either way.
    unsafe {
        let flags = libc::fcntl(uffd, libc::F_GETFL, 0);
        if flags < 0 || libc::fcntl(uffd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            let e = std::io::Error::last_os_error();
            libc::close(uffd);
            return Err(CasError::Io(e));
        }
    }
    Ok((regions, uffd))
}

/// Send one handshake message (the peer side: the vendored nydusd's
/// marked block does exactly this). One sendmsg: region array +
/// SCM_RIGHTS(fd). Pub for the crate's tests.
pub fn send_handshake(sock: &UnixStream, regions: &[RegionMapping], fd: RawFd) -> Result<()> {
    let data = regions_to_json(regions);
    let mut iov = libc::iovec {
        iov_base: data.as_ptr() as *mut libc::c_void,
        iov_len: data.len(),
    };
    let mut cbuf = [0u8; 128];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as _) } as usize;
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as _) as usize;
        (libc::CMSG_DATA(cmsg) as *mut RawFd).write(fd);
    }
    let n = unsafe { libc::sendmsg(sock.as_raw_fd(), &msg, 0) };
    if n < 0 {
        return Err(CasError::Io(std::io::Error::last_os_error()));
    }
    if n as usize != data.len() {
        return Err(err(format!(
            "handshake short send: {n} of {} bytes",
            data.len()
        )));
    }
    Ok(())
}

// -- manifest ------------------------------------------------------------------

/// Load the manifest and pin the Firecracker form: a QEMU manifest here
/// would mis-serve every fault (different page space), so reject it at
/// startup rather than at the first fault.
pub fn load_fc_manifest(store: &MemStore, manifest: &Hash) -> Result<Manifest> {
    let mbody = store.read_record(MMAN_TAG, manifest)?;
    let m = decode_manifest(&mbody)?;
    if m.version != MANIFEST_VERSION_FC {
        return Err(err(
            "not a firecracker manifest (use plain memsnap serve for QEMU snapshots)",
        ));
    }
    Ok(m)
}

/// Resolve a linear page slot to its chunk hash, walking the manifest's
/// blocks at cumulative offsets (the FC form has a single block spanning
/// the whole page space; the walk keeps the arithmetic identical to
/// `join_firecracker`).
pub fn fc_slot_hash(m: &Manifest, slot: u64) -> Option<&Hash> {
    let mut base = 0u64;
    for blk in &m.blocks {
        let count = blk.page_hashes.len() as u64;
        if slot < base + count {
            return blk.page_hashes.get((slot - base) as usize);
        }
        base += count;
    }
    None
}

// -- fault resolution -----------------------------------------------------------

/// What one page fault needs, before any ioctl: the fault address plus
/// the fill decision. Pure — the unit tests pin the mapping arithmetic
/// here without a kernel uffd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaultFill {
    Zero { addr: u64 },
    Copy { addr: u64, chunk: Hash },
}

/// Resolve (regions, fault addr) -> memfd offset -> manifest slot ->
/// fill. Errors are fatal to the serve: a fault we cannot map would
/// otherwise hang (or worse, be fabricate-filled by) the guest.
pub fn resolve_fault(regions: &[RegionMapping], m: &Manifest, addr: u64) -> Result<FaultFill> {
    let addr = addr & !(PAGE_SIZE - 1);
    let Some(region) = regions
        .iter()
        .find(|r| addr >= r.base && addr < r.base + r.size)
    else {
        return Err(err(format!(
            "fault at {addr:#x} outside every registered region"
        )));
    };
    let memfd_off = region.offset + (addr - region.base);
    let slot = memfd_off / PAGE_SIZE;
    let Some(h) = fc_slot_hash(m, slot) else {
        return Err(err(format!("fault slot {slot} past the manifest")));
    };
    if *h == zero_chunk_hash() {
        Ok(FaultFill::Zero { addr })
    } else {
        Ok(FaultFill::Copy { addr, chunk: *h })
    }
}

#[repr(C)]
struct UffdioCopy {
    dst: u64,
    src: u64,
    len: u64,
    mode: u64,
    copy: i64,
}

#[repr(C)]
struct UffdioZeropage {
    range_start: u64,
    range_len: u64,
    mode: u64,
    zeropage: i64,
}

/// struct uffdio_range, the UFFDIO_WAKE argument shape.
#[repr(C)]
struct UffdioWake {
    start: u64,
    len: u64,
}

/// Phase 11 (Design item 5): a fault's fill as an extent — a contiguous
/// same-class run of slots starting at the fault's slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FillExtent {
    Zero { addr: u64, pages: u64 },
    /// `slot` is the run's first slot in the manifest's linear page space.
    Copy { addr: u64, slot: u64, pages: u64 },
}

/// The FC readahead run from a faulting linear slot: contiguous same-class
/// slots, capped at `readahead` pages (0 = exactly the faulting page, the
/// 9d per-page behavior), never crossing the containing block's end (the
/// manifest walk's cumulative arithmetic) or the region's end. Pure — the
/// unit tests pin the run arithmetic here.
pub fn fc_slot_run(m: &Manifest, region: &RegionMapping, slot: u64, readahead: usize) -> u64 {
    let zero = zero_chunk_hash();
    let class = fc_slot_hash(m, slot) != Some(&zero); // true = copy-class
    let cap = readahead.max(1) as u64;
    let mut base = 0u64;
    let mut block_end = slot + 1; // a slot past every block: the slot itself
    for blk in &m.blocks {
        let count = blk.page_hashes.len() as u64;
        if slot < base + count {
            block_end = base + count;
            break;
        }
        base += count;
    }
    let region_end = (region.offset + region.size) / PAGE_SIZE;
    let limit = block_end.min(region_end);
    let mut n = 1u64;
    while n < cap && slot + n < limit && (fc_slot_hash(m, slot + n) != Some(&zero)) == class {
        n += 1;
    }
    n
}

/// The readahead analog of `resolve_fault` (which stays the per-page
/// oracle for the unit tests): the fault's fill plus the same-class run
/// starting at its slot.
pub fn resolve_fault_extent(
    regions: &[RegionMapping],
    m: &Manifest,
    addr: u64,
    readahead: usize,
) -> Result<FillExtent> {
    let addr = addr & !(PAGE_SIZE - 1);
    let Some(region) = regions
        .iter()
        .find(|r| addr >= r.base && addr < r.base + r.size)
    else {
        return Err(err(format!(
            "fault at {addr:#x} outside every registered region"
        )));
    };
    let memfd_off = region.offset + (addr - region.base);
    let slot = memfd_off / PAGE_SIZE;
    let Some(h) = fc_slot_hash(m, slot) else {
        return Err(err(format!("fault slot {slot} past the manifest")));
    };
    let pages = fc_slot_run(m, region, slot, readahead);
    if *h == zero_chunk_hash() {
        Ok(FillExtent::Zero { addr, pages })
    } else {
        Ok(FillExtent::Copy { addr, slot, pages })
    }
}

/// Fill one resolved extent through the reporting uffd: ONE UFFDIO_COPY /
/// UFFDIO_ZEROPAGE for the whole run, each slot's hash resolved through the
/// ChunkSource (the first miss's coalesced fetch already covers much of the
/// run — artifact order ≈ slot order). Returns the (pages, bytes) filled,
/// or None on EEXIST (the whole extent is already populated — the other
/// mapper's path beat us; nothing served, nothing counted) — but not before
/// waking the range: in this two-uffd shmem topology EEXIST does NOT imply
/// the faulting thread was already woken (see wake_range). Partial fills
/// ride fill_extent_ioctl's protocol (the run stopped at an already-present
/// page: that page stays, its fault never fires; anything still missing
/// re-faults and is re-served — correctness is kernel-guaranteed).
fn fill_extent(
    uffd: RawFd,
    fill: &FillExtent,
    m: &Manifest,
    chunks: &SharedChunks,
) -> Result<Option<(u64, u64)>> {
    let (addr, pages) = match fill {
        FillExtent::Zero { addr, pages } | FillExtent::Copy { addr, pages, .. } => (*addr, *pages),
    };
    let done = match fill {
        FillExtent::Zero { .. } => {
            let mut req = UffdioZeropage {
                range_start: addr,
                range_len: pages * PAGE_SIZE,
                mode: 0,
                zeropage: 0,
            };
            fill_extent_ioctl(pages as usize, || {
                let r = unsafe { libc::ioctl(uffd, UFFDIO_ZEROPAGE, &mut req) };
                let r = if r == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(r as i64)
                };
                (r, req.zeropage)
            })
            .map_err(|e| err(format!("UFFDIO_ZEROPAGE {addr:#x}: {e}")))?
        }
        FillExtent::Copy { slot, .. } => {
            let mut payload = Vec::with_capacity(pages as usize * PAGE_SIZE as usize);
            for s in *slot..*slot + pages {
                let Some(h) = fc_slot_hash(m, s) else {
                    return Err(err(format!("extent slot {s} past the manifest")));
                };
                let body = chunks.chunk(h)?;
                if body.len() != 8 + PAGE_SIZE as usize
                    || u64::from_le_bytes(body[..8].try_into().unwrap_or([0u8; 8])) != PAGE_SIZE
                {
                    return Err(err(format!(
                        "chunk {h}: stored length is not one page"
                    )));
                }
                payload.extend_from_slice(&body[8..]);
            }
            let mut req = UffdioCopy {
                dst: addr,
                src: payload.as_ptr() as u64,
                len: pages * PAGE_SIZE,
                mode: 0,
                copy: 0,
            };
            fill_extent_ioctl(pages as usize, || {
                let r = unsafe { libc::ioctl(uffd, UFFDIO_COPY, &mut req) };
                let r = if r == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(r as i64)
                };
                (r, req.copy)
            })
            .map_err(|e| err(format!("UFFDIO_COPY {addr:#x}: {e}")))?
        }
    };
    if done.is_none() {
        wake_range(uffd, addr, pages * PAGE_SIZE)?;
    }
    Ok(done.map(|p| (p, p * PAGE_SIZE)))
}

/// Wake every faulting thread parked on [start, start+len) of the reporting
/// uffd's registered ranges. Mandatory after an EEXIST skip in THIS serve's
/// two-uffds-over-one-shmem topology (the Gate 12 warmup-9 flake): the page
/// the consumed event reported was populated through the OTHER uffd — the
/// guest's own touch filled the shared memfd page cache while this event
/// sat queued — so no UFFDIO_COPY ever ran on THIS uffd ctx, and the kernel
/// only wakes the ctx whose copy landed. The anon single-uffd invariant
/// ("EEXIST ⇒ the earlier copy already woke every waiter") does not
/// transfer: without the explicit wake the backend's faulting thread parks
/// in handle_userfault forever mid-handshake (observed in the syscall
/// trace: nydusd's vhost-user message thread inside SET_VRING_ADDR → the fs
/// device's rings never re-enabled → the restored guest stalls pre-fs). The
/// re-woken thread re-faults and maps the now-present page in-kernel;
/// waking a range with no waiters is a harmless no-op.
fn wake_range(uffd: RawFd, start: u64, len: u64) -> Result<()> {
    let mut req = UffdioWake { start, len };
    if unsafe { libc::ioctl(uffd, UFFDIO_WAKE, &mut req) } == -1 {
        return Err(err(format!(
            "UFFDIO_WAKE {start:#x}+{len:#x}: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

// -- the serve loop -------------------------------------------------------------

/// Per-stream accounting (gate accounting wants per-fd numbers).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamStats {
    pub role: &'static str,
    pub faults: u64,
    pub pages_served: u64,
    pub bytes_served: u64,
    /// UFFDIO fills issued (Phase 11 readahead): a per-page fill counts as
    /// an extent of 1, so faults == extents under `--readahead 0`.
    pub extents_served: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FcServeStats {
    pub streams: Vec<StreamStats>,
    pub faults: u64,
    pub pages_served: u64,
    pub bytes_served: u64,
    pub extents_served: u64,
}

/// The Firecracker-side stream (the VMM's own VMAs).
pub const ROLE_FIRECRACKER: &str = "firecracker";
/// The backend-side stream (nydusd's mem-table VMAs — the hazard fix).
pub const ROLE_BACKEND: &str = "backend";

struct Stream {
    /// Accepted handshake socket: kept only as the peer's liveness signal
    /// (the protocol is one-way; HUP == the peer process is gone).
    conn: UnixStream,
    /// The peer's uffd (owned — closed when the stream ends, on EVERY
    /// path: a fatal serve error must not leak the registration, or a
    /// fault already queued against it would wedge forever).
    uffd: RawFd,
    regions: Vec<RegionMapping>,
    stats: StreamStats,
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe { libc::close(self.uffd) };
    }
}

impl Stream {
    fn end(mut self) -> StreamStats {
        std::mem::take(&mut self.stats)
    }
}

/// One accepted connection that has not handshaked yet.
struct Pending {
    role: &'static str,
    conn: UnixStream,
}

enum PollTarget {
    Listener(&'static str),
    Pending(usize),
    StreamUffd(usize),
    StreamConn(usize),
}

fn set_nonblocking(stream: &UnixStream) -> Result<()> {
    stream.set_nonblocking(true).map_err(CasError::Io)
}

/// Phase 11 serve options (Design items 4+5) for the FC loop.
#[derive(Default)]
pub struct FcServeOpts {
    /// Fill-extent cap in pages; 0 = per-page fills (the 9d behavior
    /// bit-for-bit).
    pub readahead: usize,
    /// The touched-set recorder (COPY-filled slots, linear page space); the
    /// CLI writes it as the thint record (write_thint) when the serve
    /// returns.
    pub touched: Option<Arc<Mutex<TouchedSet>>>,
    /// Prefault these (manifest block index, bitmap) pairs into guest RAM
    /// once the firecracker stream's handshake lands — the handshake is the
    /// FC serve's ready signal: the registration just went live.
    pub prefault: Option<Vec<(usize, Vec<u8>)>>,
}

/// The FC prefault worker: build the (guest address, chunk hash) worklist
/// from the hinted (block, bitmap) pairs — slots map through the firecracker
/// stream's regions (the same cumulative arithmetic resolve_fault uses) —
/// then push it through a dup of that stream's uffd. Runs its course and
/// exits; the fault path stays the correctness owner throughout.
fn fc_prefault(
    uffd: RawFd,
    regions: &[RegionMapping],
    m: &Manifest,
    hinted: &[(usize, Vec<u8>)],
    chunks: &SharedChunks,
    log: &mut dyn FnMut(&str),
) {
    let zero = zero_chunk_hash();
    let mut base = 0u64;
    let mut slots: Vec<(u64, Hash)> = Vec::new();
    for (bi, blk) in m.blocks.iter().enumerate() {
        if let Some((_, bitmap)) = hinted.iter().find(|(i, _)| *i == bi) {
            for (slot, h) in blk.page_hashes.iter().enumerate() {
                let hinted = match bitmap.get(slot / 8) {
                    Some(b) => b >> (slot % 8) & 1 == 1,
                    None => false,
                };
                if *h == zero || !hinted {
                    continue;
                }
                let memfd_off = (base + slot as u64) * PAGE_SIZE;
                let Some(r) = regions
                    .iter()
                    .find(|r| memfd_off >= r.offset && memfd_off < r.offset + r.size)
                else {
                    continue;
                };
                slots.push((r.base + (memfd_off - r.offset), *h));
            }
        }
        base += blk.page_hashes.len() as u64;
    }
    prefault_copy_slots(uffd, &slots, chunks, log);
    unsafe { libc::close(uffd) };
}

/// Serve both uffds in one poll loop until every established stream is
/// dead or `max_faults` faults were served (the test bound; None = run
/// until teardown). `manifest` must be the FC form (load_fc_manifest).
/// The original one-page-per-fault form; `serve_fc_full` adds the Phase 11
/// knobs.
pub fn serve_fc(
    manifest: &Manifest,
    sock: &Path,
    backend_sock: &Path,
    chunks: SharedChunks,
    max_faults: Option<u64>,
    log: &mut dyn FnMut(&str),
) -> Result<FcServeStats> {
    serve_fc_full(
        manifest,
        sock,
        backend_sock,
        chunks,
        max_faults,
        &FcServeOpts::default(),
        log,
    )
}

/// `serve_fc` with the Phase 11 knobs: readahead extents (Design item 5)
/// and the touched-set recorder / prefault (Design item 4).
#[allow(clippy::too_many_arguments)]
pub fn serve_fc_full(
    manifest: &Manifest,
    sock: &Path,
    backend_sock: &Path,
    chunks: SharedChunks,
    max_faults: Option<u64>,
    opts: &FcServeOpts,
    log: &mut dyn FnMut(&str),
) -> Result<FcServeStats> {
    let (front_listener, back_listener) = bind_fc_listeners(sock, backend_sock)?;
    serve_fc_listeners(
        manifest,
        front_listener,
        back_listener,
        chunks,
        max_faults,
        opts,
        log,
    )
}

// -- deferred manifest (Phase 12 Track C, Design 9) -----------------------------

/// The deferred slot's assign message: ONE newline-terminated JSON line on
/// `--assign-sock`, carrying exactly the snapshot-pinned inputs the eager
/// arm takes on its command line (`--manifest`, `--hints`/`--hints-file`,
/// `--prefault`). The slot shape — `--store`, both handshake sockets,
/// `--fetch`/`--proxy`, the serve knobs — is fixed when the slot is spawned
/// (under `--fetch` the artifact URL itself pins the manifest: a mismatched
/// assign fails the pre-warm loudly). Wire conventions mirror the QEMU
/// pool's assign (memserve::PoolAssign): unknown fields ignored, the
/// optionals default out; the semantic checks — the manifest loads from the
/// slot's store, the hints load against it, prefault implies hints — are
/// the serve's: it owns the side effects and the `{"ok":false}` reply.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct FcAssign {
    pub manifest: String,
    #[serde(default)]
    pub hints: Option<String>,
    #[serde(default)]
    pub hints_file: Option<PathBuf>,
    #[serde(default)]
    pub prefault: bool,
}

impl FcAssign {
    /// Parse one assign line (shape only — see the struct doc).
    pub fn parse(line: &str) -> Result<Self> {
        serde_json::from_str(line).map_err(|e| err(format!("fc assign: {e}")))
    }
}

/// Bind the two handshake listeners with serve_fc_full's exact startup
/// semantics (stale-path removal, then nonblocking), factored out so the
/// deferred arm can bind them BEFORE its manifest exists: both handshakes
/// are restore-driven (they land inside the consumer's PUT /snapshot/load),
/// so a bound listener with no accept loop behind it yet is safe — the
/// kernel backlog queues the connection until the assign resolves.
pub fn bind_fc_listeners(sock: &Path, backend_sock: &Path) -> Result<(UnixListener, UnixListener)> {
    // Bind before anything else: the child Firecracker's snapshot/load
    // connects at PUT time, and nydusd's SET_MEM_TABLE can land any time
    // after the daemon starts.
    for path in [sock, backend_sock] {
        if path.exists() {
            std::fs::remove_file(path).map_err(CasError::Io)?;
        }
    }
    let front_listener = UnixListener::bind(sock).map_err(CasError::Io)?;
    let back_listener = UnixListener::bind(backend_sock).map_err(CasError::Io)?;
    front_listener.set_nonblocking(true).map_err(CasError::Io)?;
    back_listener.set_nonblocking(true).map_err(CasError::Io)?;
    Ok((front_listener, back_listener))
}

/// True when a connection is already queued on the listener (zero-timeout
/// poll). The deferred arm logs a handshake that beat its assign — it has
/// been parked in the kernel backlog since its connect and is served like
/// any other once the manifest resolves.
pub fn accept_pending(listener: &UnixListener) -> bool {
    let mut pfd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut pfd, 1, 0) > 0 && pfd.revents & libc::POLLIN != 0 }
}

/// The serve loop on already-bound listeners (bind_fc_listeners — they must
/// be nonblocking; the accept arm tolerates WouldBlock either way). Split
/// from serve_fc_full for the Phase 12 deferred arm, which binds long
/// before its manifest exists and reaches this point only after the assign
/// resolves.
#[allow(clippy::too_many_arguments)]
pub fn serve_fc_listeners(
    manifest: &Manifest,
    front_listener: UnixListener,
    back_listener: UnixListener,
    chunks: SharedChunks,
    max_faults: Option<u64>,
    opts: &FcServeOpts,
    log: &mut dyn FnMut(&str),
) -> Result<FcServeStats> {
    let mut pendings: Vec<Pending> = Vec::new();
    let mut streams: Vec<Stream> = Vec::new();
    let mut done: Vec<StreamStats> = Vec::new();
    let mut total_faults = 0u64;
    let mut prefault_spawned = false;

    loop {
        // (rebuild the poll set every pass: it is ≤ a handful of fds)
        let mut fds: Vec<libc::pollfd> = Vec::new();
        let mut targets: Vec<PollTarget> = Vec::new();
        for (listener, role) in [(&front_listener, ROLE_FIRECRACKER), (&back_listener, ROLE_BACKEND)]
        {
            fds.push(libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            targets.push(PollTarget::Listener(role));
        }
        for (i, p) in pendings.iter().enumerate() {
            fds.push(libc::pollfd {
                fd: p.conn.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            targets.push(PollTarget::Pending(i));
        }
        for (i, s) in streams.iter().enumerate() {
            fds.push(libc::pollfd {
                fd: s.uffd,
                events: libc::POLLIN,
                revents: 0,
            });
            targets.push(PollTarget::StreamUffd(i));
            fds.push(libc::pollfd {
                fd: s.conn.as_raw_fd(),
                events: 0, // HUP/ERR only: the protocol has no inbound bytes
                revents: 0,
            });
            targets.push(PollTarget::StreamConn(i));
        }

        // Exit only when at least one stream was established and every
        // stream has ended (a peer that never connected must not end the
        // serve; a dead peer must not end the OTHER stream).
        if !done.is_empty() && streams.is_empty() && pendings.is_empty() {
            break;
        }
        if max_faults.is_some_and(|max| total_faults >= max) {
            break;
        }

        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(CasError::Io(e));
        }

        // Collect first, mutate after (indices into pendings/streams).
        let mut accepts = Vec::new();
        let mut pending_ready = Vec::new();
        let mut uffd_ready = Vec::new();
        let mut conn_dead = Vec::new();
        for (pfd, target) in fds.iter().zip(targets.iter()) {
            if pfd.revents == 0 {
                continue;
            }
            match target {
                PollTarget::Listener(role) => accepts.push(*role),
                PollTarget::Pending(i) => {
                    if pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                        pending_ready.push(*i);
                    }
                }
                PollTarget::StreamUffd(i) => {
                    if pfd.revents & libc::POLLIN != 0 {
                        uffd_ready.push(*i);
                    }
                    if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                        conn_dead.push(*i);
                    }
                }
                PollTarget::StreamConn(i) => {
                    if pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)
                        != 0
                    {
                        conn_dead.push(*i);
                    }
                }
            }
        }

        for role in accepts {
            let listener = if role == ROLE_FIRECRACKER {
                &front_listener
            } else {
                &back_listener
            };
            match listener.accept() {
                Ok((conn, _)) => {
                    set_nonblocking(&conn)?;
                    pendings.push(Pending { role, conn });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(CasError::Io(e)),
            }
        }

        // Handshakes, highest index first so removals stay valid.
        pending_ready.sort_unstable();
        pending_ready.dedup();
        for i in pending_ready.into_iter().rev() {
            let pending = pendings.remove(i);
            match recv_handshake(&pending.conn) {
                Ok((regions, uffd)) => {
                    log(&format!(
                        "{} handshake: {} region(s), uffd fd {}",
                        pending.role,
                        regions.len(),
                        uffd
                    ));
                    // Phase 11 prefault: the handshake is the FC serve's
                    // ready signal — registration just went live, so the
                    // hinted slots can be pushed into guest RAM through a
                    // dup of this uffd. Firecracker-side only (its VMAs are
                    // the guest vCPUs' view).
                    if pending.role == ROLE_FIRECRACKER && !prefault_spawned {
                        if let Some(hinted) = &opts.prefault {
                            let dup = unsafe { libc::dup(uffd) };
                            if dup < 0 {
                                log(&format!(
                                    "prefault: dup uffd: {}",
                                    std::io::Error::last_os_error()
                                ));
                            } else {
                                let pf_regions = regions.clone();
                                let pf_manifest = manifest.clone();
                                let pf_hinted = hinted.clone();
                                let pf_chunks = Arc::clone(&chunks);
                                std::thread::spawn(move || {
                                    let mut plog = |line: &str| eprintln!("memsnap serve: {line}");
                                    fc_prefault(
                                        dup,
                                        &pf_regions,
                                        &pf_manifest,
                                        &pf_hinted,
                                        &pf_chunks,
                                        &mut plog,
                                    );
                                });
                                prefault_spawned = true;
                            }
                        }
                    }
                    streams.push(Stream {
                        conn: pending.conn,
                        uffd,
                        regions,
                        stats: StreamStats {
                            role: pending.role,
                            ..Default::default()
                        },
                    });
                }
                Err(CasError::Io(e)) => {
                    // Any transport failure here is a dead peer (EOF,
                    // reset): its stream ends, the serve carries on. A
                    // malformed handshake (bad JSON, no fd) is a protocol
                    // violation between our own components and stays fatal.
                    log(&format!(
                        "{} peer went away before its handshake ({e}; ignored)",
                        pending.role
                    ));
                }
                Err(e) => return Err(e),
            }
        }

        for i in uffd_ready {
            if i >= streams.len() {
                continue;
            }
            // Drain this uffd: one 32-byte uffd_msg per read until
            // WouldBlock. A short/zero read means the fd is done
            // (spurious on a uffd; treated as end-of-stream, not fatal).
            loop {
                let mut msg = [0u8; UFFD_MSG_LEN];
                let n = unsafe {
                    libc::read(
                        streams[i].uffd,
                        msg.as_mut_ptr() as *mut libc::c_void,
                        msg.len(),
                    )
                };
                if n < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::Interrupted
                    {
                        break;
                    }
                    return Err(CasError::Io(e));
                }
                if n == 0 {
                    log("uffd read returned EOF; ending the stream");
                    conn_dead.push(i);
                    break;
                }
                if n as usize != UFFD_MSG_LEN {
                    return Err(err(format!("uffd short read: {n} bytes")));
                }
                if msg[0] != UFFD_EVENT_PAGEFAULT {
                    log(&format!("uffd event {:#x} (ignored)", msg[0]));
                    continue;
                }
                let addr = u64::from_ne_bytes(msg[16..24].try_into().expect("8 bytes"));
                let fill = resolve_fault_extent(&streams[i].regions, manifest, addr, opts.readahead)?;
                total_faults += 1;
                streams[i].stats.faults += 1;
                // Touched bits land at resolution, before the copy attempt
                // (an EEXIST skip still counts), for every slot of the
                // extent — a partial copy's tail pages are populated too,
                // their faults never fire, so this is their only record.
                if let (Some(t), FillExtent::Copy { slot, pages, .. }) = (&opts.touched, &fill) {
                    let mut t = t.lock().unwrap();
                    for s in *slot..*slot + *pages {
                        t.mark_linear(s);
                    }
                }
                if let Some((pages, bytes)) = fill_extent(streams[i].uffd, &fill, manifest, &chunks)? {
                    streams[i].stats.pages_served += pages;
                    streams[i].stats.bytes_served += bytes;
                    streams[i].stats.extents_served += 1;
                }
            }
        }

        // End dead streams, highest index first.
        conn_dead.sort_unstable();
        conn_dead.dedup();
        for i in conn_dead.into_iter().rev() {
            if i < streams.len() {
                let s = streams.remove(i);
                log(&format!(
                    "{} stream ended (faults={} pages={} bytes={})",
                    s.stats.role, s.stats.faults, s.stats.pages_served, s.stats.bytes_served
                ));
                done.push(s.end());
            }
        }
    }

    let mut stats = FcServeStats::default();
    for s in done.into_iter().chain(streams.into_iter().map(Stream::end)) {
        stats.faults += s.faults;
        stats.pages_served += s.pages_served;
        stats.bytes_served += s.bytes_served;
        stats.extents_served += s.extents_served;
        stats.streams.push(s);
    }
    log(&format!(
        "done faults={} pages={} bytes={}",
        stats.faults, stats.pages_served, stats.bytes_served
    ));
    Ok(stats)
}


// -- Gate 12 warmup-9 flake regression ------------------------------------------
//
// The flake: one pooled Firecracker checkout restored but stalled pre-fs
// (guest echoed GO, never VERIFY_OK; serve idle in poll; nydusd registered
// its mem-table then no FUSE traffic). The syscall-trace post-mortem
// (scripts/spike/spike-fc-pool-stall.sh, STRACE=1) showed the mechanism:
//
//   1. nydusd's vhost-user message thread faulted a vring page inside
//      SET_VRING_ADDR — the event queued on the backend uffd and the thread
//      parked in handle_userfault;
//   2. the guest touched the SAME page; its fault on the Firecracker uffd
//      was filled with UFFDIO_COPY, landing the page in the SHARED memfd
//      page cache (and waking only that ctx's waiters);
//   3. the serve then processed the backend's queued event, got EEXIST from
//      UFFDIO_COPY (page already in the shared cache), and skipped it —
//      WITHOUT a UFFDIO_WAKE, so the backend thread stayed parked forever,
//      the fs device's rings were never re-enabled, and the guest waited
//      on its first FUSE request indefinitely.
//
// The anon single-uffd intuition "EEXIST ⇒ an earlier copy already woke
// every waiter" does NOT transfer to two uffd ctxs over one shmem backing:
// the copy that populated the page ran on the OTHER ctx. fill_extent's
// EEXIST path now wakes the range (wake_range); these tests pin it against
// real kernel uffds in the production topology (one memfd, two MAP_SHARED
// mappers, one uffd per mapper).
#[cfg(test)]
mod tests {
    use super::*;
    use crate::memserve::{shared_chunks, StoreMut};
    use crate::memsnap::BlockManifest;
    use std::sync::mpsc;
    use std::time::Duration;

    // uffd ioctl pins (linux/userfaultfd.h), as in memserve.rs.
    const USERFAULTFD_IOC_NEW: libc::Ioctl = 0xAA00;
    const UFFDIO_API: u64 = 0xC018_AA3F;
    const UFFDIO_REGISTER: u64 = 0xC020_AA00;
    const UFFDIO_MODE_MISSING: u64 = 1;
    const NP: usize = PAGE_SIZE as usize;

    #[repr(C)]
    struct UffdioApi {
        api: u64,
        features: u64,
        ioctls: u64,
    }
    #[repr(C)]
    struct UffdioRegister {
        range_start: u64,
        range_len: u64,
        mode: u64,
        ioctls: u64,
    }

    /// The production topology in one process: one memfd (guest RAM), two
    /// MAP_SHARED mappers ("vmm" A and "backend" B), each registered
    /// MISSING with its own uffd. uffd delivery is VMA-scoped, so A's
    /// faults queue on uffd_a and B's on uffd_b — exactly the two
    /// production processes' arrangement.
    struct TwoUffd {
        memfd: RawFd,
        vma_a: u64,
        vma_b: u64,
        uffd_a: RawFd,
        uffd_b: RawFd,
        len: u64,
    }

    impl TwoUffd {
        fn new(pages: u64) -> Self {
            let len = pages * PAGE_SIZE;
            let memfd = unsafe {
                libc::syscall(libc::SYS_memfd_create, c"flk9".as_ptr(), 0u32) as i32
            };
            assert!(memfd >= 0, "memfd_create: {}", std::io::Error::last_os_error());
            let r = unsafe { libc::ftruncate(memfd, len as i64) };
            assert_eq!(r, 0, "ftruncate: {}", std::io::Error::last_os_error());
            let map = || unsafe {
                let p = libc::mmap(
                    std::ptr::null_mut(),
                    len as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    memfd,
                    0,
                );
                assert_ne!(p, libc::MAP_FAILED, "mmap: {}", std::io::Error::last_os_error());
                p as u64
            };
            let (vma_a, vma_b) = (map(), map());
            let register = |vma: u64| {
                let devfd = unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
                assert!(devfd >= 0, "open(/dev/userfaultfd): {}", std::io::Error::last_os_error());
                let uffd = unsafe { libc::ioctl(devfd, USERFAULTFD_IOC_NEW, libc::O_CLOEXEC) };
                unsafe { libc::close(devfd) };
                assert!(uffd >= 0, "USERFAULTFD_IOC_NEW: {}", std::io::Error::last_os_error());
                let mut api = UffdioApi { api: 0xAA, features: 0, ioctls: 0 };
                let r = unsafe { libc::ioctl(uffd, UFFDIO_API, &mut api) };
                assert_eq!(r, 0, "UFFDIO_API: {}", std::io::Error::last_os_error());
                assert_ne!(api.features & (1 << 5), 0, "kernel lacks MISSING_SHMEM");
                let mut reg = UffdioRegister {
                    range_start: vma,
                    range_len: len,
                    mode: UFFDIO_MODE_MISSING,
                    ioctls: 0,
                };
                let r = unsafe { libc::ioctl(uffd, UFFDIO_REGISTER, &mut reg) };
                assert_eq!(r, 0, "UFFDIO_REGISTER: {}", std::io::Error::last_os_error());
                assert_eq!(reg.ioctls & 0b11000, 0b11000, "COPY+ZEROPAGE unavailable");
                uffd
            };
            let (uffd_a, uffd_b) = (register(vma_a), register(vma_b));
            TwoUffd { memfd, vma_a, vma_b, uffd_a, uffd_b, len }
        }
    }

    impl Drop for TwoUffd {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.vma_a as *mut libc::c_void, self.len as usize);
                libc::munmap(self.vma_b as *mut libc::c_void, self.len as usize);
                libc::close(self.uffd_a);
                libc::close(self.uffd_b);
                libc::close(self.memfd);
            }
        }
    }

    /// Read the faulting byte at vma+off on a thread; the byte arrives on
    /// the channel once the fault resolves (never, if nobody answers/wakes).
    fn fault_reader(vma: u64, off: u64) -> mpsc::Receiver<u8> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let b = unsafe { ((vma + off) as *const u8).read_volatile() };
            let _ = tx.send(b);
        });
        rx
    }

    /// Consume one event (blocking); returns the fault address.
    fn read_event_addr(uffd: RawFd) -> u64 {
        let mut msg = [0u8; UFFD_MSG_LEN];
        let n = unsafe { libc::read(uffd, msg.as_mut_ptr() as *mut libc::c_void, msg.len()) };
        assert_eq!(n as usize, UFFD_MSG_LEN, "uffd read: {}", std::io::Error::last_os_error());
        assert_eq!(msg[0], UFFD_EVENT_PAGEFAULT, "expected a pagefault event");
        u64::from_ne_bytes(msg[16..24].try_into().unwrap())
    }

    /// Populate one page through a uffd WITHOUT a pending fault — the
    /// production "other path" (the serve filling the guest's own fault on
    /// the other uffd, which lands the page in the shared page cache and
    /// wakes only this ctx).
    fn copy_page(uffd: RawFd, dst: u64, byte: u8) {
        let page = [byte; NP];
        let mut req = UffdioCopy { dst, src: page.as_ptr() as u64, len: PAGE_SIZE, mode: 0, copy: 0 };
        let r = unsafe { libc::ioctl(uffd, UFFDIO_COPY, &mut req) };
        assert_eq!(r, 0, "UFFDIO_COPY: {}", std::io::Error::last_os_error());
    }

    struct OnePageChunks;
    impl crate::memserve::ChunkSource for OnePageChunks {
        fn chunk(&self, _h: &Hash) -> Result<Vec<u8>> {
            // Distinct from copy_page's 0xA5 so a wrong fill is detectable.
            let mut body = Vec::with_capacity(8 + NP);
            body.extend_from_slice(&PAGE_SIZE.to_le_bytes());
            body.extend_from_slice(&[0x5Au8; NP]);
            Ok(body)
        }
        fn store_mut(&self) -> StoreMut<'_> {
            unimplemented!("fill_extent never asks for the store")
        }
    }

    fn one_slot_manifest(h: Hash) -> Manifest {
        Manifest {
            version: MANIFEST_VERSION_FC,
            prefix: Vec::new(),
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            blocks: vec![BlockManifest {
                name: b"ram0".to_vec(),
                used_length: PAGE_SIZE,
                page_hashes: vec![h],
            }],
            tail_hash: zero_chunk_hash(),
            branch: "main".into(),
            fs_root: zero_chunk_hash(),
        }
    }

    /// The warmup-9 interleaving, driven deterministically: the backend
    /// mapper faults a page (event queued on uffd_b, thread parked), the
    /// vmm mapper's uffd populates the same shared-cache page, then
    /// fill_extent processes the backend event. EEXIST is asserted (the
    /// page IS already present), and the parked thread must return — with
    /// the other path's content. Pre-fix: recv_timeout expires (the thread
    /// parked in handle_userfault forever — the observed flake).
    fn eexist_skip_wakes_the_cross_uffd_waiter(fill_for: fn(u64) -> FillExtent) {
        let t = TwoUffd::new(1);
        let rx = fault_reader(t.vma_b, 0);
        let addr = read_event_addr(t.uffd_b);
        assert_eq!(addr, t.vma_b);
        copy_page(t.uffd_a, t.vma_a, 0xA5);
        let m = one_slot_manifest(Hash([7u8; 32]));
        let chunks = shared_chunks(OnePageChunks);
        let done = fill_extent(t.uffd_b, &fill_for(t.vma_b), &m, &chunks).expect("fill_extent");
        assert_eq!(done, None, "EEXIST: the page reached the shared cache via the other uffd");
        let got = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("EEXIST skip left the backend waiter parked (Gate 12 warmup-9)");
        assert_eq!(got, 0xA5, "the re-woken thread maps the shared-cache page");
    }

    #[test]
    fn eexist_skip_wakes_the_cross_uffd_waiter_copy() {
        eexist_skip_wakes_the_cross_uffd_waiter(|addr| FillExtent::Copy { addr, slot: 0, pages: 1 });
    }

    #[test]
    fn eexist_skip_wakes_the_cross_uffd_waiter_zero() {
        eexist_skip_wakes_the_cross_uffd_waiter(|addr| FillExtent::Zero { addr, pages: 1 });
    }
}
