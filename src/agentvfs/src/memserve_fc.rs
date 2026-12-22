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
//!
//! p116: per-stream serve threads. The coordinator (the caller's thread)
//! keeps ONE poll loop for the two handshake listeners, the pending
//! handshakes, and the established streams' handshake conns (HUP/ERR
//! liveness only); a completed handshake now spawns that stream's WORKER
//! thread, which owns the uffd and drains it exactly like the serial inner
//! loop did — the firecracker and backend fills proceed in parallel
//! instead of serializing behind one loop. Per-uffd ownership keeps the
//! load-bearing invariants intact: every ioctl for a uffd — the
//! fill_extent/fill_granule AND its wake_range pair — runs on that uffd's
//! one worker, so the Gate 12 EEXIST cross-wake discipline above is
//! unchanged even with the two workers racing on the shared memfd. A
//! worker's fatal fault (outside every region, past the manifest, a
//! chunk-source error) still kills the whole serve: the worker reports the
//! error to the coordinator, which stops the other workers (an in-flight
//! fill finishes, nothing new is dispatched) and returns the FIRST error —
//! the threaded equivalent of the serial loop's immediate Err, which left
//! the other stream dead-on-arrival anyway (the serve process exits).
//! `AGENTVFS_FC_SERVE_THREADS=0` forces the serial loop (serve_fc_serial —
//! the p114-and-before body, kept bit-identical for A/B and the
//! exact-fault-count tests); the default is the threaded path.
//!
//! p119: the fork-FAMILY serve. A sandbox fork spawns N children that all
//! restore the SAME manifest against the SAME parent store by construction,
//! so one serve process can own the whole family: serve_fc_family takes 2N
//! listeners (child i contributes a firecracker + a backend handshake
//! listener, children indexed 0..N internally) over ONE shared chunk source
//! — the point is sibling locality, the children replaying the same suffix
//! share every decoded chunk and the readahead-warmed page cache instead of
//! re-decoding per process. The p116 coordinator generalizes in place (the
//! single-pair path now runs through it at N=1 — serve_fc_listeners is a
//! thin wrapper, parity pinned by the dual-mode tests): Pending/LiveStream
//! carry the child, every per-stream worker is unchanged (per-uffd
//! ownership, the Gate 12 EEXIST cross-wake, and the OwnedUffd
//! close-on-every-exit discipline ride across untouched). What changes is
//! failure scope and termination. Failure: a worker's error poisons ONLY
//! its child — the child's first error is recorded, that child's other
//! live streams get their stop flag, siblings of other children keep
//! serving (their shared chunk source stays healthy); a late handshake for
//! a poisoned child spawns with the stop pre-set (exits immediately,
//! zeroed stats, no new error). Termination: N>1 exits when every child's
//! BOTH roles have handshaked (a per-child pair mask, not a raw stream
//! count) and all workers reported (live == 0, no pendings), or ALL
//! children poisoned (a single child's poison never short-circuits the
//! wait — a healthy sibling may still be about to connect), or the global
//! bound/coordinator fatal — a child that never connects parks the serve
//! until its owner kills the process, exactly the single-pair
//! nobody-connected shape; N=1 keeps today's exact rule (established > 0).
//! At exit any recorded error returns Err(first error in arrival order)
//! after every stream is reaped (their end lines merge and log first).

use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::error::{CasError, Result};
use crate::hash::Hash;
use crate::memsnap::{
    load_manifest_from_reader, zero_chunk_hash, Manifest, MemoryRecordReader, MANIFEST_VERSION_FC,
    PAGE_SIZE,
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
/// page space uses (slot p == memfd offset p*4096). `granule` is the
/// backing's fill granule (the handshake's page_size): PAGE_SIZE for
/// anon/shmem guest RAM, 2 MiB when Firecracker runs `huge_pages: "2M"`
/// (hugetlbfs memfd). Hugetlbfs ranges accept only WHOLE-granule
/// UFFDIO_COPYs — smaller fills EINVAL and ZEROPAGE is not offered at
/// all — so the serve routes granule>PAGE_SIZE streams to the
/// whole-granule path (resolve_fault_granule/fill_granule).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionMapping {
    pub base: u64,
    pub size: u64,
    pub offset: u64,
    pub granule: u64,
}

#[derive(serde::Deserialize)]
struct WireRegion {
    base_host_virt_addr: u64,
    size: u64,
    offset: u64,
    // Firecracker reports the region's page size (4 KiB, or 2 MiB for
    // huge_pages:"2M"); the vendored nydusd reports its mem-table
    // backing's. Absent/0 means the 4 KiB default (the pre-hugetlbfs
    // handshakes). The manifest's slot arithmetic stays 4 KiB either
    // way — the granule only sizes the FILL unit.
    #[serde(default)]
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
        // The fill granule: absent/0 is the pre-hugetlbfs handshake (4 KiB
        // path). A granule must be a power-of-two multiple of PAGE_SIZE —
        // granule arithmetic below masks with !(granule-1). Whole-granule
        // regions are a Firecracker hugetlbfs guarantee (mem_size_mib is a
        // 2 MiB multiple there); a violating region could never be filled
        // exactly, so reject it at the handshake, not at the first fault.
        let granule = if r.page_size == 0 { PAGE_SIZE } else { r.page_size };
        if granule % PAGE_SIZE != 0 || !granule.is_power_of_two() {
            return Err(err(format!(
                "region {:#x}: page_size {granule:#x} is not a power-of-two page multiple",
                r.base_host_virt_addr
            )));
        }
        if r.size % granule != 0 || r.offset % granule != 0 {
            return Err(err(format!(
                "region {:#x}+({:#x} off {:#x}): not whole granules ({granule:#x})",
                r.base_host_virt_addr, r.size, r.offset
            )));
        }
        out.push(RegionMapping {
            base: r.base_host_virt_addr,
            size: r.size,
            offset: r.offset,
            granule,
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
                "page_size": r.granule,
                "page_size_kib": r.granule / 1024,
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
/// startup rather than at the first fault. A v4 sparse manifest resolves
/// through its parent chain (the dense decoder refuses it by design); the
/// resolved form is the v3 shape the serve walks. Accepts any
/// `MemoryRecordReader` (`MemStore` or a `LayeredMemoryReader`).
pub fn load_fc_manifest(store: &dyn MemoryRecordReader, manifest: &Hash) -> Result<Manifest> {
    let m = load_manifest_from_reader(store, manifest)?;
    if m.version != MANIFEST_VERSION_FC {
        return Err(err(
            "not a firecracker manifest (use plain memsnap serve for QEMU snapshots)",
        ));
    }
    Ok(m)
}

/// `load_fc_manifest` over the writable primary store plus read-only parent
/// layers, nearest-first: manifest records (including a sparse v4 chain)
/// resolve through child then parents.
pub fn load_fc_manifest_layered(
    store: &MemStore,
    parent_layers: &[MemStore],
    manifest: &Hash,
) -> Result<Manifest> {
    if parent_layers.is_empty() {
        return load_fc_manifest(store, manifest);
    }
    let reader = crate::memserve::layered_memory_reader(store, parent_layers)?;
    load_fc_manifest(&reader, manifest)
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

// -- hugetlbfs whole-granule fills --------------------------------------------------
//
// Firecracker `huge_pages: "2M"` backs guest RAM with a hugetlbfs memfd,
// whose uffd semantics differ from shmem/anon in three ways that shape the
// serve (all pinned empirically on the 7.0 gate host and by the
// kernel-backed tests at the bottom of this file):
//   1. fills are whole-granule only: UFFDIO_COPY must be 2 MiB-aligned in
//      dst and len (smaller EINVALs) and UFFDIO_ZEROPAGE is not offered
//      at all — zero granules ride the same COPY from a zero buffer;
//   2. a missing fault's event address is the GRANULE base, and once the
//      granule is populated no further faults fire inside it;
//   3. UFFDIO_COPY does NOT wake the parked faulting thread (the anon/
//      shmem auto-wake does not transfer): the explicit UFFDIO_WAKE after
//      every granule COPY — success or EEXIST — is the only thing that
//      un-parks the faulting vCPU/backend thread.

/// One hugetlbfs granule's fill: every slot of the granule assembled and
/// pushed in ONE UFFDIO_COPY. `slot` is the granule's first slot in the
/// manifest's linear page space; `pages` is slots-per-granule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GranuleFill {
    pub addr: u64,
    pub slot: u64,
    pub pages: u64,
}

/// The granule analog of `resolve_fault`: map the fault to its containing
/// granule in memfd space (granule arithmetic on the offset, so region
/// base alignment is irrelevant), then back to the reporting stream's
/// host-virt base. The whole granule must be inside the manifest — with
/// Firecracker's hugetlbfs mem sizes (2 MiB multiples) it always is; a
/// short granule could never be filled exactly, so it is fatal, never
/// fabricated around.
pub fn resolve_fault_granule(
    regions: &[RegionMapping],
    m: &Manifest,
    addr: u64,
) -> Result<GranuleFill> {
    let addr = addr & !(PAGE_SIZE - 1);
    let Some(region) = regions
        .iter()
        .find(|r| addr >= r.base && addr < r.base + r.size)
    else {
        return Err(err(format!(
            "fault at {addr:#x} outside every registered region"
        )));
    };
    let granule = region.granule;
    let memfd_off = region.offset + (addr - region.base);
    let goff = memfd_off & !(granule - 1);
    let slot = goff / PAGE_SIZE;
    let pages = granule / PAGE_SIZE;
    if fc_slot_hash(m, slot + pages - 1).is_none() {
        return Err(err(format!("granule at slot {slot} past the manifest")));
    }
    Ok(GranuleFill {
        addr: region.base + (goff - region.offset),
        slot,
        pages,
    })
}

fn granule_echo_span(m: &Manifest, fill: &GranuleFill) -> Option<(u64, u64)> {
    let zero = zero_chunk_hash();
    (fill.slot..fill.slot + fill.pages)
        .any(|slot| fc_slot_hash(m, slot).is_some_and(|hash| *hash != zero))
        .then_some((fill.slot, fill.pages))
}

/// Fill one granule through the reporting uffd: assemble ALL slots (zero
/// slots as zeros — hugetlbfs has no ZEROPAGE), ONE UFFDIO_COPY, then the
/// mandatory UFFDIO_WAKE (point 3 above — also on the EEXIST skip, the
/// two-uffd cross-wake wake_range documents). Returns the (pages, bytes)
/// filled, or None on EEXIST (the other mapper's path populated the
/// granule first; nothing served, nothing counted).
fn fill_granule(
    uffd: RawFd,
    fill: &GranuleFill,
    m: &Manifest,
    chunks: &SharedChunks,
) -> Result<Option<(u64, u64)>> {
    let zero = zero_chunk_hash();
    let len = fill.pages * PAGE_SIZE;
    // p114: page bytes land directly in the payload slices — no per-page
    // body Vec, no extra copy.
    let mut payload = vec![0u8; len as usize];
    for (i, s) in (fill.slot..fill.slot + fill.pages).enumerate() {
        let Some(h) = fc_slot_hash(m, s) else {
            return Err(err(format!("granule slot {s} past the manifest")));
        };
        if *h != zero {
            chunks.page_into(
                h,
                &mut payload[i * PAGE_SIZE as usize..(i + 1) * PAGE_SIZE as usize],
            )?;
        }
    }
    let mut req = UffdioCopy {
        dst: fill.addr,
        src: payload.as_ptr() as u64,
        len,
        mode: 0,
        copy: 0,
    };
    let done = fill_extent_ioctl(fill.pages as usize, || {
        let r = unsafe { libc::ioctl(uffd, UFFDIO_COPY, &mut req) };
        let r = if r == -1 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(r as i64)
        };
        (r, req.copy)
    })
    .map_err(|e| err(format!("UFFDIO_COPY {:#x} (granule): {e}", fill.addr)))?;
    wake_range(uffd, fill.addr, len)?;
    Ok(done.map(|p| (p, p * PAGE_SIZE)))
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
            // p114: page bytes land directly in the payload slices — no
            // per-page body Vec, no extra copy.
            let mut payload = vec![0u8; pages as usize * PAGE_SIZE as usize];
            for (i, s) in (*slot..*slot + pages).enumerate() {
                let Some(h) = fc_slot_hash(m, s) else {
                    return Err(err(format!("extent slot {s} past the manifest")));
                };
                chunks.page_into(
                    h,
                    &mut payload[i * PAGE_SIZE as usize..(i + 1) * PAGE_SIZE as usize],
                )?;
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
    /// The owning child of a family serve (p119): 0-based, the listener
    /// pair's position. Single-pair serves — and the serial reference
    /// loop — are child 0; the CLI's family SERVED_CHILD rollups
    /// aggregate on it (printed 1-based).
    pub child: usize,
    pub faults: u64,
    pub pages_served: u64,
    pub bytes_served: u64,
    /// UFFDIO fills issued (Phase 11 readahead): a per-page fill counts as
    /// an extent of 1, so faults == extents under `--readahead 0`.
    pub extents_served: u64,
    pub handshake_us: u64,
    pub first_fault_us: Option<u64>,
    pub first_fault_fill_us: Option<u64>,
    pub fill_calls: u64,
    pub fill_time_us: u64,
    pub max_fill_us: u64,
    pub done_us: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
}

fn timing_enabled() -> bool {
    std::env::var_os("AGENTVFS_MEMSNAP_TIMING").is_some_and(|value| value == "1")
}

/// `_us` timestamps are relative to the serve process start, including idle
/// time between fork batches. Cache counters are cumulative for that process,
/// not per-stream measurements.
pub fn served_timing(stats: &StreamStats) -> String {
    let optional = |value: Option<u64>| {
        value.map_or_else(|| "none".to_string(), |value| value.to_string())
    };
    format!(
        "SERVED_TIMING role={} child={} handshake_us={} first_fault_us={} first_fault_fill_us={} fill_calls={} fill_time_us={} max_fill_us={} done_us={} cache_hits={} cache_misses={}",
        stats.role,
        stats.child + 1,
        stats.handshake_us,
        optional(stats.first_fault_us),
        optional(stats.first_fault_fill_us),
        stats.fill_calls,
        stats.fill_time_us,
        stats.max_fill_us,
        stats.done_us,
        stats.cache_hits,
        stats.cache_misses
    )
}

fn record_fill_timing(
    stats: &mut StreamStats,
    started: Option<Instant>,
    first_fault: Option<Instant>,
) {
    let Some(started) = started else {
        return;
    };
    let elapsed = started.elapsed().as_micros() as u64;
    stats.fill_calls += 1;
    stats.fill_time_us += elapsed;
    stats.max_fill_us = stats.max_fill_us.max(elapsed);
    if let Some(first_fault) = first_fault {
        stats.first_fault_fill_us = Some(first_fault.elapsed().as_micros() as u64);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EchoStats {
    pub child: usize,
    pub sent_pages: u64,
    pub filled_pages: u64,
    pub eexist_pages: u64,
    pub dropped_pages: u64,
    pub no_target_pages: u64,
    pub errors: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FcServeStats {
    pub streams: Vec<StreamStats>,
    pub faults: u64,
    pub pages_served: u64,
    pub bytes_served: u64,
    pub extents_served: u64,
    pub echo: Vec<EchoStats>,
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
    started: Instant,
    timing: bool,
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe { libc::close(self.uffd) };
    }
}

impl Stream {
    fn end(mut self) -> StreamStats {
        if self.timing {
            self.stats.done_us = self.started.elapsed().as_micros() as u64;
        }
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
    /// Best-effort FC-only sibling echo for a family serve.
    pub echo: bool,
    /// Maximum queued extents per child; producers drop instead of blocking.
    pub echo_queue: usize,
}

/// The FC prefault worker: build the (guest address, chunk hash) worklist
/// from the hinted (block, bitmap) pairs — slots map through the firecracker
/// stream's regions (the same cumulative arithmetic resolve_fault uses) —
/// then push it through a dup of that stream's uffd. Ownership is explicit
/// under the p116 per-stream workers: the stream's serve worker owns the
/// ORIGINAL uffd fd, this thread owns the dup and closes it when its walk
/// ends (the close below). Runs its course and exits; the fault path stays
/// the correctness owner throughout.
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
    if regions.iter().all(|r| r.granule <= PAGE_SIZE) {
        prefault_copy_slots(uffd, &slots, chunks, log);
    } else {
        // Hugetlbfs: hinted slots fill their whole granules (the granule
        // carries every slot's manifest content, hinted or not — the same
        // fill the fault path would push, just early).
        let mut granules: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
        for (addr, _) in &slots {
            let fill = match resolve_fault_granule(regions, m, *addr) {
                Ok(f) => f,
                Err(e) => {
                    log(&format!("prefault: resolve {addr:#x}: {e}"));
                    continue;
                }
            };
            if !granules.insert(fill.addr) {
                continue; // a hinted neighbour already filled this granule
            }
            let __fill_t = crate::census::mm_timer();
            let __filled = fill_granule(uffd, &fill, m, chunks);
            match __filled {
                Ok(f) => {
                    __fill_t.done(
                        f.map(|(p, _)| p).unwrap_or(0),
                        f.map(|(_, b)| b).unwrap_or(0),
                    );
                }
                Err(e) => {
                    log(&format!("prefault: {e}"));
                    break;
                }
            }
        }
        log(&format!(
            "prefault: copied {} hinted granules ({} hinted slots)",
            granules.len(),
            slots.len()
        ));
    }
    unsafe { libc::close(uffd) };
}

/// Serve both uffds until every established stream is dead or `max_faults`
/// faults were served (the test bound; None = run until teardown).
/// `manifest` must be the FC form (load_fc_manifest). The original
/// one-page-per-fault form; `serve_fc_full` adds the Phase 11 knobs. Since
/// p116 this is the THREADED serve (per-stream workers — the module doc);
/// `AGENTVFS_FC_SERVE_THREADS=0` at the CLI dispatch, or a direct call to
/// `serve_fc_serial`, runs the serial loop instead.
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
/// and the touched-set recorder / prefault (Design item 4). The p116
/// threaded path since the knobs' plumbing is mode-independent — the
/// knobs are handed to each stream's worker untouched.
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

/// The SERIAL serve loop on already-bound listeners (bind_fc_listeners —
/// they must be nonblocking; the accept arm tolerates WouldBlock either
/// way): the p114-and-before single-poll-loop body, kept bit-identical as
/// the threaded serve's reference — for A/B and for the tests that pin
/// exact fault counts against `max_faults` (the threaded bound is
/// best-effort; in-flight fills may carry the total past it). The CLI
/// reaches this via AGENTVFS_FC_SERVE_THREADS=0 at its dispatch
/// (fc_serve_serial); the default path is the p116 threaded
/// serve_fc_listeners below. Split from serve_fc_full for the Phase 12
/// deferred arm, which binds long before its manifest exists and reaches
/// this point only after the assign resolves.
#[allow(clippy::too_many_arguments)]
pub fn serve_fc_serial(
    manifest: &Manifest,
    front_listener: UnixListener,
    back_listener: UnixListener,
    chunks: SharedChunks,
    max_faults: Option<u64>,
    opts: &FcServeOpts,
    log: &mut dyn FnMut(&str),
) -> Result<FcServeStats> {
    crate::census::init("mm");
    let serve_started = Instant::now();
    let timing = timing_enabled();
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
                    // dup of this uffd (the dup moves to the prefault
                    // thread and is its own to close; the original fd
                    // stays with this stream — its serve worker under the
                    // p116 threading). Firecracker-side only (its VMAs are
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
                            handshake_us: if timing {
                                serve_started.elapsed().as_micros() as u64
                            } else {
                                0
                            },
                            ..Default::default()
                        },
                        started: serve_started,
                        timing,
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
                let first_fault = (timing && streams[i].stats.first_fault_us.is_none()).then(|| {
                    streams[i].stats.first_fault_us =
                        Some(streams[i].started.elapsed().as_micros() as u64);
                    Instant::now()
                });
                // Hugetlbfs streams fill whole granules (the handshake's
                // page_size, carried on the region); the 4 KiB extent path
                // below is unchanged for anon/shmem guest RAM.
                let granule = streams[i]
                    .regions
                    .iter()
                    .find(|r| addr >= r.base && addr < r.base + r.size)
                    .map(|r| r.granule)
                    .unwrap_or(PAGE_SIZE);
                if granule > PAGE_SIZE {
                    let fill = resolve_fault_granule(&streams[i].regions, manifest, addr)?;
                    total_faults += 1;
                    streams[i].stats.faults += 1;
                    crate::census::mm_fault();
                    // Every slot of the granule is populated now — mark
                    // them all (zero-hash slots included; fc_prefault
                    // filters those back out).
                    if let Some(t) = &opts.touched {
                        let mut t = t.lock().unwrap();
                        for s in fill.slot..fill.slot + fill.pages {
                            t.mark_linear(s);
                        }
                    }
                    let fill_started = timing.then(Instant::now);
                    let __fill_t = crate::census::mm_timer();
                    let __filled = fill_granule(streams[i].uffd, &fill, manifest, &chunks)?;
                    __fill_t.done(
                        __filled.map(|(p, _)| p).unwrap_or(0),
                        __filled.map(|(_, b)| b).unwrap_or(0),
                    );
                    record_fill_timing(&mut streams[i].stats, fill_started, first_fault);
                    if let Some((pages, bytes)) = __filled {
                        streams[i].stats.pages_served += pages;
                        streams[i].stats.bytes_served += bytes;
                        streams[i].stats.extents_served += 1;
                    }
                    continue;
                }
                let fill = resolve_fault_extent(&streams[i].regions, manifest, addr, opts.readahead)?;
                total_faults += 1;
                streams[i].stats.faults += 1;
                crate::census::mm_fault();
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
                let fill_started = timing.then(Instant::now);
                let __fill_t = crate::census::mm_timer();
                let __filled = fill_extent(streams[i].uffd, &fill, manifest, &chunks)?;
                __fill_t.done(
                    __filled.map(|(p, _)| p).unwrap_or(0),
                    __filled.map(|(_, b)| b).unwrap_or(0),
                );
                record_fill_timing(&mut streams[i].stats, fill_started, first_fault);
                if let Some((pages, bytes)) = __filled {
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

// -- p116: per-stream serve threads ----------------------------------------------
//
// The threaded serve. The coordinator (the caller's thread) polls the two
// handshake listeners, the pending handshakes, and the established streams'
// conns (HUP/ERR only — the protocol has no inbound bytes) plus the
// workers' completion channel; each completed handshake spawns one
// StreamWorker that owns that stream's uffd and runs serve_fc_serial's
// inner drain verbatim. The structures here exist to carry the serial
// loop's guarantees across the two workers:
//
// - Per-uffd ownership: every ioctl for a uffd happens on that uffd's one
//   worker — fill_extent/fill_granule AND the wake_range pair — so the
//   Gate 12 EEXIST cross-wake discipline documented on wake_range is
//   untouched by the workers racing (the serial loop already interleaved
//   fills on both uffds; the threads only change which thread runs which
//   uffd's ioctls, never mixing them).
// - Exit signaling rides an Arc<AtomicBool> plus a bounded poll timeout
//   rather than an eventfd: the flag doubles as the bound/fatal broadcast
//   (the coordinator sets every worker's flag at once), and the timeout
//   bounds the shutdown latency at WORKER_POLL_MS without a second fd to
//   create, poll, and close on every path. An exiting stream is dead
//   anyway — the latency is irrelevant.
// - Fault accounting: the `--count`/max_faults bound counter is SHARED
//   (Arc<AtomicU64>), fetch_add(1) per dispatched fault; a worker that
//   observes the bound stops dispatching. Best-effort exactly like the
//   serial loop's drain (a queued burst can carry the total past the
//   bound there too) — no test may assert exact totals against the
//   threaded mode WITH a bound set; the exact-count tests pin
//   serve_fc_serial.
// - Termination: the serve ends when at least one stream was established
//   and every worker has reported (the serial "every established stream
//   is dead" rule). A dead conn ends only ITS stream: the coordinator
//   sees the conn HUP and sets that worker's flag; a uffd EOF/HUP is seen
//   by the worker itself. Either way the worker reports its final stats
//   (WorkerDone) and the coordinator merges them — the serial break's
//   Stream::end() chain, reaped over the channel.
// - Errors: a worker fatal (fault outside every region / past the
//   manifest, chunk-source failure — never fabricate) rides
//   WorkerDone.error; the FIRST error wins, the coordinator stops every
//   worker, and the serve returns Err. The threaded equivalent of the
//   serial loop's immediate Err: the other stream is stopped cleanly (its
//   uffd closes on the worker's exit, so a queued fault falls through to
//   the kernel's unregistered path instead of wedging) instead of being
//   left dead-on-arrival behind a dying process.
// - Logging: worker-side lines (EOF, ignored events) go to stderr as
//   `memsnap serve: ...` — the fc_prefault/prefetch workers' convention,
//   since the `log` closure is not Send. Coordinator-side events stay on
//   the closure: handshakes, per-stream end lines with the final stats,
//   and the final `done faults=...` line (harness log scraping).

/// AGENTVFS_FC_SERVE_THREADS=0 forces serve_fc_serial (the p114-and-before
/// single loop); unset or any other value runs the p116 per-stream worker
/// threads. Checked where the CLI's serve entry dispatches
/// (fc_serve_cmd's eager and deferred arms).
pub fn fc_serve_serial() -> bool {
    matches!(std::env::var("AGENTVFS_FC_SERVE_THREADS").as_deref(), Ok("0"))
}

/// Worker/coordinator poll timeout in ms. Neither side needs it for DATA —
/// the worker's uffd and the coordinator's sockets all interrupt poll — it
/// is the EXIT-SIGNAL and COMPLETION wake: a worker parked in poll
/// re-checks its stop flag at most this long after the coordinator sets
/// it, and the coordinator reaps the workers' channel (which has no fd)
/// on the same cadence.
const WORKER_POLL_MS: i32 = 100;

/// The worker's owning uffd handle: closed on drop, on EVERY path — the
/// serial Stream::drop discipline (a fatal error must not leak the
/// registration, or a fault already queued against it wedges forever).
struct OwnedUffd(RawFd);

impl Drop for OwnedUffd {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

#[derive(Clone, Copy)]
struct EchoMsg {
    slot: u64,
    pages: u64,
}

#[derive(Default)]
struct EchoChildStats {
    sent_pages: AtomicU64,
    filled_pages: AtomicU64,
    eexist_pages: AtomicU64,
    dropped_pages: AtomicU64,
    no_target_pages: AtomicU64,
    errors: AtomicU64,
}

struct EchoTarget {
    tx: SyncSender<EchoMsg>,
    eventfd: RawFd,
}

struct EchoRouter {
    targets: Mutex<Vec<Option<EchoTarget>>>,
    stats: Vec<EchoChildStats>,
}

impl EchoRouter {
    fn new(family: usize) -> Self {
        Self {
            targets: Mutex::new((0..family).map(|_| None).collect()),
            stats: (0..family).map(|_| EchoChildStats::default()).collect(),
        }
    }

    fn register(&self, child: usize, tx: SyncSender<EchoMsg>, eventfd: RawFd) {
        let mut targets = self.targets.lock().unwrap();
        targets[child] = Some(EchoTarget { tx, eventfd });
    }

    fn disable(&self, child: usize) {
        let mut targets = self.targets.lock().unwrap();
        targets[child] = None;
    }

    fn publish(&self, source: usize, slot: u64, pages: u64) {
        let mut any = false;
        let mut targets = self.targets.lock().unwrap();
        for (child, target_slot) in targets.iter_mut().enumerate() {
            if child == source {
                continue;
            }
            let Some(target) = target_slot else {
                continue;
            };
            any = true;
            match target.tx.try_send(EchoMsg { slot, pages }) {
                Ok(()) => {
                    self.stats[child].sent_pages.fetch_add(pages, Ordering::Relaxed);
                    let value = 1u64;
                    unsafe {
                        libc::write(
                            target.eventfd,
                            (&value as *const u64).cast::<libc::c_void>(),
                            8,
                        );
                    }
                }
                Err(TrySendError::Full(_)) => {
                    self.stats[child].dropped_pages.fetch_add(pages, Ordering::Relaxed);
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.stats[child].dropped_pages.fetch_add(pages, Ordering::Relaxed);
                    *target_slot = None;
                }
            }
        }
        if !any {
            self.stats[source].no_target_pages.fetch_add(pages, Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> Vec<EchoStats> {
        self.stats
            .iter()
            .enumerate()
            .map(|(child, stats)| EchoStats {
                child,
                sent_pages: stats.sent_pages.load(Ordering::Relaxed),
                filled_pages: stats.filled_pages.load(Ordering::Relaxed),
                eexist_pages: stats.eexist_pages.load(Ordering::Relaxed),
                dropped_pages: stats.dropped_pages.load(Ordering::Relaxed),
                no_target_pages: stats.no_target_pages.load(Ordering::Relaxed),
                errors: stats.errors.load(Ordering::Relaxed),
            })
            .collect()
    }
}

struct OwnedEventfd(RawFd);

impl Drop for OwnedEventfd {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

struct EchoEndpoint {
    router: Arc<EchoRouter>,
    child: usize,
    rx: Receiver<EchoMsg>,
    eventfd: OwnedEventfd,
    active: bool,
}

impl EchoEndpoint {
    fn new(router: &Arc<EchoRouter>, child: usize, queue: usize) -> std::io::Result<Self> {
        let (tx, rx) = sync_channel(queue.max(1));
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        router.register(child, tx, fd);
        Ok(Self {
            router: Arc::clone(router),
            child,
            rx,
            eventfd: OwnedEventfd(fd),
            active: true,
        })
    }

    fn take_signal(&self) {
        let mut value = 0u64;
        unsafe {
            libc::read(
                self.eventfd.0,
                (&mut value as *mut u64).cast::<libc::c_void>(),
                8,
            );
        }
    }
}

impl Drop for EchoEndpoint {
    fn drop(&mut self) {
        self.router.disable(self.child);
    }
}

fn echo_fill(
    uffd: RawFd,
    regions: &[RegionMapping],
    manifest: &Manifest,
    chunks: &SharedChunks,
    stats: &EchoChildStats,
    msg: EchoMsg,
) -> Result<()> {
    let offset = msg
        .slot
        .checked_mul(PAGE_SIZE)
        .ok_or_else(|| err("echo: slot offset overflows"))?;
    let bytes = msg
        .pages
        .checked_mul(PAGE_SIZE)
        .ok_or_else(|| err("echo: extent size overflows"))?;
    let region = regions
        .iter()
        .find(|region| {
            offset >= region.offset
                && offset.checked_add(bytes).is_some_and(|end| {
                    end <= region.offset + region.size
                })
        })
        .ok_or_else(|| err(format!("echo: slot {} outside every region", msg.slot)))?;
    let addr = region.base + (offset - region.offset);
    let fill = FillExtent::Copy {
        addr,
        slot: msg.slot,
        pages: msg.pages,
    };
    match fill_extent(uffd, &fill, manifest, chunks)? {
        Some((pages, _)) => {
            stats.filled_pages.fetch_add(pages, Ordering::Relaxed);
        }
        None => {
            stats.eexist_pages.fetch_add(msg.pages, Ordering::Relaxed);
        }
    }
    Ok(())
}

/// One worker's terminal report: the stream's final stats plus a fatal
/// error when the stream died of one. Exactly one report per worker, on
/// every path (run() also converts a panic into one — the coordinator must
/// never wait on a worker that can never report). `child` is the owning
/// family child (p119): the coordinator scopes a poison to it.
struct WorkerDone {
    id: usize,
    child: usize,
    role: &'static str,
    stats: StreamStats,
    error: Option<CasError>,
}

/// One established stream's serve worker (p116). Owns the uffd and drains
/// it exactly like serve_fc_serial's inner loop — resolve → touched
/// marking → fill_extent/fill_granule → LOCAL stats — with the shared
/// bound counter checked per dispatched fault and the coordinator's stop
/// flag checked between messages. Stats merge into the aggregate only at
/// the worker's WorkerDone (same numbers the serial Stream carried).
struct StreamWorker {
    id: usize,
    /// The owning family child (p119): rides every WorkerDone so the
    /// coordinator can scope a poison; 0 in the single-pair wrapper.
    child: usize,
    role: &'static str,
    uffd: OwnedUffd,
    regions: Vec<RegionMapping>,
    /// Read-only after load: Arc-shared with the coordinator and the
    /// prefault thread instead of cloned per worker.
    manifest: Arc<Manifest>,
    chunks: SharedChunks,
    touched: Option<Arc<Mutex<TouchedSet>>>,
    echo: Option<EchoEndpoint>,
    /// The fill-extent cap (FcServeOpts::readahead) for this stream's
    /// resolve_fault_extent.
    readahead: usize,
    /// The fault bound (max_faults) + its SHARED counter: fetch_add(1) per
    /// dispatched fault; a fetch_add returning >= the bound stops this
    /// worker (the coordinator polls the same counter to stop the rest).
    /// Best-effort past the bound by in-flight fills, as above.
    max_faults: Option<u64>,
    faults: Arc<AtomicU64>,
    /// The coordinator's exit signal for THIS stream (its conn HUP'd) or
    /// the global stop (another worker's fatal / the bound reached) — an
    /// Arc<AtomicBool> + bounded poll, per the section doc. Release stores
    /// pair with the worker's Acquire loads.
    stop: Arc<AtomicBool>,
    tx: Sender<WorkerDone>,
    started: Instant,
    timing: bool,
}

/// The coordinator's side of an established stream: the handshake conn
/// (liveness signal only — HUP ends the stream via the worker's flag),
/// that worker's stop flag, and the owning child (the id→child map is the
/// streams vec slot itself). The uffd is NOT here; the worker owns it.
struct LiveStream {
    child: usize,
    conn: UnixStream,
    stop: Arc<AtomicBool>,
}

impl StreamWorker {
    /// Spawn the worker thread. The uffd moves in (the worker owns the
    /// original fd; the prefault thread's dup, if any, is independent);
    /// a spawn failure drops the worker — closing the uffd — and is fatal
    /// to the serve.
    fn spawn(self) -> std::io::Result<()> {
        std::thread::Builder::new()
            .name(format!("fc-serve-{}", self.role))
            .spawn(move || self.run())?;
        Ok(())
    }

    /// Thread body: run the drain loop and report exactly once, even
    /// through a panic (unwinding drops the OwnedUffd first — the fd
    /// closes before the report is sent).
    fn run(mut self) {
        let id = self.id;
        let child = self.child;
        let role = self.role;
        let tx = self.tx.clone();
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || self.serve()))
            .unwrap_or_else(|p| WorkerDone {
                id,
                child,
                role,
                stats: StreamStats::default(),
                error: Some(err(format!("uffd worker panicked: {p:?}"))),
            });
        let _ = tx.send(done);
    }

    fn done(&self, mut stats: StreamStats, error: Option<CasError>) -> WorkerDone {
        if self.timing {
            stats.done_us = self.started.elapsed().as_micros() as u64;
            if let Some((hits, misses)) = self.chunks.page_cache_stats() {
                stats.cache_hits = hits;
                stats.cache_misses = misses;
            }
        }
        WorkerDone {
            id: self.id,
            child: self.child,
            role: self.role,
            stats,
            error,
        }
    }

    fn drain_echo(&mut self) {
        let Some(endpoint) = &mut self.echo else {
            return;
        };
        if !endpoint.active {
            return;
        }
        for _ in 0..4 {
            let msg = match endpoint.rx.try_recv() {
                Ok(msg) => msg,
                Err(_) => break,
            };
            if let Err(e) = echo_fill(
                self.uffd.0,
                &self.regions,
                &self.manifest,
                &self.chunks,
                &endpoint.router.stats[endpoint.child],
                msg,
            ) {
                endpoint.router.stats[endpoint.child]
                    .errors
                    .fetch_add(1, Ordering::Relaxed);
                eprintln!("memsnap serve: sibling echo stopped for child {}: {e}", endpoint.child + 1);
                endpoint.active = false;
                endpoint.router.disable(endpoint.child);
                break;
            }
        }
    }

    /// The drain loop — serve_fc_serial's inner loop, verbatim, with the
    /// stop flag checked between polls and the shared bound counter
    /// checked per dispatched fault. Errors are fatal to the whole serve
    /// (they ride WorkerDone.error; the coordinator stops the rest).
    fn serve(&mut self) -> WorkerDone {
        let mut stats = StreamStats {
            role: self.role,
            child: self.child,
            handshake_us: if self.timing {
                self.started.elapsed().as_micros() as u64
            } else {
                0
            },
            ..Default::default()
        };
        loop {
            // A stopped worker dispatches nothing further: its stream was
            // ended (conn HUP, another worker's fatal, the fault bound).
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            let echo_fd = self
                .echo
                .as_ref()
                .map_or(-1, |endpoint| if endpoint.active { endpoint.eventfd.0 } else { -1 });
            let mut pfd = libc::pollfd {
                fd: self.uffd.0,
                events: libc::POLLIN,
                revents: 0,
            };
            let mut fds = [
                pfd,
                libc::pollfd {
                    fd: echo_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, WORKER_POLL_MS) };
            pfd = fds[0];
            let echo_revents = fds[1].revents;
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return self.done(stats, Some(CasError::Io(e)));
            }
            if n == 0 {
                continue; // timeout: re-check the stop flag
            }
            if pfd.revents & libc::POLLIN == 0 {
                if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    break; // the uffd is done (the serial loop's conn_dead arm)
                }
                if echo_revents & libc::POLLIN != 0 {
                    if let Some(endpoint) = &self.echo {
                        endpoint.take_signal();
                    }
                }
                self.drain_echo();
                continue;
            }
            // Drain this uffd: one 32-byte uffd_msg per read until
            // WouldBlock. A short/zero read means the fd is done
            // (spurious on a uffd; treated as end-of-stream, not fatal).
            loop {
                let mut msg = [0u8; UFFD_MSG_LEN];
                let n = unsafe {
                    libc::read(
                        self.uffd.0,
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
                    return self.done(stats, Some(CasError::Io(e)));
                }
                if n == 0 {
                    eprintln!("memsnap serve: uffd read returned EOF; ending the stream");
                    return self.done(stats, None);
                }
                if n as usize != UFFD_MSG_LEN {
                    return self.done(stats, Some(err(format!("uffd short read: {n} bytes"))));
                }
                if msg[0] != UFFD_EVENT_PAGEFAULT {
                    eprintln!("memsnap serve: uffd event {:#x} (ignored)", msg[0]);
                    continue;
                }
                let addr = u64::from_ne_bytes(msg[16..24].try_into().expect("8 bytes"));
                let first_fault = (self.timing && stats.first_fault_us.is_none()).then(|| {
                    stats.first_fault_us = Some(self.started.elapsed().as_micros() as u64);
                    Instant::now()
                });
                // Hugetlbfs streams fill whole granules (the handshake's
                // page_size, carried on the region); the 4 KiB extent path
                // below is unchanged for anon/shmem guest RAM.
                let granule = self
                    .regions
                    .iter()
                    .find(|r| addr >= r.base && addr < r.base + r.size)
                    .map(|r| r.granule)
                    .unwrap_or(PAGE_SIZE);
                if granule > PAGE_SIZE {
                    let fill = match resolve_fault_granule(&self.regions, &self.manifest, addr) {
                        Ok(f) => f,
                        Err(e) => return self.done(stats, Some(e)),
                    };
                    // p116 fault accounting: the SHARED bound counter (the
                    // serial loop's total_faults). prev >= max means the
                    // bound was already reached — stop dispatching; the
                    // coordinator sees the same counter and ends the serve.
                    if let Some(max) = self.max_faults {
                        if self.faults.fetch_add(1, Ordering::Relaxed) >= max {
                            return self.done(stats, None);
                        }
                    }
                    stats.faults += 1;
                    crate::census::mm_fault();
                    // Every slot of the granule is populated now — mark
                    // them all (zero-hash slots included; fc_prefault
                    // filters those back out).
                    if let Some(t) = &self.touched {
                        let mut t = t.lock().unwrap();
                        for s in fill.slot..fill.slot + fill.pages {
                            t.mark_linear(s);
                        }
                    }
                    let fill_started = self.timing.then(Instant::now);
                    let __fill_t = crate::census::mm_timer();
                    let __filled = fill_granule(self.uffd.0, &fill, &self.manifest, &self.chunks);
                    let __filled = match __filled {
                        Ok(f) => f,
                        Err(e) => return self.done(stats, Some(e)),
                    };
                    __fill_t.done(
                        __filled.map(|(p, _)| p).unwrap_or(0),
                        __filled.map(|(_, b)| b).unwrap_or(0),
                    );
                    record_fill_timing(&mut stats, fill_started, first_fault);
                    if let Some((pages, bytes)) = __filled {
                        if let (Some(endpoint), Some((slot, echo_pages))) =
                            (&self.echo, granule_echo_span(&self.manifest, &fill))
                        {
                            endpoint.router.publish(self.child, slot, echo_pages);
                        }
                        stats.pages_served += pages;
                        stats.bytes_served += bytes;
                        stats.extents_served += 1;
                    }
                    continue;
                }
                let fill = match resolve_fault_extent(
                    &self.regions,
                    &self.manifest,
                    addr,
                    self.readahead,
                ) {
                    Ok(f) => f,
                    Err(e) => return self.done(stats, Some(e)),
                };
                if let Some(max) = self.max_faults {
                    if self.faults.fetch_add(1, Ordering::Relaxed) >= max {
                        return self.done(stats, None);
                    }
                }
                stats.faults += 1;
                crate::census::mm_fault();
                // Touched bits land at resolution, before the copy attempt
                // (an EEXIST skip still counts), for every slot of the
                // extent — a partial copy's tail pages are populated too,
                // their faults never fire, so this is their only record.
                if let (Some(t), FillExtent::Copy { slot, pages, .. }) = (&self.touched, &fill) {
                    let mut t = t.lock().unwrap();
                    for s in *slot..*slot + *pages {
                        t.mark_linear(s);
                    }
                }
                let fill_started = self.timing.then(Instant::now);
                let __fill_t = crate::census::mm_timer();
                let __filled = fill_extent(self.uffd.0, &fill, &self.manifest, &self.chunks);
                let __filled = match __filled {
                    Ok(f) => f,
                    Err(e) => return self.done(stats, Some(e)),
                };
                __fill_t.done(
                    __filled.map(|(p, _)| p).unwrap_or(0),
                    __filled.map(|(_, b)| b).unwrap_or(0),
                );
                record_fill_timing(&mut stats, fill_started, first_fault);
                if let Some((pages, bytes)) = __filled {
                    if let (Some(endpoint), FillExtent::Copy { slot, pages: echo_pages, .. }) =
                        (&self.echo, &fill)
                    {
                        endpoint.router.publish(self.child, *slot, *echo_pages);
                    }
                    stats.pages_served += pages;
                    stats.bytes_served += bytes;
                    stats.extents_served += 1;
                }
            }
            if echo_revents & libc::POLLIN != 0 {
                if let Some(endpoint) = &self.echo {
                    endpoint.take_signal();
                }
            }
            self.drain_echo();
        }
        self.done(stats, None)
    }
}

/// The THREADED serve loop on already-bound listeners (bind_fc_listeners —
/// they must be nonblocking; the accept arm tolerates WouldBlock either
/// way). Since p119 this is the single-pair WRAPPER over the family
/// coordinator below — one child, its two listeners — so the threaded
/// default runs exactly the code the family serve runs at N=1 (the
/// dual-mode tests pin the parity); the p116 semantics it preserves are
/// the family section's N=1 row.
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
    serve_fc_family(
        manifest,
        vec![(0, ROLE_FIRECRACKER, front_listener), (0, ROLE_BACKEND, back_listener)],
        chunks,
        max_faults,
        opts,
        log,
    )
}

// -- p119: the fork-family coordinator -------------------------------------------
//
// One serve process, N children, 2N listeners. The p116 section's
// guarantees carry across verbatim — per-uffd worker ownership (the Gate
// 12 EEXIST cross-wake never mixes uffds), the shared fetch_add fault
// bound, the OwnedUffd close on every exit path, the Arc+bounded-poll exit
// signaling — so this section only documents what a family CHANGES:
//
// - Failure scoping: a worker's WorkerDone.error poisons ONLY its child.
//   The child's first error is recorded; that child's other live streams
//   get their stop flag (an in-flight fill finishes, nothing new is
//   dispatched — same mechanics as p116's global stop, narrower scope); a
//   handshake completing for an already-poisoned child spawns its worker
//   with the stop flag PRE-SET, so it exits immediately with zeroed stats
//   and reports no error — the reaping needs no special case. Siblings of
//   other children keep serving: the poison means THIS child's snapshot
//   cannot be served, not that the shared chunk source is bad (a chunk-
//   source error would in fact poison every child as each hits it — the
//   all-poisoned short-circuit below).
// - Termination: N = max child idx + 1. N>1 exits when every child has
//   BOTH roles established (the pair_seen mask — a duplicate connect on
//   one listener never counts as the sibling stream that never came) and
//   every worker reported (live == 0, pendings empty), or when EVERY
//   child is poisoned (a SINGLE child's poison never short-circuits the
//   wait — a healthy sibling may still be about to connect), or on the
//   global bound / coordinator fatal. N==1 keeps the p116 rule
//   exactly (established > 0 && live == 0 && pendings empty, plus the
//   failing short-circuit) — the wrapper above pins the parity. A child
//   that never connects parks the serve until its owner kills the
//   process: the family rule is the single-pair nobody-connected shape
//   scaled by N (one missing child's streams are someone's restore that
//   has not happened yet — exiting early would strand it).
// - Exit: any recorded error (or a coordinator fatal) returns Err — the
//   FIRST error in arrival order — only after every stream has been
//   reaped (their `stream ended` stats merge and log first, as in p116).
// - Locality: the family shares ONE manifest and ONE SharedChunks (the
//   p114 RwLock'd store already takes concurrent readers): N processes
//   re-decoding the same suffix collapse into one. The touched set stays
//   shared (union across children — same manifest, OR semantics) and the
//   prefault is per-child (each child's firecracker handshake fires THAT
//   child's prefault thread on a dup of that stream's uffd).
// - Logging: family mode (N>1) prefixes the per-stream end lines and
//   handshake lines with `c{child} ` (1-based, the pair order) so a
//   shared serve log stays attributable; N=1 logs p116's lines exactly.
//   The final `done faults=...` line is unchanged either way.
//
// The poll targets here are family-local (FamilyPending/FamilyTarget)
// rather than a generalization of Pending/PollTarget: the serial loop
// constructs those and must stay bit-identical.

/// One accepted family connection that has not handshaked yet: the child
/// rides with it (its listener pair's position).
struct FamilyPending {
    child: usize,
    role: &'static str,
    conn: UnixStream,
}

enum FamilyTarget {
    /// Index into the listeners vec — (child, role) live there.
    Listener(usize),
    Pending(usize),
    StreamConn(usize),
}

/// Per-child established-pair bits (the N>1 exit's `enough`): which roles
/// have handshaked at least once.
const PAIR_FIRECRACKER: u8 = 0b01;
const PAIR_BACKEND: u8 = 0b10;
const PAIR_BOTH: u8 = PAIR_FIRECRACKER | PAIR_BACKEND;

/// p119: the FAMILY serve on already-bound listeners. `listeners` is the
/// family's handshake sockets as (child, role, listener) — child i
/// contributes one firecracker + one backend listener (children indexed
/// 0..N internally, N = max child + 1; single-pair callers pass one child
/// 0 pair, the serve_fc_listeners wrapper's exact shape). One manifest,
/// one SharedChunks, one bound counter for the whole family; opts' touched
/// set is shared and opts.prefault fires per child on its own firecracker
/// handshake. See the section doc for the failure scoping and the
/// termination rule.
#[allow(clippy::too_many_arguments)]
pub fn serve_fc_family(
    manifest: &Manifest,
    listeners: Vec<(usize, &'static str, UnixListener)>,
    chunks: SharedChunks,
    max_faults: Option<u64>,
    opts: &FcServeOpts,
    log: &mut dyn FnMut(&str),
) -> Result<FcServeStats> {
    crate::census::init("mm");
    let serve_started = Instant::now();
    let timing = timing_enabled();
    let family = listeners.iter().map(|(c, _, _)| *c).max().unwrap_or(0) + 1;
    // 1-based `c{i} ` prefix in family mode; the single-pair wrapper
    // (family == 1) logs the p116 lines verbatim.
    let tag = |c: usize| if family > 1 { format!("c{} ", c + 1) } else { String::new() };
    let manifest = Arc::new(manifest.clone());
    let faults = Arc::new(AtomicU64::new(0));
    let echo_router = (opts.echo && family > 1).then(|| Arc::new(EchoRouter::new(family)));
    let (tx, rx) = channel::<WorkerDone>();
    let mut pendings: Vec<FamilyPending> = Vec::new();
    // One slot per established stream, keyed by worker id (None once its
    // WorkerDone arrived — ids index the vec, so removals can't shift).
    let mut streams: Vec<Option<LiveStream>> = Vec::new();
    let mut done_stats: Vec<StreamStats> = Vec::new();
    let mut established = 0usize;
    // Per-child first error (the poison) and the child of the globally
    // first error to arrive — the error itself is kept in child_error (a
    // child's recorded error IS its first-arrived one, and the globally
    // first arrival recorded it before anything else could).
    let mut child_error: Vec<Option<CasError>> = (0..family).map(|_| None).collect();
    let mut first_error_child: Option<usize> = None;
    // Per-child established-pair mask (the N>1 exit's `enough`): a bit per
    // role — a duplicate connect on one listener must not count as the
    // sibling stream that never came.
    let mut pair_seen = vec![0u8; family];
    let mut coordinator_error: Option<CasError> = None;
    let mut bound_hit = false;
    let mut prefault_spawned = vec![false; family];

    loop {
        // Reap worker completions first: their final stats merge here (the
        // serial break's Stream::end() chain), the slot frees, and an
        // error poisons ITS child only.
        while let Ok(done) = rx.try_recv() {
            let WorkerDone {
                id,
                child,
                role,
                stats,
                error,
            } = done;
            streams[id] = None; // the conn's liveness job is over
            if timing {
                log(&served_timing(&stats));
            }
            log(&format!(
                "{}{} stream ended (faults={} pages={} bytes={})",
                tag(child),
                role,
                stats.faults,
                stats.pages_served,
                stats.bytes_served
            ));
            done_stats.push(stats);
            if let Some(e) = error {
                // p119 failure scoping: this child's first error poisons
                // it (its other live streams stop below); a same-child
                // duplicate or a second error after the first keeps the
                // recorded first. Siblings of other children are untouched.
                if child_error[child].is_none() {
                    child_error[child] = Some(e);
                }
                if first_error_child.is_none() {
                    first_error_child = Some(child);
                }
            }
        }

        // The shared bound check — the serial loop's total_faults test,
        // against the counter the workers fetch_add.
        if !bound_hit {
            if let Some(max) = max_faults {
                if faults.load(Ordering::Relaxed) >= max {
                    bound_hit = true;
                }
            }
        }
        // Stops: the bound and a coordinator error remain GLOBAL (every
        // live worker); a poison stops only the poisoned child's own live
        // streams — the other children keep serving. A late handshake for
        // a poisoned child pre-sets its stop at spawn (below), so both
        // orders of handshake-vs-poison are covered.
        let global_stop = bound_hit || coordinator_error.is_some();
        if global_stop || child_error.iter().any(|e| e.is_some()) {
            for s in streams.iter().flatten() {
                if global_stop || child_error[s.child].is_some() {
                    s.stop.store(true, Ordering::Release);
                }
            }
        }

        // Exit: N==1 keeps the p116 rule exactly (established > 0, every
        // stream ended, no pendings; the failing short-circuit kills the
        // pendings unprocessed, like the serial break they'd outlive —
        // at N==1 the one child's error IS all_poisoned, so p116's
        // error-in-failing rule is preserved exactly). N>1 needs every
        // child's BOTH roles established (the pair_seen mask — a raw
        // stream count would let a duplicate connect mask a sibling
        // stream that never came) — one child's teardown must not end the
        // family that other children still expect to connect to (the
        // late-second-child case), and a child that never connects parks
        // the serve until its owner kills it. A SINGLE child's poison
        // never short-circuits the wait (a healthy sibling may still be
        // about to connect); only ALL-children-poisoned does — every
        // child's snapshot is unservable, nothing left to wait for.
        let live = streams.iter().flatten().count();
        let failing = bound_hit || coordinator_error.is_some();
        let all_poisoned = child_error.iter().all(|e| e.is_some());
        let enough = if family > 1 { pair_seen.iter().all(|b| *b == PAIR_BOTH) } else { established > 0 };
        if live == 0 && (failing || all_poisoned || (pendings.is_empty() && enough)) {
            break;
        }

        // (rebuild the poll set every pass: it is ≤ a handful of fds; the
        // timeout is the completion/exit-signal wake — see WORKER_POLL_MS)
        let mut fds: Vec<libc::pollfd> = Vec::new();
        let mut targets: Vec<FamilyTarget> = Vec::new();
        for (i, (_, _, listener)) in listeners.iter().enumerate() {
            fds.push(libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            targets.push(FamilyTarget::Listener(i));
        }
        for (i, p) in pendings.iter().enumerate() {
            fds.push(libc::pollfd {
                fd: p.conn.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            targets.push(FamilyTarget::Pending(i));
        }
        for (i, s) in streams.iter().enumerate() {
            if let Some(s) = s {
                fds.push(libc::pollfd {
                    fd: s.conn.as_raw_fd(),
                    events: 0, // HUP/ERR only: the protocol has no inbound bytes
                    revents: 0,
                });
                targets.push(FamilyTarget::StreamConn(i));
            }
        }

        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, WORKER_POLL_MS) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            // The serial loop returns Err on the spot; the coordinator
            // first stops + reaps its workers (their uffds close on exit —
            // the serial Err path's Stream::drop) via the loop top.
            coordinator_error = Some(CasError::Io(e));
            continue;
        }

        // Collect first, mutate after (indices into pendings/streams).
        let mut accepts = Vec::new();
        let mut pending_ready = Vec::new();
        let mut conn_dead = Vec::new();
        for (pfd, target) in fds.iter().zip(targets.iter()) {
            if pfd.revents == 0 {
                continue;
            }
            match target {
                FamilyTarget::Listener(i) => accepts.push(*i),
                FamilyTarget::Pending(i) => {
                    if pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                        pending_ready.push(*i);
                    }
                }
                FamilyTarget::StreamConn(i) => {
                    if pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)
                        != 0
                    {
                        conn_dead.push(*i);
                    }
                }
            }
        }

        for li in accepts {
            let (child, role, listener) = (&listeners[li].0, &listeners[li].1, &listeners[li].2);
            match listener.accept() {
                Ok((conn, _)) => match set_nonblocking(&conn) {
                    Ok(()) => pendings.push(FamilyPending {
                        child: *child,
                        role,
                        conn,
                    }),
                    Err(e) => coordinator_error = Some(e),
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => coordinator_error = Some(CasError::Io(e)),
            }
        }

        // Handshakes, highest index first so removals stay valid.
        pending_ready.sort_unstable();
        pending_ready.dedup();
        for i in pending_ready.into_iter().rev() {
            let pending = pendings.remove(i);
            let (child, role) = (pending.child, pending.role);
            match recv_handshake(&pending.conn) {
                Ok((regions, uffd)) => {
                    log(&format!(
                        "{}{} handshake: {} region(s), uffd fd {}",
                        tag(child),
                        role,
                        regions.len(),
                        uffd
                    ));
                    // Phase 11 prefault, per child (p119): child c's
                    // firecracker handshake is c's ready signal — the
                    // hinted slots push through a dup of THAT stream's uffd
                    // (the dup moves to the prefault thread and is its own
                    // to close; the worker spawned below owns the ORIGINAL
                    // fd). Firecracker-side only (its VMAs are the guest
                    // vCPUs' view).
                    if role == ROLE_FIRECRACKER && !prefault_spawned[child] {
                        if let Some(hinted) = &opts.prefault {
                            let dup = unsafe { libc::dup(uffd) };
                            if dup < 0 {
                                log(&format!(
                                    "prefault: dup uffd: {}",
                                    std::io::Error::last_os_error()
                                ));
                            } else {
                                let pf_regions = regions.clone();
                                let pf_manifest = Arc::clone(&manifest);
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
                                prefault_spawned[child] = true;
                            }
                        }
                    }
                    let id = streams.len();
                    // An already-poisoned child's late handshake spawns
                    // with the stop flag pre-set: the worker exits at its
                    // first loop-top check — zeroed stats, no new error,
                    // the uffd closed by its OwnedUffd on the way out (a
                    // leaked registration would wedge the faulting thread
                    // forever). The reaping stays special-case-free.
                    let stop = Arc::new(AtomicBool::new(child_error[child].is_some()));
                    streams.push(Some(LiveStream {
                        child,
                        conn: pending.conn,
                        stop: Arc::clone(&stop),
                    }));
                    established += 1;
                    pair_seen[child] |=
                        if role == ROLE_FIRECRACKER { PAIR_FIRECRACKER } else { PAIR_BACKEND };
                    let echo = match &echo_router {
                        Some(router) if role == ROLE_FIRECRACKER && !stop.load(Ordering::Acquire) => {
                            match EchoEndpoint::new(router, child, opts.echo_queue) {
                                Ok(endpoint) => {
                                    log(&format!("{}echo registered", tag(child)));
                                    Some(endpoint)
                                }
                                Err(e) => {
                                    log(&format!("{}echo init failed: {e}; continuing without echo", tag(child)));
                                    None
                                }
                            }
                        }
                        _ => None,
                    };
                    let worker = StreamWorker {
                        id,
                        child,
                        role,
                        uffd: OwnedUffd(uffd),
                        regions,
                        manifest: Arc::clone(&manifest),
                        chunks: Arc::clone(&chunks),
                        touched: opts.touched.clone(),
                        echo,
                        readahead: opts.readahead,
                        max_faults,
                        faults: Arc::clone(&faults),
                        stop,
                        tx: tx.clone(),
                        started: serve_started,
                        timing,
                    };
                    if let Err(e) = worker.spawn() {
                        // The worker (and its uffd) dropped with the spawn
                        // failure: the registration is gone, the stream is
                        // dead — a fatal like any other worker error.
                        streams[id] = None;
                        log(&format!("{}{} worker spawn failed: {e}", tag(child), role));
                        coordinator_error = Some(CasError::Io(e));
                    }
                }
                Err(CasError::Io(e)) => {
                    // Any transport failure here is a dead peer (EOF,
                    // reset): its stream ends, the serve carries on. A
                    // malformed handshake (bad JSON, no fd) is a protocol
                    // violation between our own components and stays fatal.
                    log(&format!(
                        "{}{} peer went away before its handshake ({e}; ignored)",
                        tag(child),
                        role
                    ));
                }
                Err(e) => {
                    coordinator_error = Some(e);
                }
            }
        }

        // A dead conn ends only ITS stream: wake that worker; the uffd,
        // the drain, and the final stats are the worker's to finish.
        for i in conn_dead {
            if let Some(s) = &streams[i] {
                s.stop.store(true, Ordering::Release);
            }
        }
    }

    // A worker or coordinator fatal wins over the stats — the serial Err
    // path returns none either. The first error in ARRIVAL order: the
    // first child whose WorkerDone.error landed; the error itself is that
    // child's recorded first (set in the same reap). Every stream has been
    // reaped by now (their end lines merged and logged at the loop top).
    if let Some(c) = first_error_child {
        if let Some(e) = child_error[c].take() {
            return Err(e);
        }
    }
    if let Some(e) = coordinator_error {
        return Err(e);
    }
    let mut stats = FcServeStats::default();
    for s in done_stats {
        stats.faults += s.faults;
        stats.pages_served += s.pages_served;
        stats.bytes_served += s.bytes_served;
        stats.extents_served += s.extents_served;
        stats.streams.push(s);
    }
    if let Some(router) = echo_router {
        stats.echo = router.snapshot();
    }
    log(&format!(
        "done faults={} pages={} bytes={}",
        stats.faults, stats.pages_served, stats.bytes_served
    ));
    Ok(stats)
}

/// p119: bind every (front, back) handshake-listener pair, then serve the
/// family — the CLI's eager family arm. bind_fc_listeners' startup
/// semantics, generalized: every stale path goes first, then every bind —
/// ALL 2N sockets exist before the coordinator starts (bind-before-serve:
/// any child's restore-driven handshake may land the moment its socket
/// exists, and must queue in the kernel backlog, never be refused). Pair
/// order is the child index (0-based internally, 1-based in the logs and
/// the CLI's SERVED_CHILD lines).
#[allow(clippy::too_many_arguments)]
pub fn serve_fc_family_socks(
    manifest: &Manifest,
    pairs: &[(PathBuf, PathBuf)],
    chunks: SharedChunks,
    max_faults: Option<u64>,
    opts: &FcServeOpts,
    log: &mut dyn FnMut(&str),
) -> Result<FcServeStats> {
    for (front, back) in pairs {
        for path in [front, back] {
            if path.exists() {
                std::fs::remove_file(path).map_err(CasError::Io)?;
            }
        }
    }
    let mut listeners = Vec::with_capacity(pairs.len() * 2);
    for (i, (front, back)) in pairs.iter().enumerate() {
        let front_listener = UnixListener::bind(front).map_err(CasError::Io)?;
        let back_listener = UnixListener::bind(back).map_err(CasError::Io)?;
        front_listener.set_nonblocking(true).map_err(CasError::Io)?;
        back_listener.set_nonblocking(true).map_err(CasError::Io)?;
        listeners.push((i, ROLE_FIRECRACKER, front_listener));
        listeners.push((i, ROLE_BACKEND, back_listener));
    }
    serve_fc_family(manifest, listeners, chunks, max_faults, opts, log)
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

    // -- hugetlbfs whole-granule fills (kernel-backed) ----------------------
    //
    // The 2 MiB twin of the TwoUffd topology: one hugetlbfs memfd (one
    // 2 MiB granule), two MAP_SHARED mappers, one uffd each. Pins the
    // hugetlbfs uffd semantics the granule path is built on (all observed
    // on the 7.0 gate host): fills are whole-granule COPYs only, the
    // fault event address is the granule base, COPY does NOT wake the
    // parked faulting thread (fill_granule's explicit wake_range does),
    // and the cross-uffd duplicate reports EEXIST. Skips (passes with a
    // note) when no hugepages are reserved on the host — the same
    // convention as the /dev/userfaultfd-less skips.
    const GRANULE: u64 = 2 * 1024 * 1024;
    const SLOTS_PER_GRANULE: u64 = GRANULE / PAGE_SIZE; // 512

    struct HugeTwoUffd {
        memfd: RawFd,
        vma_a: u64,
        vma_b: u64,
        uffd_a: RawFd,
        uffd_b: RawFd,
    }

    impl HugeTwoUffd {
        fn new() -> Option<Self> {
            let memfd = unsafe {
                libc::syscall(
                    libc::SYS_memfd_create,
                    c"hflk".as_ptr(),
                    (libc::MFD_HUGETLB | libc::MFD_HUGE_2MB) as libc::c_uint,
                ) as i32
            };
            if memfd < 0 {
                eprintln!(
                    "skip: hugetlbfs memfd_create: {}",
                    std::io::Error::last_os_error()
                );
                return None;
            }
            let r = unsafe { libc::ftruncate(memfd, GRANULE as i64) };
            if r != 0 {
                eprintln!(
                    "skip: hugetlbfs ftruncate (no hugepages reserved?): {}",
                    std::io::Error::last_os_error()
                );
                unsafe { libc::close(memfd) };
                return None;
            }
            let map = || unsafe {
                let p = libc::mmap(
                    std::ptr::null_mut(),
                    GRANULE as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    memfd,
                    0,
                );
                if p == libc::MAP_FAILED {
                    // The reservation happens at mmap: with the pool drained
                    // (nr_hugepages=0) memfd_create/ftruncate still succeed.
                    eprintln!(
                        "skip: hugetlbfs mmap (no hugepages reserved?): {}",
                        std::io::Error::last_os_error()
                    );
                    return None;
                }
                Some(p as u64)
            };
            let (Some(vma_a), Some(vma_b)) = (map(), map()) else {
                unsafe { libc::close(memfd) };
                return None;
            };
            // TwoUffd::register, minus the ZEROPAGE assert: hugetlbfs
            // ranges offer COPY only.
            let register = |vma: u64| {
                let devfd = unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
                assert!(devfd >= 0, "open(/dev/userfaultfd): {}", std::io::Error::last_os_error());
                let uffd = unsafe { libc::ioctl(devfd, USERFAULTFD_IOC_NEW, libc::O_CLOEXEC) };
                unsafe { libc::close(devfd) };
                assert!(uffd >= 0, "USERFAULTFD_IOC_NEW: {}", std::io::Error::last_os_error());
                let mut api = UffdioApi { api: 0xAA, features: 0, ioctls: 0 };
                let r = unsafe { libc::ioctl(uffd, UFFDIO_API, &mut api) };
                assert_eq!(r, 0, "UFFDIO_API: {}", std::io::Error::last_os_error());
                let mut reg = UffdioRegister {
                    range_start: vma,
                    range_len: GRANULE,
                    mode: UFFDIO_MODE_MISSING,
                    ioctls: 0,
                };
                let r = unsafe { libc::ioctl(uffd, UFFDIO_REGISTER, &mut reg) };
                assert_eq!(r, 0, "UFFDIO_REGISTER: {}", std::io::Error::last_os_error());
                assert_ne!(reg.ioctls & 0b1000, 0, "COPY unavailable on a hugetlbfs range");
                uffd
            };
            let (uffd_a, uffd_b) = (register(vma_a), register(vma_b));
            Some(HugeTwoUffd { memfd, vma_a, vma_b, uffd_a, uffd_b })
        }
    }

    impl Drop for HugeTwoUffd {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.vma_a as *mut libc::c_void, GRANULE as usize);
                libc::munmap(self.vma_b as *mut libc::c_void, GRANULE as usize);
                libc::close(self.uffd_a);
                libc::close(self.uffd_b);
                libc::close(self.memfd);
            }
        }
    }

    /// One 2 MiB granule of manifest: slots 0 and 255 copy-class (0x5A via
    /// OnePageChunks), the rest zero — the fill must assemble zeros around
    /// the chunks into one whole-granule COPY.
    fn granule_manifest() -> Manifest {
        let mut page_hashes = vec![zero_chunk_hash(); SLOTS_PER_GRANULE as usize];
        page_hashes[0] = Hash([7u8; 32]);
        page_hashes[255] = Hash([9u8; 32]);
        Manifest {
            version: MANIFEST_VERSION_FC,
            prefix: Vec::new(),
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            blocks: vec![BlockManifest {
                name: b"ram0".to_vec(),
                used_length: GRANULE,
                page_hashes,
            }],
            tail_hash: zero_chunk_hash(),
            branch: "main".into(),
            fs_root: zero_chunk_hash(),
        }
    }

    #[test]
    fn fill_granule_serves_and_wakes_the_waiter() {
        let Some(t) = HugeTwoUffd::new() else { return };
        let rx = fault_reader(t.vma_b, 255 * PAGE_SIZE); // a copy-class slot
        let addr = read_event_addr(t.uffd_b);
        assert_eq!(addr, t.vma_b, "hugetlbfs faults report the granule base");
        let m = granule_manifest();
        let chunks = shared_chunks(OnePageChunks);
        let fill = GranuleFill { addr: t.vma_b, slot: 0, pages: SLOTS_PER_GRANULE };
        let done = fill_granule(t.uffd_b, &fill, &m, &chunks).expect("fill_granule");
        assert_eq!(done, Some((SLOTS_PER_GRANULE, GRANULE)));
        let got = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("COPY alone did not wake the hugetlbfs waiter (wake_range missing?)");
        assert_eq!(got, 0x5A, "the copy-class slot got its chunk content");
        // a zero slot of the same granule was populated by the same COPY
        let z = unsafe { ((t.vma_b + 100 * PAGE_SIZE) as *const u8).read_volatile() };
        assert_eq!(z, 0, "zero slots ride the granule COPY as zeros");
    }

    #[test]
    fn fill_granule_eexist_skip_wakes_the_cross_uffd_waiter() {
        let Some(t) = HugeTwoUffd::new() else { return };
        let rx = fault_reader(t.vma_b, 0); // slot 0: copy-class
        let addr = read_event_addr(t.uffd_b);
        assert_eq!(addr, t.vma_b);
        let m = granule_manifest();
        let chunks = shared_chunks(OnePageChunks);
        // The other mapper's path populates the granule first.
        let fill_a = GranuleFill { addr: t.vma_a, slot: 0, pages: SLOTS_PER_GRANULE };
        fill_granule(t.uffd_a, &fill_a, &m, &chunks).expect("fill_granule A");
        let fill_b = GranuleFill { addr: t.vma_b, slot: 0, pages: SLOTS_PER_GRANULE };
        let done = fill_granule(t.uffd_b, &fill_b, &m, &chunks).expect("fill_granule B");
        assert_eq!(done, None, "EEXIST: the granule reached the shared cache via the other uffd");
        let got = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("EEXIST skip left the hugetlbfs waiter parked");
        assert_eq!(got, 0x5A, "the re-woken thread maps the shared-cache granule");
    }

    #[test]
    fn fc_prefault_fills_whole_granules_on_hugetlbfs() {
        let Some(t) = HugeTwoUffd::new() else { return };
        // Hint slots 0 and 255 (both copy-class): the granule they share
        // lands whole — no fault events involved.
        let mut bitmap = vec![0u8; (SLOTS_PER_GRANULE / 8) as usize];
        bitmap[0] |= 1;
        bitmap[255 / 8] |= 1 << (255 % 8);
        let m = granule_manifest();
        let chunks = shared_chunks(OnePageChunks);
        let regions = vec![RegionMapping {
            base: t.vma_a,
            size: GRANULE,
            offset: 0,
            granule: GRANULE,
        }];
        let dup = unsafe { libc::dup(t.uffd_a) };
        assert!(dup >= 0, "dup: {}", std::io::Error::last_os_error());
        let mut log = |line: &str| eprintln!("prefault-test: {line}");
        fc_prefault(dup, &regions, &m, &[(0, bitmap)], &chunks, &mut log);
        let at = |off: u64| unsafe { ((t.vma_a + off) as *const u8).read_volatile() };
        assert_eq!(at(0), 0x5A, "hinted copy-class slot 0 landed");
        assert_eq!(at(255 * PAGE_SIZE), 0x5A, "hinted copy-class slot 255 landed");
        assert_eq!(at(100 * PAGE_SIZE), 0, "a zero slot rode the granule as zeros");
        // (Population is proven by the reads returning at all: on the
        // MISSING-registered VMA an unpopulated granule would park this
        // thread — nobody is serving. A poll-readiness assert was tried
        // and dropped: hugetlbfs uffds can report spurious readiness
        // (POLLERR) after the prefault COPY closes its dup fd.)
    }

    // -- p119: the fork-family coordinator -----------------------------------
    //
    // The family twin of the p116 topology: N children, each a memfd with
    // TWO registered VMAs (firecracker + backend) of its own, all 2N uffds
    // handed to ONE serve_fc_family over 2N listeners. THREADED-path only;
    // the single-pair parity is pinned by serve_fc_listeners running the
    // same coordinator at N=1 (the dual-mode integration tests). Same skip
    // convention: pass with a note when /dev/userfaultfd is unavailable.

    fn uffd_available() -> bool {
        let fd = unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            return false;
        }
        let uffd = unsafe { libc::ioctl(fd, USERFAULTFD_IOC_NEW, 0) };
        let ok = uffd >= 0;
        if ok {
            unsafe { libc::close(uffd) };
        }
        unsafe { libc::close(fd) };
        ok
    }

    /// One family child: its own memfd (guest RAM) with two MAP_SHARED
    /// VMAs (the firecracker-side and backend-side mappings), each
    /// MISSING-registered with its own uffd — the production shape, per
    /// child. Uffd fds the test closes early go to -1 (close(-1) is a
    /// harmless EINVAL; the Drop tolerates it).
    struct FamilyMem {
        memfd: RawFd,
        vma_fc: u64,
        vma_be: u64,
        uffd_fc: RawFd,
        uffd_be: RawFd,
        len: u64,
    }

    fn register_uffd_missing(vma: u64, len: u64) -> RawFd {
        let devfd =
            unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        assert!(devfd >= 0, "open(/dev/userfaultfd): {}", std::io::Error::last_os_error());
        let uffd = unsafe { libc::ioctl(devfd, USERFAULTFD_IOC_NEW, libc::O_CLOEXEC) };
        unsafe { libc::close(devfd) };
        assert!(uffd >= 0, "USERFAULTFD_IOC_NEW: {}", std::io::Error::last_os_error());
        let mut api = UffdioApi { api: 0xAA, features: 0, ioctls: 0 };
        let r = unsafe { libc::ioctl(uffd, UFFDIO_API, &mut api) };
        assert_eq!(r, 0, "UFFDIO_API: {}", std::io::Error::last_os_error());
        let mut reg =
            UffdioRegister { range_start: vma, range_len: len, mode: UFFDIO_MODE_MISSING, ioctls: 0 };
        let r = unsafe { libc::ioctl(uffd, UFFDIO_REGISTER, &mut reg) };
        assert_eq!(r, 0, "UFFDIO_REGISTER: {}", std::io::Error::last_os_error());
        uffd
    }

    impl FamilyMem {
        fn new(pages: u64) -> Self {
            let len = pages * PAGE_SIZE;
            let memfd = unsafe {
                libc::syscall(libc::SYS_memfd_create, c"fam119".as_ptr(), 0u32) as i32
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
            let (vma_fc, vma_be) = (map(), map());
            let uffd_fc = register_uffd_missing(vma_fc, len);
            let uffd_be = register_uffd_missing(vma_be, len);
            FamilyMem { memfd, vma_fc, vma_be, uffd_fc, uffd_be, len }
        }

        /// Close the TEST-side uffd fds early: once the serve side's copies
        /// are closed too (worker exit), a parked fault falls through to the
        /// kernel's normal shmem path — the poison test's un-wedge
        /// discipline (the torn-artifact scenario's).
        fn release_uffds(&mut self) {
            for fd in [&mut self.uffd_fc, &mut self.uffd_be] {
                if *fd >= 0 {
                    unsafe { libc::close(*fd) };
                    *fd = -1;
                }
            }
        }
    }

    impl Drop for FamilyMem {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.vma_fc as *mut libc::c_void, self.len as usize);
                libc::munmap(self.vma_be as *mut libc::c_void, self.len as usize);
                for fd in [self.uffd_fc, self.uffd_be] {
                    if fd >= 0 {
                        libc::close(fd);
                    }
                }
                libc::close(self.memfd);
            }
        }
    }

    /// Chunk content keyed on the hash's first byte: distinct planted
    /// hashes give distinct per-child fill patterns with no store behind
    /// them (OnePageChunks' trick, parameterized).
    struct HashFillChunks;

    impl crate::memserve::ChunkSource for HashFillChunks {
        fn chunk(&self, h: &Hash) -> Result<Vec<u8>> {
            let mut body = Vec::with_capacity(8 + NP);
            body.extend_from_slice(&(PAGE_SIZE as u64).to_le_bytes());
            body.extend_from_slice(&[h.0[0]; NP]);
            Ok(body)
        }
        fn store_mut(&self) -> StoreMut<'_> {
            unimplemented!("the family tests never write a store")
        }
    }

    /// A chunk source that fails ONLY for the planted poison hash — the
    /// poison test's gate: child 1's fills (the healthy hash) pass, child
    /// 2's (the poison) error.
    struct PoisonChunks {
        poison: Hash,
    }

    impl crate::memserve::ChunkSource for PoisonChunks {
        fn chunk(&self, h: &Hash) -> Result<Vec<u8>> {
            if *h == self.poison {
                return Err(err("poisoned chunk (family poison test)"));
            }
            let mut body = Vec::with_capacity(8 + NP);
            body.extend_from_slice(&(PAGE_SIZE as u64).to_le_bytes());
            body.extend_from_slice(&[0x11u8; NP]);
            Ok(body)
        }
        fn store_mut(&self) -> StoreMut<'_> {
            unimplemented!("the family tests never write a store")
        }
    }

    /// A single-block manifest carrying `hashes` verbatim (one slot each).
    fn slots_manifest(hashes: &[Hash]) -> Manifest {
        Manifest {
            version: MANIFEST_VERSION_FC,
            prefix: Vec::new(),
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            blocks: vec![BlockManifest {
                name: b"ram0".to_vec(),
                used_length: (hashes.len() as u64) * PAGE_SIZE,
                page_hashes: hashes.to_vec(),
            }],
            tail_hash: zero_chunk_hash(),
            branch: "main".into(),
            fs_root: zero_chunk_hash(),
        }
    }

    /// The family tests' socket pairs: child i's (front, back) paths.
    fn family_pairs(dir: &Path, name: &str, n: usize) -> Vec<(PathBuf, PathBuf)> {
        (1..=n)
            .map(|i| {
                (
                    dir.join(format!("{name}-c{i}.front")),
                    dir.join(format!("{name}-c{i}.back")),
                )
            })
            .collect()
    }

    /// Wait for every family socket to exist (the wait_listeners shape).
    fn wait_family_socks(pairs: &[(PathBuf, PathBuf)]) {
        for _ in 0..100 {
            if pairs.iter().all(|(f, b)| f.exists() && b.exists()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("family serve never bound its sockets");
    }

    /// Handshake one child's two streams: region spans the child's whole
    /// memfd through each VMA. Returns the two conns (liveness handles).
    fn handshake_child(
        pairs: &[(PathBuf, PathBuf)],
        child: usize,
        k: &FamilyMem,
        pages: u64,
    ) -> (UnixStream, UnixStream) {
        let region = |base: u64| {
            vec![RegionMapping { base, size: pages * PAGE_SIZE, offset: 0, granule: PAGE_SIZE }]
        };
        let fc = UnixStream::connect(&pairs[child].0).expect("fc connect");
        send_handshake(&fc, &region(k.vma_fc), k.uffd_fc).expect("fc handshake");
        let be = UnixStream::connect(&pairs[child].1).expect("be connect");
        send_handshake(&be, &region(k.vma_be), k.uffd_be).expect("be handshake");
        (fc, be)
    }

    /// Read one byte at vma+off (the faulting read).
    fn fam_rd(vma: u64, off: u64) -> u8 {
        unsafe { ((vma + off) as *const u8).read_volatile() }
    }

    fn fam_wait_present(vma: u64, off: u64) -> bool {
        for _ in 0..1000 {
            let mut resident = [0u8; 1];
            let rc = unsafe {
                libc::mincore(
                    (vma + off) as *mut libc::c_void,
                    PAGE_SIZE as usize,
                    resident.as_mut_ptr(),
                )
            };
            assert_eq!(rc, 0, "mincore: {}", std::io::Error::last_os_error());
            if resident[0] & 1 != 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// parallel-fill correctness across the family (test 1): 2 children ×
    /// 2 streams over ONE family serve, all four readers barrier-started
    /// together on disjoint page sets, so all four workers fill in
    /// parallel. Exact per-stream stats (per-page fills, no bound) sum to
    /// the aggregate; every page of each child's two VMAs holds that
    /// child's distinct pattern.
    #[test]
    fn family_two_children_parallel_fills() {
        if !uffd_available() {
            eprintln!("skip: /dev/userfaultfd not accessible");
            return;
        }
        const N: usize = 64; // faulting pages per stream
        // 4N slots: child 1's quarters (slots [0, 2N)) are 0xAA, child 2's
        // ([2N, 4N)) are 0xBB.
        let mut hashes = vec![Hash([0xAAu8; 32]); 2 * N];
        hashes.resize(4 * N, Hash([0xBBu8; 32]));
        let m = slots_manifest(&hashes);
        let dir = tempfile::tempdir().expect("tempdir");
        let pairs = family_pairs(dir.path(), "fam", 2);
        let chunks = crate::memserve::shared_chunks(HashFillChunks);
        let (m_srv, p_srv) = (m.clone(), pairs.clone());
        let serve = std::thread::spawn(move || {
            let mut log = |_: &str| {};
            serve_fc_family_socks(
                &m_srv,
                &p_srv,
                chunks,
                None,
                &FcServeOpts::default(),
                &mut log,
            )
            .expect("family serve")
        });
        wait_family_socks(&pairs);

        let kids = [FamilyMem::new(4 * N as u64), FamilyMem::new(4 * N as u64)];
        let conns: Vec<(UnixStream, UnixStream)> =
            kids.iter().enumerate().map(|(i, k)| handshake_child(&pairs, i, k, 4 * N as u64)).collect();

        // Four readers start together; each faults its own disjoint page
        // set through ITS stream (c1-fc [0,N), c1-be [N,2N), c2-fc [2N,3N),
        // c2-be [3N,4N)) and pins the content (raw pointers cross the
        // thread boundary as usize — the file's convention).
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let read_range = |vma: u64, lo: usize, hi: usize, want: u8| {
            let barrier = Arc::clone(&barrier);
            let addr = vma as usize;
            std::thread::spawn(move || {
                let vma = addr as u64;
                barrier.wait();
                for i in lo..hi {
                    let b = unsafe { ((vma + i as u64 * PAGE_SIZE) as *const u8).read_volatile() };
                    assert_eq!(b, want, "page {i} content");
                }
            })
        };
        let r1 = read_range(kids[0].vma_fc, 0, N, 0xAA);
        let r2 = read_range(kids[0].vma_be, N, 2 * N, 0xAA);
        let r3 = read_range(kids[1].vma_fc, 2 * N, 3 * N, 0xBB);
        let r4 = read_range(kids[1].vma_be, 3 * N, 4 * N, 0xBB);
        for r in [r1, r2, r3, r4] {
            r.join().expect("reader");
        }

        drop(conns);
        let stats = serve.join().expect("join");
        assert_eq!(stats.streams.len(), 4, "one ended stream per family stream");
        for (child, want) in [(0usize, 0xAAu8), (1, 0xBB)] {
            for role in [ROLE_FIRECRACKER, ROLE_BACKEND] {
                let s = stats
                    .streams
                    .iter()
                    .find(|s| s.child == child && s.role == role)
                    .expect("per-child per-stream stats");
                assert_eq!(s.faults, N as u64, "c{} {role}: every page faulted once", child + 1);
                assert_eq!(s.pages_served, N as u64);
                assert_eq!(s.bytes_served, N as u64 * PAGE_SIZE);
                assert_eq!(s.extents_served, N as u64, "per-page fills (readahead 0)");
            }
            // The child's distinct pattern, re-verified through each VMA's
            // OWN faulted range (page indexes are per-VMA: child 1's
            // streams faulted [0,N)/[N,2N), child 2's [2N,3N)/[3N,4N)) —
            // present PTEs, no faults, no serve. (A read of a page whose
            // PTE is missing re-faults on THIS uffd MISSING registration,
            // and with the serve gone it would park forever; the mid-serve
            // cross-uffd EEXIST wake is the poison test's pin.)
            let k = &kids[child];
            let lo_fc = if child == 0 { 0 } else { 2 * N };
            let lo_be = if child == 0 { N } else { 3 * N };
            for (vma, lo) in [(k.vma_fc, lo_fc), (k.vma_be, lo_be)] {
                for i in lo..lo + N {
                    assert_eq!(fam_rd(vma, i as u64 * PAGE_SIZE), want, "c{} page {i}", child + 1);
                }
            }
        }
        assert_eq!(stats.faults, 4 * N as u64);
        assert_eq!(stats.pages_served, 4 * N as u64);
        assert_eq!(stats.bytes_served, (4 * N) as u64 * PAGE_SIZE);
    }

    #[test]
    fn family_sibling_echo_prefills_without_a_second_fault() {
        if !uffd_available() {
            eprintln!("skip: /dev/userfaultfd not accessible");
            return;
        }
        let m = slots_manifest(&[Hash([0xAAu8; 32])]);
        let dir = tempfile::tempdir().expect("tempdir");
        let pairs = family_pairs(dir.path(), "echo", 2);
        let chunks = crate::memserve::shared_chunks(HashFillChunks);
        let touched = Arc::new(Mutex::new(TouchedSet::new(&m)));
        let t_srv = Arc::clone(&touched);
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let (m_srv, p_srv, logs_srv) = (m.clone(), pairs.clone(), Arc::clone(&logs));
        let serve = std::thread::spawn(move || {
            let mut log = |line: &str| logs_srv.lock().unwrap().push(line.to_string());
            serve_fc_family_socks(
                &m_srv,
                &p_srv,
                chunks,
                None,
                &FcServeOpts {
                    readahead: 0,
                    touched: Some(t_srv),
                    prefault: None,
                    echo: true,
                    echo_queue: 8,
                },
                &mut log,
            )
            .expect("family echo serve")
        });
        wait_family_socks(&pairs);
        let kids = [FamilyMem::new(1), FamilyMem::new(1)];
        let conns: Vec<(UnixStream, UnixStream)> =
            kids.iter().enumerate().map(|(i, k)| handshake_child(&pairs, i, k, 1)).collect();
        for _ in 0..1000 {
            if logs.lock().unwrap().iter().filter(|line| line.contains("echo registered")).count()
                >= 2
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            logs.lock().unwrap().iter().filter(|line| line.contains("echo registered")).count(),
            2,
            "both children must be registered before the leader faults"
        );
        assert_eq!(fam_rd(kids[0].vma_fc, 0), 0xAA, "the leader faults normally");
        assert!(
            fam_wait_present(kids[1].vma_fc, 0),
            "the sibling was not prefilled by the leader's extent"
        );
        assert_eq!(fam_rd(kids[1].vma_fc, 0), 0xAA, "the echo-filled page is readable");
        drop(conns);
        let stats = serve.join().expect("join");
        assert_eq!(stats.faults, 1, "only the leader generated a real fault");
        assert!(stats.echo[1].filled_pages >= 1, "the sibling consumed the echo");
    }

    #[test]
    fn echo_queue_is_bounded_and_disconnect_is_best_effort() {
        let router = Arc::new(EchoRouter::new(2));
        let endpoint0 = EchoEndpoint::new(&router, 0, 1).expect("endpoint0");
        let _endpoint1 = EchoEndpoint::new(&router, 1, 1).expect("endpoint1");
        router.publish(0, 0, 1);
        router.publish(0, 1, 2);
        let stats = router.snapshot();
        assert_eq!(stats[1].sent_pages, 1);
        assert_eq!(stats[1].dropped_pages, 2);
        drop(endpoint0);
        router.publish(1, 2, 3);
        assert_eq!(router.snapshot()[1].no_target_pages, 3);
    }

    #[test]
    fn echo_skips_zero_only_granules() {
        let mut manifest = granule_manifest();
        let fill = GranuleFill { addr: 0, slot: 0, pages: SLOTS_PER_GRANULE };
        assert_eq!(granule_echo_span(&manifest, &fill), Some((0, SLOTS_PER_GRANULE)));
        manifest.blocks[0].page_hashes.fill(zero_chunk_hash());
        assert_eq!(granule_echo_span(&manifest, &fill), None);
    }

    /// poison scoping (test 2): a chunk source that fails only for child
    /// 2's planted hash. Child 1 completes fully (before AND after child
    /// 2's poison); the serve returns the first error only after every
    /// stream is reaped (all four end lines in the log); and child 2's
    /// never-served faulting thread is not wedged — the erroring worker's
    /// OwnedUffd closed, and releasing the test-side fds lets the fault
    /// fall through to the kernel's normal path (the torn-artifact
    /// discipline), never fabricated content.
    #[test]
    fn family_poison_scoped_to_child() {
        if !uffd_available() {
            eprintln!("skip: /dev/userfaultfd not accessible");
            return;
        }
        // slot 0 = healthy hash, slot 1 = the poison.
        let healthy = Hash([0x63u8; 32]);
        let poison = Hash([0xdeu8; 32]);
        let m = slots_manifest(&[healthy, poison]);
        let dir = tempfile::tempdir().expect("tempdir");
        let pairs = family_pairs(dir.path(), "poi", 2);
        let chunks = crate::memserve::shared_chunks(PoisonChunks { poison });
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let (m_srv, p_srv, logs_srv) = (m, pairs.clone(), Arc::clone(&logs));
        let serve = std::thread::spawn(move || {
            let mut log =
                |line: &str| logs_srv.lock().unwrap().push(line.to_string());
            serve_fc_family_socks(
                &m_srv,
                &p_srv,
                chunks,
                None,
                &FcServeOpts::default(),
                &mut log,
            )
        });
        wait_family_socks(&pairs);

        let mut kids = [FamilyMem::new(2), FamilyMem::new(2)];
        let (fc1, be1) = handshake_child(&pairs, 0, &kids[0], 2);
        // Child 1 serves its healthy slot before any poison exists.
        assert_eq!(fam_rd(kids[0].vma_fc, 0), 0x11, "child 1 slot 0 via its fc stream");

        // Child 2 faults the poisoned slot: the fill errors, that worker
        // reports the poison and its uffd closes.
        let (fc2, be2) = handshake_child(&pairs, 1, &kids[1], 2);
        let (tx, rx) = mpsc::channel();
        let r2 = {
            // slot 1 = the poison hash (slot 0 is healthy).
            let addr = (kids[1].vma_fc + PAGE_SIZE) as usize;
            std::thread::spawn(move || {
                let b = unsafe { (addr as *const u8).read_volatile() };
                let _ = tx.send(b);
            })
        };
        // Let the error land and the poison propagate (the gate errors on
        // the first touch; the worker polls at most WORKER_POLL_MS apart).
        std::thread::sleep(Duration::from_millis(300));

        // The poison is child-2-scoped: child 1's OTHER stream still
        // serves — sibling locality is the point.
        assert_eq!(
            fam_rd(kids[0].vma_be, 0),
            0x11,
            "child 1's backend stream served after child 2's poison"
        );

        // Child 1 hangs up: its streams reap, and once child 2's stopped
        // sibling reports too, the serve exits with the first error.
        drop(fc1);
        drop(be1);
        let outcome = serve.join().expect("serve thread");
        let e = outcome.expect_err("the poison must fail the serve");
        assert!(e.to_string().contains("poisoned chunk"), "the gate error surfaces: {e}");
        let log = logs.lock().unwrap();
        let ended: Vec<&String> = log.iter().filter(|l| l.contains("stream ended")).collect();
        assert_eq!(ended.len(), 4, "every stream reaped before the Err returned: {ended:?}");
        for c in ["c1", "c2"] {
            assert!(
                log.iter().any(|l| l.starts_with(c) && l.contains("firecracker handshake")),
                "family handshake lines carry the {c} prefix"
            );
            assert!(
                log.iter().any(|l| l.starts_with(c) && l.contains("firecracker stream ended")),
                "family end lines carry the {c} prefix"
            );
        }
        // Child 2's backend was stopped by the poison (not errored: the
        // serve's first error is the gate's, and the sibling reported zero
        // faults without a second error).
        assert!(
            log.iter()
                .any(|l| l.starts_with("c2 backend stream ended (faults=0 pages=0 bytes=0)")),
            "the poisoned child's sibling was stopped cleanly: {ended:?}"
        );
        drop(log);

        // Child 2's faulting thread must not be wedged: the erroring
        // worker's uffd closed on its exit; releasing the test-side fds
        // ends the registration and the fault falls through (zero fill —
        // the kernel's unregistered path), bounded.
        kids[1].release_uffds();
        drop(fc2);
        drop(be2);
        let got = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("child 2's unserved fault wedged (uffd close missing?)");
        assert_eq!(got, 0, "kernel zero fill after the registration ended, never fabricated");
        r2.join().expect("reader");
    }

    /// late second child (test 3): with N=2, child 1 connects, fills and
    /// hangs up — the serve must NOT exit (2 < 2*N established); child 2
    /// then connects late, fills, hangs up, and the serve exits cleanly
    /// with both children's stats.
    #[test]
    fn family_late_second_child() {
        if !uffd_available() {
            eprintln!("skip: /dev/userfaultfd not accessible");
            return;
        }
        let m = slots_manifest(&[Hash([0x11u8; 32]), Hash([0x22u8; 32])]);
        let dir = tempfile::tempdir().expect("tempdir");
        let pairs = family_pairs(dir.path(), "late", 2);
        let chunks = crate::memserve::shared_chunks(HashFillChunks);
        let (m_srv, p_srv) = (m, pairs.clone());
        let serve = std::thread::spawn(move || {
            let mut log = |_: &str| {};
            serve_fc_family_socks(
                &m_srv,
                &p_srv,
                chunks,
                None,
                &FcServeOpts::default(),
                &mut log,
            )
            .expect("family serve")
        });
        wait_family_socks(&pairs);

        let kids = [FamilyMem::new(2), FamilyMem::new(2)];
        let (fc1, be1) = handshake_child(&pairs, 0, &kids[0], 2);
        assert_eq!(fam_rd(kids[0].vma_fc, 0), 0x11, "child 1 fills while alone");
        drop(fc1);
        drop(be1);
        // Child 1 is fully done; the N>1 rule keeps the serve parked for
        // child 2 (several WORKER_POLL_MS cadences' worth of margin).
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            !serve.is_finished(),
            "child 1's teardown must not end the family (the N=1 rule would)"
        );

        let (fc2, be2) = handshake_child(&pairs, 1, &kids[1], 2);
        assert_eq!(fam_rd(kids[1].vma_fc, PAGE_SIZE), 0x22, "the late child fills too");
        drop(fc2);
        drop(be2);
        let stats = serve.join().expect("join");
        assert_eq!(stats.streams.len(), 4, "all four streams' stats");
        let c1: u64 = stats.streams.iter().filter(|s| s.child == 0).map(|s| s.faults).sum();
        let c2: u64 = stats.streams.iter().filter(|s| s.child == 1).map(|s| s.faults).sum();
        assert_eq!(c1, 1, "child 1's fault count survived the wait");
        assert_eq!(c2, 1, "the late child's fault count");
        assert_eq!(stats.faults, 2);
    }

    /// N=1 parity (test 4): the family coordinator at family size 1
    /// terminates on today's single-pair rule — its one established stream
    /// dying ends the serve even though the backend never connected (the
    /// N>1 rule, established >= 2*N, would park here). Drives
    /// serve_fc_family directly with pre-bound listeners; the pipe fd
    /// stands in for the uffd, as in the integration suite's
    /// dead_peer_scenario.
    #[test]
    fn family_n1_parity_single_pair_rule() {
        let dir = tempfile::tempdir().expect("tempdir");
        let front = dir.path().join("n1.front");
        let back = dir.path().join("n1.back");
        let fl = std::os::unix::net::UnixListener::bind(&front).expect("bind");
        let bl = std::os::unix::net::UnixListener::bind(&back).expect("bind");
        fl.set_nonblocking(true).expect("nonblock");
        bl.set_nonblocking(true).expect("nonblock");
        let m = one_slot_manifest(Hash([7u8; 32]));
        let chunks = crate::memserve::shared_chunks(HashFillChunks);
        let serve = std::thread::spawn(move || {
            let mut log = |_: &str| {};
            serve_fc_family(
                &m,
                vec![(0, ROLE_FIRECRACKER, fl), (0, ROLE_BACKEND, bl)],
                chunks,
                None,
                &FcServeOpts::default(),
                &mut log,
            )
            .expect("n1 family serve")
        });
        for _ in 0..100 {
            if front.exists() && back.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut pipefd = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(pipefd.as_mut_ptr()) }, 0);
        let fc = UnixStream::connect(&front).expect("fc connect");
        send_handshake(
            &fc,
            &[RegionMapping { base: 0x1000, size: PAGE_SIZE, offset: 0, granule: PAGE_SIZE }],
            pipefd[0],
        )
        .expect("fc handshake");
        std::thread::sleep(Duration::from_millis(100));
        assert!(!serve.is_finished(), "live stream keeps the serve up");
        // The one established stream dies: the N=1 rule ends the serve —
        // it must NOT wait for the never-connecting backend.
        drop(fc);
        let stats = serve.join().expect("n1 exits like the single-pair rule");
        assert_eq!(stats.streams.len(), 1);
        assert_eq!(stats.streams[0].child, 0, "the wrapper's shape: child 0");
        assert_eq!(stats.streams[0].role, ROLE_FIRECRACKER);
        unsafe {
            libc::close(pipefd[0]);
            libc::close(pipefd[1]);
        }
    }
}
