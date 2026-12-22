//! Phase 9b (design A): uffd-served memory restore — inject a userfaultfd
//! MISSING registration into a stopped child QEMU's own pc.ram VMA (the
//! only place shmem faults are delivered — delivery is VMA-scoped, linux
//! mm/shmem.c:2488), then serve every fault straight from the Phase 9a CAS
//! image. The serve process is the child QEMU's parent (fork+exec — Yama
//! ptrace_scope=1 permits ptrace of direct children). No QEMU, daemon, or
//! vendored changes. Spec:
//! docs/superpowers/specs/2026-08-01-agentvfs-phase9b-runtime-cow-design.md
//!
//! Mechanics, all pinned against the host kernel headers
//! (/usr/include/linux/userfaultfd.h) and the compel technique:
//! - injection: PTRACE_SEIZE the child's main thread, run it to a
//!   syscall-exit stop (RIP-2 is then a `syscall` instruction), set
//!   registers and PTRACE_SINGLESTEP to execute one arbitrary syscall per
//!   step: open("/dev/userfaultfd"), USERFAULTFD_IOC_NEW, UFFDIO_REGISTER
//!   per pc.ram VMA. Scratch structs ride the child's stack via
//!   PTRACE_POKEDATA; original registers are restored before detach.
//! - clawback: machine init (-kernel/-initrd/linuxboot) writes pc.ram
//!   pages before any registration can exist; those present pages never
//!   fault, so they are fixed up directly: mincore the memfd, overwrite
//!   every present page that differs from its manifest chunk (the serve
//!   process's own mapping is not registered — present pages don't
//!   fault).
//! - serving: read 32-byte uffd_msg events; UFFD_EVENT_PAGEFAULT →
//!   manifest slot → UFFDIO_COPY the chunk page (UFFDIO_ZEROPAGE for the
//!   zero chunk) through the /proc-opened uffd fd. A missing chunk kills
//!   the child loudly — page content is never fabricated.
//!
//! Phase 9.7 adds the cross-host half: chunk resolution goes through the
//! `ChunkSource` trait — `LocalChunks` (today's local-store behavior) or
//! `FetchingChunks` (local-first, fetch-on-miss from a remote 9.5 export
//! artifact through a `RangeSource`, coalesced + content-verified +
//! adopted into the local store). Spec:
//! docs/superpowers/specs/2026-08-01-agentvfs-phase9-7-cross-host-serve-design.md
//!
//! Phase 12 Track C (Design 8) adds the warm-pool slot: `memsnap serve
//! --pool <ctl-sock>` runs the snapshot-free prefix of the flow (spawn →
//! VMA wait → inject → dup), publishes the slot on the ctl socket, blocks
//! for one newline-JSON assign carrying the snapshot-pinned inputs, then
//! runs the rest of the flow unchanged. `serve_child` is therefore phased
//! as `serve_spawn_prefix` → `spawn_prefetch_thread` → `serve_assign_tail`
//! (the direct arm composes the same three; the slot's prefetch thread can
//! only spawn at assign — its manifest doesn't exist before). Spec:
//! docs/superpowers/specs/2026-08-04-agentvfs-phase12-fork-window-design.md

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, RwLock};

use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, Hash};
use crate::memsnap::{
    adopt, decode_manifest, decode_thint, distinct_chunk_order, encode_thint,
    load_manifest_from_reader, manifest_head_body, zero_chunk_hash, BlockManifest, ChunkArea,
    LayeredMemoryReader, Manifest, ManifestHead, MemoryRecordReader, RangeSource, Thint,
    CHUNK_TAG, MMAN_TAG, PAGE_SIZE, THINT_TAG,
};
use crate::pack_store::MemStore;

const UFFD_EVENT_PAGEFAULT: u8 = 0x12;
const UFFD_FEATURE_MISSING_SHMEM: u64 = 1 << 5;

const SYS_OPEN: u64 = 2;
const SYS_MMAP: u64 = 9;
const SYS_IOCTL: u64 = 16;
const USERFAULTFD_IOC_NEW: u64 = 0xAA00;
const UFFDIO_API: u64 = 0xC018_AA3F;
const UFFDIO_REGISTER: u64 = 0xC020_AA00;
const UFFDIO_COPY: u64 = 0xC028_AA03;
const UFFDIO_ZEROPAGE: u64 = 0xC020_AA04;

const O_RDWR_CLOEXEC: u64 = 0o2 | 0o2000000;

fn err(what: impl Into<String>) -> CasError {
    CasError::Corrupt(format!("memserve: {}", what.into()))
}

/// Enforce the layered-write invariant: every parent memory layer must be
/// opened by `MemStore::open_read_only`, leaving the primary store the
/// child's sole writer. A writable parent handle is refused loudly instead
/// of risking a second writer.
pub fn ensure_read_only_parent_layers(parents: &[MemStore]) -> Result<()> {
    for (index, parent) in parents.iter().enumerate() {
        if !parent.is_read_only() {
            return Err(CasError::InvalidInput(format!(
                "memory parent layer {index} must be opened read-only \
                 (MemStore::open_read_only); refusing a writable second writer"
            )));
        }
    }
    Ok(())
}

/// A nearest-first memory-record view over the primary store and the
/// read-only parent layers. Missing records fall through; corruption and
/// I/O errors never do (`LayeredMemoryReader`).
pub fn layered_memory_reader<'a>(
    primary: &'a MemStore,
    parents: &'a [MemStore],
) -> Result<LayeredMemoryReader<'a>> {
    ensure_read_only_parent_layers(parents)?;
    let mut layers: Vec<&'a dyn MemoryRecordReader> = Vec::with_capacity(1 + parents.len());
    layers.push(primary);
    for parent in parents {
        layers.push(parent);
    }
    LayeredMemoryReader::new(layers)
}

fn canonical_memory_layer_path(path: &Path) -> Result<PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(resolved) => Ok(resolved),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::path::absolute(path).map_err(CasError::Io)
        }
        Err(error) => Err(CasError::Io(error)),
    }
}

fn validate_memory_layer_roots(primary_root: &Path, parent_roots: &[PathBuf]) -> Result<()> {
    let primary = canonical_memory_layer_path(primary_root)?;
    let mut seen = std::collections::BTreeSet::new();
    seen.insert(primary);
    for root in parent_roots {
        let id = canonical_memory_layer_path(root)?;
        if !seen.insert(id) {
            return Err(CasError::InvalidInput(format!(
                "memory parent layer '{}' duplicates the primary store or another parent layer; \
                 every layer must be a distinct store root",
                root.display()
            )));
        }
    }
    Ok(())
}

/// Open the primary memory store with the existing writer semantics and
/// optional parent layers read-only, nearest-first (`primary`, then
/// `parent_roots` in the listed order). Parent roots are validated as
/// distinct from the primary and from each other, and each parent is opened
/// by `MemStore::open_read_only` before the primary is opened, so a missing
/// or corrupt parent fails without touching the primary. With no parent
/// roots this is exactly `MemStore::open(primary_root)`.
pub fn open_memory_layers_with_parents(
    primary_root: &Path,
    parent_roots: &[PathBuf],
) -> Result<(MemStore, Vec<MemStore>)> {
    if parent_roots.is_empty() {
        return Ok((MemStore::open(primary_root)?, Vec::new()));
    }
    validate_memory_layer_roots(primary_root, parent_roots)?;
    let mut parents = Vec::with_capacity(parent_roots.len());
    for root in parent_roots {
        parents.push(MemStore::open_read_only(root).map_err(|error| {
            CasError::InvalidInput(format!(
                "open parent memory store '{}' read-only: {error}",
                root.display()
            ))
        })?);
    }
    let primary = MemStore::open(primary_root)?;
    Ok((primary, parents))
}

/// Pure-read layered open: the primary and every parent layer opened
/// read-only, nearest-first (primary first). Used by read-only validation
/// paths that must never create, truncate, sweep or lock a store.
pub fn open_memory_layers_read_only(
    primary_root: &Path,
    parent_roots: &[PathBuf],
) -> Result<Vec<MemStore>> {
    if parent_roots.is_empty() {
        return Ok(vec![MemStore::open_read_only(primary_root)?]);
    }
    validate_memory_layer_roots(primary_root, parent_roots)?;
    let mut layers = Vec::with_capacity(1 + parent_roots.len());
    layers.push(MemStore::open_read_only(primary_root)?);
    for root in parent_roots {
        layers.push(MemStore::open_read_only(root).map_err(|error| {
            CasError::InvalidInput(format!(
                "open parent memory store '{}' read-only: {error}",
                root.display()
            ))
        })?);
    }
    Ok(layers)
}

/// Read one record's body nearest-first through the primary and read-only
/// parents; a missing record falls through, any other error stops.
pub fn read_memory_record_layered(
    primary: &MemStore,
    parents: &[MemStore],
    tag: &[u8],
    hash: &Hash,
) -> Result<Vec<u8>> {
    ensure_read_only_parent_layers(parents)?;
    match primary.read_record(tag, hash) {
        Ok(body) => return Ok(body),
        Err(CasError::Missing(_)) => {}
        Err(error) => return Err(error),
    }
    for parent in parents {
        match parent.read_record(tag, hash) {
            Ok(body) => return Ok(body),
            Err(CasError::Missing(_)) => continue,
            Err(error) => return Err(error),
        }
    }
    Err(CasError::Missing(format!(
        "mem record missing: {}",
        hash_to_hex(hash)
    )))
}

/// Generic manifest head read over any memory-record reader (a MemStore or
/// a `LayeredMemoryReader`), mirroring `memsnap::manifest_head`.
pub fn manifest_head_from_reader(
    store: &dyn MemoryRecordReader,
    hash: &Hash,
) -> Result<ManifestHead> {
    manifest_head_body(&store.read_memory_record(MMAN_TAG, hash)?)
}

/// Resolve a manifest through the primary and read-only parent layers,
/// including a sparse v4 chain whose parent manifests live in lower layers.
pub fn load_manifest_layered(
    primary: &MemStore,
    parents: &[MemStore],
    manifest: &Hash,
) -> Result<Manifest> {
    if parents.is_empty() {
        return crate::memsnap::load_manifest(primary, manifest);
    }
    let reader = layered_memory_reader(primary, parents)?;
    load_manifest_from_reader(&reader, manifest)
}

/// Manifest head probe over the primary and read-only parent layers.
pub fn manifest_head_layered(
    primary: &MemStore,
    parents: &[MemStore],
    manifest: &Hash,
) -> Result<ManifestHead> {
    if parents.is_empty() {
        return crate::memsnap::manifest_head(primary, manifest);
    }
    let reader = layered_memory_reader(primary, parents)?;
    manifest_head_from_reader(&reader, manifest)
}

/// The layered form of `memsnap::load_thint`: read the thint record
/// nearest-first through `store`, strict-decode it, and pin it to the
/// served manifest with the same fail-closed checks.
pub fn load_thint_from_reader(
    store: &dyn MemoryRecordReader,
    hints: &Hash,
    manifest: &Hash,
    m: &Manifest,
) -> Result<Thint> {
    let body = store.read_memory_record(THINT_TAG, hints)?;
    let t = decode_thint(&body)?;
    if t.manifest != *manifest {
        return Err(CasError::Corrupt(format!(
            "memsnap: thint {hints}: recorded against manifest {}, serving {manifest}",
            t.manifest
        )));
    }
    for tb in &t.blocks {
        let Some(blk) = m.blocks.iter().find(|b| b.name == tb.name) else {
            return Err(CasError::Corrupt(format!(
                "memsnap: thint: ramblock '{}' not in the served manifest",
                String::from_utf8_lossy(&tb.name)
            )));
        };
        let want = blk.page_hashes.len().div_ceil(8);
        if tb.bitmap.len() != want {
            return Err(CasError::Corrupt(format!(
                "memsnap: thint: ramblock '{}' bitmap {} bytes, the manifest wants {want}",
                String::from_utf8_lossy(&tb.name),
                tb.bitmap.len()
            )));
        }
    }
    Ok(t)
}

/// Load just the manifest (serve needs no tail — the page-less stream
/// already carried the device state). The QEMU consumption gate: only the
/// dense v1/v2 migration-stream forms may serve a QEMU stream. A
/// firecracker manifest (dense v3) has a different page space, and a v4
/// sparse manifest is not even decodable dense (its page map lives on the
/// parent chain) — either here would mis-serve every fault, so reject both
/// at startup rather than at the first fault.
pub fn load_manifest(store: &MemStore, manifest: &Hash) -> Result<Manifest> {
    let mbody = store.read_record(MMAN_TAG, manifest)?;
    let m = decode_manifest(&mbody)?;
    if m.version != crate::memsnap::MANIFEST_VERSION
        && m.version != crate::memsnap::MANIFEST_VERSION_BITMAP
    {
        return Err(err(format!(
            "manifest version {} is not a QEMU migration-stream snapshot \
             (firecracker snapshots serve through memsnap serve --firecracker)",
            m.version
        )));
    }
    Ok(m)
}

// -- VMA discovery -------------------------------------------------------------

/// One host VMA of the child's pc.ram memfd: [start, end) mapped from file
/// offset `file_off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vma {
    pub start: u64,
    pub end: u64,
    pub file_off: u64,
}

/// Parse /proc/<pid>/maps for memfd mappings of exactly `want_size` bytes
/// (QEMU names the RAM memfd after the backend TYPE — e.g.
/// `/memfd:memory-backend-memfd (deleted)` — so discovery is by size, not
/// name; the gate's main RAM is the only memfd of its size).
pub fn parse_memfd_vmas(maps: &str, want_size: u64) -> Vec<Vma> {
    let mut out = Vec::new();
    for line in maps.lines() {
        if !line.contains("memfd:") {
            continue;
        }
        let mut it = line.split_whitespace();
        let Some(range) = it.next() else { continue };
        let Some(off) = it.nth(1) else { continue };
        let Some((a, b)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end), Ok(file_off)) = (
            u64::from_str_radix(a, 16),
            u64::from_str_radix(b, 16),
            u64::from_str_radix(off, 16),
        ) else {
            continue;
        };
        if end - start != want_size {
            continue;
        }
        out.push(Vma {
            start,
            end,
            file_off,
        });
    }
    out
}

/// Open the child's pc.ram memfd via /proc/<pid>/fd (same file, new fd).
fn open_child_memfd(pid: i32, want_size: u64) -> Result<PathBuf> {
    let fd_dir = format!("/proc/{pid}/fd");
    let mut found = None;
    for e in std::fs::read_dir(&fd_dir).map_err(CasError::Io)? {
        let e = e.map_err(CasError::Io)?;
        let link = std::fs::read_link(e.path()).unwrap_or_default();
        if !link.to_string_lossy().contains("memfd:") {
            continue;
        }
        // fs::metadata follows the /proc/<pid>/fd symlink to the deleted
        // memfd's inode (DirEntry::metadata is lstat-like here).
        let size = std::fs::metadata(e.path()).map_err(CasError::Io)?.len();
        if size == want_size {
            found = Some(e.path());
        }
    }
    found.ok_or_else(|| err(format!("no memfd of size {want_size} in /proc/{pid}/fd")))
}

// -- ptrace injection ------------------------------------------------------------

fn ptrace(request: libc::c_uint, pid: i32, addr: usize, data: usize) -> Result<i64> {
    let r = unsafe { libc::ptrace(request as _, pid as libc::pid_t, addr, data) };
    if r == -1 {
        return Err(err(format!(
            "ptrace req {request} pid {pid}: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(r)
}

fn wait_trap(pid: i32) -> Result<i32> {
    let mut status = 0;
    let r = unsafe { libc::waitpid(pid, &mut status, libc::__WALL) };
    if r < 0 {
        return Err(err(format!(
            "waitpid {pid}: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(status)
}

fn get_regs(pid: i32) -> Result<libc::user_regs_struct> {
    let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    let r = unsafe {
        libc::ptrace(
            libc::PTRACE_GETREGS as _,
            pid as libc::pid_t,
            std::ptr::null_mut::<usize>(),
            &mut regs,
        )
    };
    if r == -1 {
        return Err(err(format!(
            "PTRACE_GETREGS: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(regs)
}

fn set_regs(pid: i32, regs: &libc::user_regs_struct) -> Result<()> {
    let r = unsafe {
        libc::ptrace(
            libc::PTRACE_SETREGS as _,
            pid as libc::pid_t,
            std::ptr::null_mut::<usize>(),
            regs,
        )
    };
    if r == -1 {
        return Err(err(format!(
            "PTRACE_SETREGS: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

fn poke(pid: i32, addr: u64, bytes: &[u8]) -> Result<()> {
    let mut buf = [0u8; 8];
    let mut off = 0usize;
    while off < bytes.len() {
        let n = (bytes.len() - off).min(8);
        buf[..n].copy_from_slice(&bytes[off..off + n]);
        if n < 8 {
            for b in &mut buf[n..] {
                *b = 0;
            }
        }
        let word = u64::from_ne_bytes(buf);
        ptrace(
            libc::PTRACE_POKEDATA as _,
            pid,
            (addr + off as u64) as usize,
            word as usize,
        )?;
        off += 8;
    }
    Ok(())
}

fn peek(pid: i32, addr: u64, bytes: &mut [u8]) -> Result<()> {
    let mut off = 0usize;
    while off < bytes.len() {
        let word = ptrace(
            libc::PTRACE_PEEKDATA as _,
            pid,
            (addr + off as u64) as usize,
            0,
        )?;
        let n = (bytes.len() - off).min(8);
        bytes[off..off + n].copy_from_slice(&word.to_ne_bytes()[..n]);
        off += 8;
    }
    Ok(())
}

/// At a PTRACE_INTERRUPT stop the thread is virtually always blocked inside
/// a syscall, so its RIP sits at the syscall-return address and RIP-2 is a
/// `syscall` instruction (0f 05) — the injection gadget, with no
/// PTRACE_SYSCALL needed (which deadlocks on SA_RESTART-blocked syscalls:
/// they restart invisibly and never report a stop). Verify the gadget bytes;
/// on the rare stop in user code, nudge the thread forward and retry.
fn find_syscall_gadget(pid: i32) -> Result<()> {
    for _ in 0..32 {
        let regs = get_regs(pid)?;
        let mut bytes = [0u8; 2];
        peek(pid, regs.rip.wrapping_sub(2), &mut bytes)?;
        if bytes == [0x0f, 0x05] {
            return Ok(());
        }
        // stopped in user code: single-step a few instructions and re-check
        ptrace(libc::PTRACE_CONT as _, pid, 0, 0)?;
        std::thread::sleep(std::time::Duration::from_millis(5));
        ptrace(libc::PTRACE_INTERRUPT as _, pid, 0, 0)?;
        wait_trap(pid)?;
    }
    Err(err("no syscall gadget found at the interrupt stop"))
}

/// Execute one syscall in the traced thread: set registers, redirect RIP to
/// the syscall gadget (RIP-2 at a syscall-exit stop), single-step over it.
/// Returns rax.
fn exec_syscall(pid: i32, nr: u64, a: [u64; 6]) -> Result<i64> {
    let mut regs = get_regs(pid)?;
    regs.rip -= 2;
    regs.rax = nr;
    regs.rdi = a[0];
    regs.rsi = a[1];
    regs.rdx = a[2];
    regs.r10 = a[3];
    regs.r8 = a[4];
    regs.r9 = a[5];
    set_regs(pid, &regs)?;
    ptrace(libc::PTRACE_SINGLESTEP as _, pid, 0, 0)?;
    wait_trap(pid)?;
    let regs = get_regs(pid)?;
    Ok(regs.rax as i64)
}

/// Inject uffd creation + MISSING registration on `vmas` into the (stopped)
/// child `pid`. Returns the uffd fd number in the child's table.
pub fn inject_register_uffd(pid: i32, vmas: &[Vma]) -> Result<i32> {
    ptrace(libc::PTRACE_SEIZE as _, pid, 0, 0)?;
    let cleanup = |e: CasError| {
        let _ = ptrace(libc::PTRACE_DETACH as _, pid, 0, 0);
        e
    };
    let inner = || -> Result<i32> {
        ptrace(libc::PTRACE_INTERRUPT as _, pid, 0, 0)?;
        wait_trap(pid)?;
        find_syscall_gadget(pid)?;
        // Resume state AFTER gadget discovery (find_syscall_gadget may have
        // stepped the thread; the regs at the last stop are the ones to
        // restore before detach).
        let saved = get_regs(pid)?;
        // Scratch lives in a freshly injected anonymous page, never on the
        // child's stack (writing the child's stack tripped glibc's stack
        // protector — gate finding, run 9).
        let scratch = exec_syscall(
            pid,
            SYS_MMAP,
            [0, 4096, 0x3 /* PROT_READ|WRITE */, 0x22 /* MAP_PRIVATE|ANON */, -1i64 as u64, 0],
        )?;
        // mmap returns the page address, or -errno as an unsigned wrap
        if scratch < 0 {
            return Err(err(format!("injected mmap scratch failed ({scratch:#x})")));
        }
        let scratch = scratch as u64;

        poke(pid, scratch, b"/dev/userfaultfd\0")?;
        let fd = exec_syscall(pid, SYS_OPEN, [scratch, O_RDWR_CLOEXEC, 0, 0, 0, 0])?;
        if fd < 0 {
            return Err(err(format!(
                "injected open(/dev/userfaultfd) failed ({fd}) — needs the node \
                 accessible (chmod 0666), CAP_SYS_PTRACE, or vm.unprivileged_userfaultfd=1"
            )));
        }

        // USERFAULTFD_IOC_NEW takes the uffd flags (O_CLOEXEC), NOT the
        // api struct (6.17 fs/userfaultfd.c userfaultfd_dev_ioctl); the
        // API handshake is a separate UFFDIO_API on the returned fd.
        let uffd = exec_syscall(pid, SYS_IOCTL, [fd as u64, USERFAULTFD_IOC_NEW, 0o2000000, 0, 0, 0])?;
        if uffd < 0 {
            return Err(err(format!("injected USERFAULTFD_IOC_NEW failed ({uffd})")));
        }
        // uffdio_api { api: 0xAA, features: 0, ioctls: 0 } (in/out, 24 bytes)
        poke(pid, scratch + 64, &0xAAu64.to_ne_bytes())?;
        poke(pid, scratch + 72, &0u64.to_ne_bytes())?;
        poke(pid, scratch + 80, &0u64.to_ne_bytes())?;
        let r = exec_syscall(pid, SYS_IOCTL, [uffd as u64, UFFDIO_API, scratch + 64, 0, 0, 0])?;
        if r != 0 {
            return Err(err(format!("injected UFFDIO_API failed ({r})")));
        }
        let mut feats = [0u8; 8];
        peek(pid, scratch + 72, &mut feats)?;
        let feats = u64::from_ne_bytes(feats);
        if feats & UFFD_FEATURE_MISSING_SHMEM == 0 {
            return Err(err(format!(
                "kernel lacks UFFD_FEATURE_MISSING_SHMEM (features {feats:#x})"
            )));
        }

        for vma in vmas {
            // uffdio_register { range: {start, len}, mode: MISSING(1), ioctls: 0 }
            poke(pid, scratch + 96, &vma.start.to_ne_bytes())?;
            poke(pid, scratch + 104, &(vma.end - vma.start).to_ne_bytes())?;
            poke(pid, scratch + 112, &1u64.to_ne_bytes())?;
            poke(pid, scratch + 120, &0u64.to_ne_bytes())?;
            let r = exec_syscall(pid, SYS_IOCTL, [uffd as u64, UFFDIO_REGISTER, scratch + 96, 0, 0, 0])?;
            if r < 0 {
                return Err(err(format!(
                    "injected UFFDIO_REGISTER {:#x}+{:#x} failed ({r})",
                    vma.start,
                    vma.end - vma.start
                )));
            }
            let mut ioctls = [0u8; 8];
            peek(pid, scratch + 120, &mut ioctls)?;
            let ioctls = u64::from_ne_bytes(ioctls);
            if ioctls & 0b11000 != 0b11000 {
                return Err(err(format!(
                    "UFFDIO_COPY+ZEROPAGE unavailable on the range (ioctls {ioctls:#x})"
                )));
            }
        }

        set_regs(pid, &saved)?;
        Ok(uffd as i32)
    };
    match inner() {
        Ok(fd) => {
            ptrace(libc::PTRACE_DETACH as _, pid, 0, 0)?;
            Ok(fd)
        }
        Err(e) => Err(cleanup(e)),
    }
}

// -- chunk resolution (Phase 9.7) --------------------------------------------------

/// How clawback and the serve loop resolve a non-zero chunk hash to its
/// record body (8-byte length prefix ‖ page). Never fabricates: an
/// unresolvable chunk is an Err, and a fatal one. Implementations are
/// internally synchronized (`&self` throughout): the SharedChunks handle
/// is shared across the serve/prefetch/prefault threads with NO outer
/// mutex, so a fetching resolver's network time never serializes against
/// the fault path (the split-mutex follow-up — see FetchingChunks).
pub trait ChunkSource {
    fn chunk(&self, h: &Hash) -> Result<Vec<u8>>;
    /// p114: fill `buf` with the chunk's PAGE bytes (the 4096 B after the
    /// 8 B length prefix) — the serve loop's direct-fill form, skipping the
    /// per-page body Vec + copy. The default rides chunk(); LocalChunks
    /// preads straight into `buf`. `buf.len()` IS the page-size contract.
    fn page_into(&self, h: &Hash, buf: &mut [u8]) -> Result<()> {
        let v = self.chunk(h)?;
        if v.len() != 8 + buf.len() {
            return Err(err(format!("chunk {h}: stored length is not one page")));
        }
        buf.copy_from_slice(&v[8..]);
        Ok(())
    }
    /// A local-only warm read: the record body when the store already
    /// holds it, Ok(None) when it doesn't — never fetches. prefetch_hints'
    /// Phase-11 per-slot fallback rides this so the walk stays near-no-op
    /// and can never duplicate a concurrent fetch drive's GET.
    fn resolve_local(&self, h: &Hash) -> Result<Option<Vec<u8>>> {
        let _ = h;
        Ok(None)
    }
    /// The backing store. Phase 11's exit-time thint record is written and
    /// committed through the same handle that served — a second MemStore on
    /// the same root would append at a stale cursor and corrupt the pack.
    /// The returned guard derefs to the one writer; a fetching resolver's
    /// guard holds its state lock (the thint write serializes with
    /// concurrent adoptions).
    fn store_mut(&self) -> StoreMut<'_>;
    /// Phase 12 Track B: the scheduler-engaging bulk warm, ONE span per
    /// call — the driver (prefetch_drive) loops. Since the split-mutex
    /// follow-up a span's network GET runs OUTSIDE the resolver's state
    /// lock (see FetchingChunks): the fault path is only ever held up by a
    /// short plan/adopt/commit section, never by a span's wire time.
    /// `hints` restricts run starts to the hinted hashes' artifact indices
    /// (None = every missing record in artifact order);
    /// `min_span_records` floors one span's length in records (see
    /// FetchingChunks::prefetch_span for the merge/pad rules). Ok(None) =
    /// no fetch capability (LocalChunks — the caller's Phase-11 per-slot
    /// fallback owns that case); Ok(Some(_)) with spans = 0 = the worklist
    /// is fully warm, the drive is done.
    fn prefetch_runs(&self, min_span_records: usize, hints: Option<&[Hash]>) -> Result<Option<PrefetchStats>> {
        let _ = (min_span_records, hints);
        Ok(None)
    }
    fn page_cache_stats(&self) -> Option<(u64, u64)> {
        None
    }
}

/// The shared resolver: one Arc shared by the serve thread (per fault),
/// clawback (per page), the prefetch drive, the prefault thread, and the
/// exit-time thint write. There is NO outer mutex — implementations are
/// internally synchronized (see ChunkSource), so a fetching resolver's
/// network time never serializes against the fault path; the one
/// MemStore-writer rule is enforced inside each implementation.
pub type SharedChunks = Arc<dyn ChunkSource + Send + Sync>;

pub fn shared_chunks<C: ChunkSource + Send + Sync + 'static>(c: C) -> SharedChunks {
    Arc::new(c)
}

pub const FAMILY_PAGE_CACHE_PAGES: usize = 2048;
const PAGE_CACHE_SHARDS: usize = 64;

struct PageCacheChunks {
    inner: SharedChunks,
    shards: Vec<Mutex<HashMap<Hash, Arc<[u8]>>>>,
    shard_capacities: Vec<usize>,
    hits: AtomicU64,
    misses: AtomicU64,
}

pub fn cached_chunks(inner: SharedChunks, pages: usize) -> SharedChunks {
    if pages == 0 {
        return inner;
    }
    Arc::new(PageCacheChunks {
        inner,
        shards: (0..PAGE_CACHE_SHARDS)
            .map(|_| Mutex::new(HashMap::new()))
            .collect(),
        shard_capacities: (0..PAGE_CACHE_SHARDS)
            .map(|index| pages / PAGE_CACHE_SHARDS + usize::from(index < pages % PAGE_CACHE_SHARDS))
            .collect(),
        hits: AtomicU64::new(0),
        misses: AtomicU64::new(0),
    })
}

impl PageCacheChunks {
    fn shard_index(&self, hash: &Hash) -> usize {
        u64::from_le_bytes(hash.0[..8].try_into().expect("hash prefix")) as usize
            % self.shards.len()
    }

    fn shard(&self, hash: &Hash) -> &Mutex<HashMap<Hash, Arc<[u8]>>> {
        &self.shards[self.shard_index(hash)]
    }
}

impl ChunkSource for PageCacheChunks {
    fn chunk(&self, h: &Hash) -> Result<Vec<u8>> {
        self.inner.chunk(h)
    }

    fn page_into(&self, h: &Hash, buf: &mut [u8]) -> Result<()> {
        if buf.len() != PAGE_SIZE as usize {
            return self.inner.page_into(h, buf);
        }
        if let Some(page) = self.shard(h).lock().unwrap().get(h).cloned() {
            self.hits.fetch_add(1, Ordering::Relaxed);
            buf.copy_from_slice(&page);
            return Ok(());
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let mut page = vec![0u8; PAGE_SIZE as usize];
        self.inner.page_into(h, &mut page)?;
        buf.copy_from_slice(&page);
        let capacity = self.shard_capacities[self.shard_index(h)];
        if capacity == 0 {
            return Ok(());
        }
        let mut shard = self.shard(h).lock().unwrap();
        if shard.len() >= capacity && !shard.contains_key(h) {
            if let Some(evicted) = shard.keys().next().copied() {
                shard.remove(&evicted);
            }
        }
        shard.insert(*h, Arc::from(page));
        Ok(())
    }

    fn resolve_local(&self, h: &Hash) -> Result<Option<Vec<u8>>> {
        self.inner.resolve_local(h)
    }

    fn store_mut(&self) -> StoreMut<'_> {
        self.inner.store_mut()
    }

    fn prefetch_runs(&self, min_span_records: usize, hints: Option<&[Hash]>) -> Result<Option<PrefetchStats>> {
        self.inner.prefetch_runs(min_span_records, hints)
    }

    fn page_cache_stats(&self) -> Option<(u64, u64)> {
        Some((
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        ))
    }
}

/// Local store only — the Phase 9b behavior bit-for-bit. p114: the store
/// rides a RwLock, not a Mutex — every read path (fill, prefetch,
/// prefault, clawback) is `&self` on MemStore (pread + the tiered index's
/// own locking), so they run concurrently; only the exit-time thint write
/// takes the write side (the one-MemStore-writer rule).
pub struct LocalChunks {
    store: RwLock<MemStore>,
}

impl LocalChunks {
    pub fn new(store: MemStore) -> Self {
        Self {
            store: RwLock::new(store),
        }
    }
}

impl ChunkSource for LocalChunks {
    fn chunk(&self, h: &Hash) -> Result<Vec<u8>> {
        self.store.read().unwrap().read_record(CHUNK_TAG, h)
    }

    fn page_into(&self, h: &Hash, buf: &mut [u8]) -> Result<()> {
        self.store.read().unwrap().read_page_into(CHUNK_TAG, h, buf)
    }

    fn resolve_local(&self, h: &Hash) -> Result<Option<Vec<u8>>> {
        let g = self.store.read().unwrap();
        if g.contains(h) {
            return g.read_record(CHUNK_TAG, h).map(Some);
        }
        Ok(None)
    }

    fn store_mut(&self) -> StoreMut<'_> {
        StoreMut::Local(self.store.write().unwrap())
    }
}

/// Layered local resolver: the writable primary store (the child's sole
/// writer) plus read-only parent layers, nearest-first. Missing chunk
/// records fall through to the next layer; corruption and I/O errors never
/// do. Reads run concurrently (`RwLock::read` on the primary, plain shared
/// reads on the immutable parents); only the exit-time thint write takes
/// the primary write side (`store_mut`), so parent layers can never be
/// written through this handle.
pub struct LayeredLocalChunks {
    primary: RwLock<MemStore>,
    parents: Vec<MemStore>,
}

impl LayeredLocalChunks {
    /// `parents` must all be `MemStore::open_read_only` handles (nearest
    /// first after `primary`); a writable parent is refused.
    pub fn new(primary: MemStore, parents: Vec<MemStore>) -> Result<Self> {
        ensure_read_only_parent_layers(&parents)?;
        Ok(Self {
            primary: RwLock::new(primary),
            parents,
        })
    }

    pub fn parent_layer_count(&self) -> usize {
        self.parents.len()
    }
}

impl ChunkSource for LayeredLocalChunks {
    fn chunk(&self, h: &Hash) -> Result<Vec<u8>> {
        {
            let g = self.primary.read().unwrap();
            match g.read_record(CHUNK_TAG, h) {
                Ok(body) => return Ok(body),
                Err(CasError::Missing(_)) => {}
                Err(error) => return Err(error),
            }
        }
        for parent in &self.parents {
            match parent.read_record(CHUNK_TAG, h) {
                Ok(body) => return Ok(body),
                Err(CasError::Missing(_)) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(CasError::Missing(format!(
            "mem record missing: {}",
            hash_to_hex(h)
        )))
    }

    fn page_into(&self, h: &Hash, buf: &mut [u8]) -> Result<()> {
        {
            let g = self.primary.read().unwrap();
            match g.read_page_into(CHUNK_TAG, h, buf) {
                Ok(()) => return Ok(()),
                Err(CasError::Missing(_)) => {}
                Err(error) => return Err(error),
            }
        }
        for parent in &self.parents {
            match parent.read_page_into(CHUNK_TAG, h, buf) {
                Ok(()) => return Ok(()),
                Err(CasError::Missing(_)) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(CasError::Missing(format!(
            "mem record missing: {}",
            hash_to_hex(h)
        )))
    }

    fn resolve_local(&self, h: &Hash) -> Result<Option<Vec<u8>>> {
        {
            let g = self.primary.read().unwrap();
            if g.contains(h) {
                return g.read_record(CHUNK_TAG, h).map(Some);
            }
        }
        for parent in &self.parents {
            if parent.contains(h) {
                return parent.read_record(CHUNK_TAG, h).map(Some);
            }
        }
        Ok(None)
    }

    fn store_mut(&self) -> StoreMut<'_> {
        StoreMut::Local(self.primary.write().unwrap())
    }
}

/// What the fetching resolver moved (gate accounting); atomics so the CLI
/// can read them after the SharedChunks Arc has been shared with the serve
/// thread.
#[derive(Default)]
pub struct ServeFetchStats {
    pub batches: AtomicU64,
    pub records: AtomicU64,
    pub bytes: AtomicU64,
    pub retries: AtomicU64,
}

impl ServeFetchStats {
    pub fn snapshot(&self) -> (u64, u64, u64, u64) {
        (
            self.records.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
            self.batches.load(Ordering::Relaxed),
            self.retries.load(Ordering::Relaxed),
        )
    }
}

/// The default for `--prefetch-min-run` (Phase 12 Track B): 1019 records ×
/// 4126 B = 4,204,394 B, strictly past 4 MiB — dfdaemon's Task::download
/// skips its scheduler for range.length ≤ MIN_PIECE_LENGTH (4 MiB,
/// upstream v1.4.5 piece.rs:46, the 9.7 finding), so only spans past that
/// line engage P2P. (The strict arithmetic minimum is 1017 × 4126 B =
/// 4,196,142 B; 1019 carries two records of margin and is what the
/// Phase-12 spec freezes.)
pub const PREFETCH_MIN_RUN_DEFAULT: usize = 1019;

/// What the Track-B bulk warm moved (the serve's PREFETCH log line and the
/// gate's piece-amplification accounting): spans fetched, records adopted
/// (already-present padding records dedup-hit and do not count), the wire
/// bytes those records adopted, and the total wire bytes pulled.
/// bytes_fetched past bytes_adopted is exactly the padding — present
/// records fetched to complete a >4 MiB span; reported openly, per spec.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct PrefetchStats {
    pub spans: u64,
    pub records_adopted: u64,
    pub bytes_adopted: u64,
    pub bytes_fetched: u64,
}

impl PrefetchStats {
    pub fn add(&mut self, o: &Self) {
        self.spans += o.spans;
        self.records_adopted += o.records_adopted;
        self.bytes_adopted += o.bytes_adopted;
        self.bytes_fetched += o.bytes_fetched;
    }
}

/// The resolver's log sink behind its mutex (the sink is FnMut; held for
/// one line at a time).
type SharedLog = Mutex<Box<dyn FnMut(&str) + Send>>;

/// Local-first, fetch-on-miss: a miss fetches the maximal run of
/// consecutive-in-artifact-order missing records starting at the wanted
/// index (capped at `window`) from the remote 9.5 export artifact — one
/// ranged GET, every record frame + checksum + re-hash verified before
/// adoption (`memsnap::adopt`), then committed so a later warm serve is
/// fully local. A hash the manifest's chunk sequence doesn't name is an
/// error (the artifact can never hold it). Retries a failed GET at
/// +250 ms/+1 s/+4 s, then gives up — the serve dies and the guest stalls;
/// content is never fabricated. Phase 12 Track B adds the prefetch half:
/// `prefetch_runs` warms the store AHEAD of faults in ≥ 4 MiB spans (the
/// dfdaemon scheduler threshold) — see `prefetch_span`.
///
/// Locking (the split-mutex follow-up to the Phase-11/12 specs' recorded
/// risk): `inner` is the ONLY state lock and is held for short sections
/// only — presence checks, run/span planning, verified adoption, commit,
/// stats, the PrefetchWalk cursor. The network GET runs with NO lock held,
/// so a fault's fill never queues behind a prefetch span's >4 MiB GET
/// (the head-of-line Gate 12 measured). Duplicate suppression: a planned
/// span's artifact range is registered in `inflight` under the lock; a
/// later planner whose span overlaps an in-flight range (or that wants an
/// in-flight record) waits on the condvar instead of issuing a duplicate
/// GET. Non-overlapping spans fetch concurrently — unbounded by design:
/// every GET is an independent curl subprocess, dfdaemon coalesces piece
/// fetches server-side, and in practice there are exactly two fetchers
/// (the fault path and one prefetch drive). A finisher (success or
/// failure) removes its range and notify_all()s; woken threads re-plan —
/// the first misser's fetch lands its records local for the waiter, a
/// failed fetcher leaves its waiters to their own bounded-retry fetch
/// (no deadlock, no infinite wait). The store keeps exactly one writer:
/// all adoption/commits serialize on `inner`.
pub struct FetchingChunks<S: RangeSource> {
    inner: Arc<(Mutex<FetchState>, Condvar)>,
    source: S,
    artifact: String,
    /// Artifact layout (immutable after construction): record i sits at
    /// the chunk area's base + Σ lens[..i] (dense in both the v1 and v2
    /// artifact layouts); index maps hash → record position.
    order: Vec<Hash>,
    index: HashMap<Hash, usize>,
    area: ChunkArea,
    window: usize,
    stats: Arc<ServeFetchStats>,
    /// Mutex only because the sink is FnMut; held for one line at a time.
    log: SharedLog,
}

/// The lock-protected half of FetchingChunks (see the struct doc): the one
/// MemStore writer, the prefetch walk, and the in-flight fetch registry.
/// `inflight` holds the half-open artifact record ranges `[start, end)`
/// currently being fetched (ranges are registered at plan time, so no two
/// in-flight spans ever overlap). pub only because `StoreMut`'s fetching
/// arm carries its guard — the fields never are.
#[doc(hidden)]
pub struct FetchState {
    store: MemStore,
    inflight: HashSet<(usize, usize)>,
    /// The current prefetch drive's walk, built by the first prefetch_runs
    /// call of a drive and rebuilt whenever the hint set changes (one
    /// drive at a time; a new worklist restarts the walk).
    prefetch_walk: Option<PrefetchWalk>,
}

/// One fetch attempt's in-flight registration. `finish` removes the range
/// and wakes every waiter — on success AND on failure (a waiter re-plans:
/// the landed records are local now, or the failed range is free for its
/// own bounded-retry fetch). Dropping without `finish` still removes the
/// range (a panic must never wedge the waiters).
struct Inflight {
    inner: Arc<(Mutex<FetchState>, Condvar)>,
    range: Option<(usize, usize)>,
}

impl Inflight {
    fn finish(mut self) {
        self.take();
    }

    fn take(&mut self) {
        if let Some(r) = self.range.take() {
            self.inner.0.lock().unwrap().inflight.remove(&r);
            self.inner.1.notify_all();
        }
    }
}

impl Drop for Inflight {
    fn drop(&mut self) {
        self.take();
    }
}

/// One prefetch drive's walk state (FetchingChunks::prefetch_span).
struct PrefetchWalk {
    /// The hint set the candidates were built from (None = unconditional).
    key: Option<Vec<Hash>>,
    /// Sorted artifact indices the drive may START runs at.
    candidates: Vec<usize>,
    /// Cursor into candidates — everything before it is warm or adopted.
    pos: usize,
}

impl<S: RangeSource> FetchingChunks<S> {
    /// `store` must already hold the manifest + tail (pre-warm via
    /// `memsnap::fetch_prefix`); `area` is that call's chunk area (the
    /// artifact's record layout, v1 or v2). `window` is clamped to ≥ 1.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: MemStore,
        source: S,
        artifact: String,
        m: &Manifest,
        area: ChunkArea,
        window: usize,
        stats: Arc<ServeFetchStats>,
        log: Box<dyn FnMut(&str) + Send>,
    ) -> Self {
        let order = distinct_chunk_order(m);
        debug_assert_eq!(area.len(), order.len(), "chunk area / manifest mismatch");
        let index = order.iter().enumerate().map(|(i, h)| (*h, i)).collect();
        Self {
            inner: Arc::new((
                Mutex::new(FetchState {
                    store,
                    inflight: HashSet::new(),
                    prefetch_walk: None,
                }),
                Condvar::new(),
            )),
            source,
            artifact,
            order,
            index,
            area,
            window: window.max(1),
            stats,
            log: Mutex::new(log),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FetchState> {
        self.inner.0.lock().unwrap()
    }

    fn condvar(&self) -> &Condvar {
        &self.inner.1
    }

    fn get_range_retry(&self, off: u64, len: u64) -> Result<Vec<u8>> {
        let mut delays = [250u64, 1000, 4000].into_iter();
        loop {
            match self.source.get_range(&self.artifact, off, len) {
                Ok(b) => return Ok(b),
                Err(e) => match delays.next() {
                    Some(d) => {
                        self.stats.retries.fetch_add(1, Ordering::Relaxed);
                        (self.log.lock().unwrap())(&format!(
                            "fetch retry off={off} len={len} in {d}ms: {e}"
                        ));
                        std::thread::sleep(std::time::Duration::from_millis(d));
                    }
                    None => return Err(e),
                },
            }
        }
    }

    /// Phase 12 Track B (spec Design items 5-6): build and fetch ONE span
    /// of the prefetch worklist. Span building over the walk's candidates
    /// (hinted artifact indices sorted ascending, or the whole artifact
    /// order without hints):
    /// - a run starts at the first still-missing candidate from the cursor
    ///   and extends over every consecutive still-missing artifact record,
    ///   hinted or not (the Phase-11 coalescing parity), stopping at a
    ///   present record or the artifact end;
    /// - a run shorter than `min_span` is padded forward to exactly
    ///   `min_span` records, riding already-present records — they complete
    ///   the GET span (the piece-cache warming the whole mechanism exists
    ///   for) and dedup-hit on adopt; a pad landing inside a later missing
    ///   run completes that run (merge: one GET, never a split run);
    /// - a trailing run that cannot reach `min_span` even at the artifact
    ///   end is fetched as-is (sub-threshold: dfdaemon stays back-to-source
    ///   for it — the 9.7 finding the gate asserts rather than hides).
    ///
    /// The span rides one ranged GET through get_range_retry (the miss
    /// path's bounded-retry-then-loud-death semantics, P5) with NO lock
    /// held — the plan and the adopt+commit are the only locked sections
    /// (the split-mutex follow-up: a prefetch span's wire time never blocks
    /// the fault path). Every record — padding included — is frame +
    /// checksum + re-hash verified by `adopt` before the per-span commit.
    /// A span whose planned range overlaps an in-flight fetch waits on the
    /// condvar and re-plans (duplicate suppression); a span that turns out
    /// fully warm after a wait still advances the cursor and reports
    /// spans = 0. Moves count into ServeFetchStats like the miss path's
    /// batches, so FETCHED stays "everything the resolver moved". spans = 0
    /// in the return means the worklist is fully warm.
    fn prefetch_span(&self, min_span: usize) -> Result<PrefetchStats> {
        let total = self.order.len();
        // Plan (locked): pick the span [start, end), register it in-flight,
        // learn the cursor position it will advance to. Re-plans after a
        // condvar wait until the worklist is warm or a free span exists.
        let (start, end, next_pos) = {
            let mut g = self.lock();
            loop {
                // Disjoint field borrows of the state (walk cursor vs store
                // vs registry) need one reborrow past the guard's Deref.
                enum Plan {
                    Warm,
                    Wait,
                    Span(usize, usize, usize),
                }
                let plan = 'plan: {
                    let st = &mut *g;
                    let walk = st
                        .prefetch_walk
                        .as_mut()
                        .expect("prefetch_runs builds the walk first");
                    while walk.pos < walk.candidates.len()
                        && st.store.contains(&self.order[walk.candidates[walk.pos]])
                    {
                        walk.pos += 1;
                    }
                    let Some(&start) = walk.candidates.get(walk.pos) else {
                        break 'plan Plan::Warm;
                    };
                    let mut end = start + 1;
                    while end < total && !st.store.contains(&self.order[end]) {
                        end += 1;
                    }
                    if end - start < min_span && start + min_span <= total {
                        end = start + min_span;
                        // The pad may land inside a later missing run: complete it.
                        while end < total && !st.store.contains(&self.order[end]) {
                            end += 1;
                        }
                    }
                    if st.inflight.iter().any(|&(s, e)| s < end && start < e) {
                        break 'plan Plan::Wait;
                    }
                    let mut next_pos = walk.pos;
                    while next_pos < walk.candidates.len() && walk.candidates[next_pos] < end {
                        next_pos += 1;
                    }
                    Plan::Span(start, end, next_pos)
                };
                match plan {
                    Plan::Warm => return Ok(PrefetchStats::default()), // the driver's done signal
                    Plan::Wait => {
                        // A concurrent fetch owns part of this span: wait
                        // for it to land (or fail), then re-plan.
                        g = self.condvar().wait(g).unwrap();
                        continue;
                    }
                    Plan::Span(start, end, next_pos) => {
                        g.inflight.insert((start, end));
                        break (start, end, next_pos);
                    }
                }
            }
        };
        let guard = Inflight {
            inner: Arc::clone(&self.inner),
            range: Some((start, end)),
        };
        // Artifact offsets are dense prefix sums in both layouts (spec
        // 9.5 / Phase 20 §20-S2), as in the miss path.
        let (off, len) = self.area.run(start, end - start);
        // The network half runs unlocked — concurrent fault fills and
        // non-overlapping fetches proceed against the state lock meanwhile.
        let bytes = self.get_range_retry(off, len)?;
        if bytes.len() as u64 != len {
            return Err(err(format!(
                "prefetch span off={off}: got {} bytes, want {len}",
                bytes.len()
            )));
        }
        // Adopt + commit (locked): everything fetched is verified by adopt
        // before it lands; records a concurrent fetcher adopted while this
        // GET was on the wire dedup-hit like any present padding.
        let mut stats = PrefetchStats::default();
        {
            let mut g = self.lock();
            let mut newly = 0u64;
            let mut pos = 0usize;
            for (rec, h) in self.order[start..end].iter().enumerate() {
                let present = g.store.contains(h);
                let rlen = self.area.record_len(start + rec) as usize;
                adopt(&bytes[pos..pos + rlen], h, CHUNK_TAG, &mut g.store)?;
                if !present {
                    newly += 1;
                    stats.bytes_adopted += rlen as u64;
                }
                pos += rlen;
            }
            g.store.commit()?;
            g.prefetch_walk.as_mut().expect("built above").pos = next_pos;
            stats.records_adopted = newly;
        }
        guard.finish();
        stats.spans = 1;
        stats.bytes_fetched = len;
        self.stats.records.fetch_add(stats.records_adopted, Ordering::Relaxed);
        self.stats.bytes.fetch_add(len, Ordering::Relaxed);
        self.stats.batches.fetch_add(1, Ordering::Relaxed);
        (self.log.lock().unwrap())(&format!(
            "prefetch span off={off} records={} bytes={len}",
            end - start
        ));
        Ok(stats)
    }

    /// The miss path: resolve one chunk hash to its record body, fetching
    /// the maximal missing run it heads when absent. The network GET runs
    /// unlocked between the plan and the verified adopt+commit (the
    /// split-mutex shape — see the struct doc); a second misser of an
    /// in-flight record waits on the condvar and re-plans rather than
    /// issuing a duplicate GET, and a failed fetcher wakes its waiters to
    /// their own bounded-retry fetch.
    fn resolve_one(&self, h: &Hash) -> Result<Vec<u8>> {
        // Plan (locked): the local fast path, else the missing run
        // [start, start+n) this miss heads, registered in-flight. A record
        // another thread is already fetching (or a run that would overlap
        // an in-flight span) waits on the condvar and re-plans.
        let (start, n) = {
            let mut g = self.lock();
            loop {
                if g.store.contains(h) {
                    return g.store.read_record(CHUNK_TAG, h);
                }
                let Some(&start) = self.index.get(h) else {
                    return Err(err(format!(
                        "chunk {h}: not in the artifact's chunk sequence"
                    )));
                };
                let mut n = 0usize;
                while n < self.window {
                    match self.order.get(start + n) {
                        Some(h2) if !g.store.contains(h2) => n += 1,
                        _ => break,
                    }
                }
                if g.inflight.iter().any(|&(s, e)| s < start + n && start < e) {
                    // A concurrent fetch owns this record (or part of the
                    // planned run): wait for it to land or fail, re-plan.
                    g = self.condvar().wait(g).unwrap();
                    continue;
                }
                g.inflight.insert((start, start + n));
                break (start, n);
            }
        };
        let guard = Inflight {
            inner: Arc::clone(&self.inner),
            range: Some((start, start + n)),
        };
        let (off, len) = self.area.run(start, n);
        // The network half runs unlocked.
        let bytes = self.get_range_retry(off, len)?;
        if bytes.len() as u64 != len {
            return Err(err(format!(
                "fetch batch off={off}: got {} bytes, want {len}",
                bytes.len()
            )));
        }
        // Adopt + commit (locked): verify frame + checksum + re-hash before
        // anything lands (P5); commit ordering stays fsync mem.pack →
        // IndexMem flush → fsync meta.log (P3) under the one writer.
        {
            let mut g = self.lock();
            let mut pos = 0usize;
            for (i, h2) in self.order[start..start + n].iter().enumerate() {
                let rlen = self.area.record_len(start + i) as usize;
                if g.store.contains(h2) {
                    // A concurrent fetch adopted it while this GET was on
                    // the wire — the dedup win, not a double store.
                    pos += rlen;
                    continue;
                }
                adopt(
                    &bytes[pos..pos + rlen],
                    h2,
                    CHUNK_TAG,
                    &mut g.store,
                )?;
                self.stats.records.fetch_add(1, Ordering::Relaxed);
                pos += rlen;
            }
            g.store.commit()?;
        }
        guard.finish();
        self.stats.batches.fetch_add(1, Ordering::Relaxed);
        self.stats.bytes.fetch_add(len, Ordering::Relaxed);
        (self.log.lock().unwrap())(&format!("fetch batch off={off} records={n} bytes={len}"));
        self.lock().store.read_record(CHUNK_TAG, h)
    }
}

impl<S: RangeSource> ChunkSource for FetchingChunks<S> {
    fn chunk(&self, h: &Hash) -> Result<Vec<u8>> {
        self.resolve_one(h)
    }

    fn resolve_local(&self, h: &Hash) -> Result<Option<Vec<u8>>> {
        let g = self.lock();
        if g.store.contains(h) {
            return g.store.read_record(CHUNK_TAG, h).map(Some);
        }
        Ok(None)
    }

    fn prefetch_runs(&self, min_span_records: usize, hints: Option<&[Hash]>) -> Result<Option<PrefetchStats>> {
        // Clamped to the artifact length so `start + min_span` below can
        // neither overflow nor overshoot in the floor comparison.
        let min_span = min_span_records.max(1).min(self.order.len().max(1));
        // (Re)build the walk when the hint set changes: hinted hashes map
        // to artifact indices through the miss path's index (a hash the
        // chunk sequence doesn't name is dropped — prefetch_hints filters
        // the zero chunk, and load_thint pins every hinted hash to this
        // manifest, so a foreign hash cannot arrive).
        {
            let mut g = self.lock();
            let stale = match &g.prefetch_walk {
                Some(w) => w.key.as_deref() != hints,
                None => true,
            };
            if stale {
                let mut candidates: Vec<usize> = match hints {
                    Some(hs) => hs.iter().filter_map(|h| self.index.get(h).copied()).collect(),
                    None => (0..self.order.len()).collect(),
                };
                candidates.sort_unstable();
                candidates.dedup();
                g.prefetch_walk = Some(PrefetchWalk {
                    key: hints.map(|hs| hs.to_vec()),
                    candidates,
                    pos: 0,
                });
            }
        }
        Ok(Some(self.prefetch_span(min_span)?))
    }

    fn store_mut(&self) -> StoreMut<'_> {
        StoreMut::Fetching(self.lock())
    }
}

/// The store handle `ChunkSource::store_mut` hands out: it dereferences to
/// the one MemStore writer, so the exit-time thint write + commit
/// serializes with concurrent adoptions (split-mutex follow-up — the
/// one-writer rule is unchanged; the fetching arm holds the resolver's
/// state lock for the guard's lifetime).
pub enum StoreMut<'a> {
    /// LocalChunks/LayeredLocalChunks: the write side of the primary
    /// store's RwLock (p114; reads are shared — fill/prefetch/prefault/
    /// clawback no longer serialize). On a layered resolver this is the
    /// writable child only; the parent layers stay read-only.
    Local(std::sync::RwLockWriteGuard<'a, MemStore>),
    /// FetchingChunks: a guard on the resolver's state lock.
    Fetching(std::sync::MutexGuard<'a, FetchState>),
}

impl std::ops::Deref for StoreMut<'_> {
    type Target = MemStore;
    fn deref(&self) -> &MemStore {
        match self {
            StoreMut::Local(g) => g,
            StoreMut::Fetching(g) => &g.store,
        }
    }
}

impl std::ops::DerefMut for StoreMut<'_> {
    fn deref_mut(&mut self) -> &mut MemStore {
        match self {
            StoreMut::Local(g) => g,
            StoreMut::Fetching(g) => &mut g.store,
        }
    }
}

// -- touched-set (Phase 11 Design item 4) --------------------------------------

/// The serve's touched-set: one slot bitmap per manifest block, bit i set
/// when slot i is served via UFFDIO_COPY. Bits land at fault-resolution
/// time, before the copy attempt, so EEXIST skips still count (the page is
/// populated either way), and every slot of a readahead extent is marked,
/// copied or not (a partial copy stops at an already-present page — that
/// slot's fault never fires, so the resolution was its only record).
/// Zero-served slots are never marked: there is nothing to prefetch for
/// them, and the zero chunk is not in the export artifact's chunk
/// sequence (a hinted fetch of it would fail loudly).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TouchedSet {
    pages: Vec<usize>,
    bits: Vec<Vec<u8>>,
}

impl TouchedSet {
    /// Sized to the manifest: one ceil(page_count/8) bitmap per block.
    pub fn new(m: &Manifest) -> Self {
        let pages: Vec<usize> = m.blocks.iter().map(|b| b.page_hashes.len()).collect();
        let bits = pages.iter().map(|p| vec![0u8; p.div_ceil(8)]).collect();
        Self { pages, bits }
    }

    pub fn mark(&mut self, block: usize, slot: usize) {
        if slot < self.pages[block] {
            self.bits[block][slot / 8] |= 1 << (slot % 8);
        }
    }

    /// Mark a slot in the Firecracker manifest's cumulative page space
    /// (fc_slot_hash's arithmetic: block bases are the running page counts).
    pub fn mark_linear(&mut self, slot: u64) {
        let mut base = 0u64;
        for (b, pages) in self.pages.iter().enumerate() {
            if slot < base + *pages as u64 {
                self.mark(b, (slot - base) as usize);
                return;
            }
            base += *pages as u64;
        }
    }

    pub fn is_set(&self, block: usize, slot: usize) -> bool {
        slot < self.pages[block] && self.bits[block][slot / 8] >> (slot % 8) & 1 == 1
    }

    /// Set bits across all blocks (the gate's hint-size accounting).
    pub fn count(&self) -> u64 {
        self.bits
            .iter()
            .flatten()
            .map(|b| b.count_ones() as u64)
            .sum()
    }

    /// The per-block bitmaps, in manifest block order (encode_thint's input).
    pub fn bitmaps(&self) -> &[Vec<u8>] {
        &self.bits
    }
}

/// Encode the touched-set as a `thint` record and append + commit it through
/// the serve's own store handle (ChunkSource::store_mut — the only writer),
/// returning the record hash the CLI prints as `TOUCHED <hex>`.
pub fn write_thint(chunks: &SharedChunks, m: &Manifest, manifest: &Hash, touched: &TouchedSet) -> Result<Hash> {
    let body = encode_thint(manifest, m, touched.bitmaps())?;
    let mut g = chunks.store_mut();
    // p70: sibling serves on one store append concurrently — serialize and
    // resync the epoch (the stale-cursor class; MemStore::begin_append_epoch).
    let _epoch = g.begin_append_epoch()?;
    let h = g.write_record(THINT_TAG, &body)?;
    g.commit()?;
    Ok(h)
}

// -- clawback ----------------------------------------------------------------------

/// Fix up pages QEMU's machine init populated before registration: any
/// present page whose content differs from its manifest chunk (or from
/// zeros for a zero slot) is overwritten through `map` (our own,
/// unregistered MAP_SHARED view of the child's memfd). Returns the number
/// of rewritten pages.
pub fn clawback(
    map: &mut [u8],
    blk: &crate::memsnap::BlockManifest,
    chunks: &SharedChunks,
) -> Result<u64> {
    if map.len() != blk.used_length as usize {
        return Err(err(format!(
            "memfd mapping {} bytes != used_length {}",
            map.len(),
            blk.used_length
        )));
    }
    let zero = zero_chunk_hash();
    let npages = map.len() / PAGE_SIZE as usize;
    let mut present = vec![0u8; npages];
    let r = unsafe {
        libc::mincore(
            map.as_mut_ptr() as *mut libc::c_void,
            map.len(),
            present.as_mut_ptr(),
        )
    };
    if r != 0 {
        return Err(err(format!(
            "mincore: {}",
            std::io::Error::last_os_error()
        )));
    }
    let mut fixed = 0u64;
    let zeros = [0u8; PAGE_SIZE as usize];
    for (slot, h) in blk.page_hashes.iter().enumerate() {
        if present[slot] & 1 == 0 {
            continue;
        }
        let off = slot * PAGE_SIZE as usize;
        if *h == zero {
            if map[off..off + PAGE_SIZE as usize] != zeros {
                map[off..off + PAGE_SIZE as usize].copy_from_slice(&zeros);
                fixed += 1;
            }
            continue;
        }
        let chunk = chunks.chunk(h)?;
        if chunk.len() != 8 + PAGE_SIZE as usize {
            return Err(err(format!("chunk {h}: stored length is not one page")));
        }
        let want = &chunk[8..];
        if map[off..off + PAGE_SIZE as usize] != *want {
            map[off..off + PAGE_SIZE as usize].copy_from_slice(want);
            fixed += 1;
        }
    }
    Ok(fixed)
}

// -- serve loop ----------------------------------------------------------------------

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct ServeStats {
    pub faults: u64,
    pub pages_served: u64,
    pub bytes_served: u64,
    /// UFFDIO fills issued (Phase 11 readahead): a per-page fill counts as
    /// an extent of 1, so faults == extents under `--readahead 0`.
    pub extents_served: u64,
}

/// Duplicate a fd out of a (traced) child: userfaultfd fds do not support
/// reopen via /proc/<pid>/fd (ENXIO — anon-inode without .open), so the
/// manager's copy comes from pidfd_getfd (5.6+; needs ptrace access, which
/// the serve process has as the child's parent).
pub fn dup_child_fd(pid: i32, fd: i32) -> Result<RawFd> {
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    if pidfd < 0 {
        return Err(err(format!(
            "pidfd_open({pid}): {}",
            std::io::Error::last_os_error()
        )));
    }
    let newfd = unsafe { libc::syscall(libc::SYS_pidfd_getfd, pidfd, fd, 0) } as i32;
    let e = std::io::Error::last_os_error();
    unsafe { libc::close(pidfd) };
    if newfd < 0 {
        return Err(err(format!("pidfd_getfd({fd}) from pid {pid}: {e}")));
    }
    Ok(newfd)
}

fn ioctl_full(fd: RawFd, req: u64, arg: usize) -> std::io::Result<i64> {
    let r = unsafe { libc::ioctl(fd, req as libc::c_ulong, arg) };
    if r == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(r as i64)
}

/// One extent-fill ioctl under the kernel's partial-fill convention
/// (fs/userfaultfd.c userfaultfd_copy/zeropage): the ioctl returns 0 only
/// when the WHOLE requested range was filled; a short fill — the run
/// stopped at an already-populated page — comes back as EAGAIN with the
/// out-field holding the bytes filled. EEXIST means the first page was
/// already present (nothing filled — skip, as today per page). An EAGAIN
/// with a non-positive out-field is the mmap_changing race (a concurrent
/// munmap/mremap of a registered VMA): nothing was filled and the fault
/// still pends, so retry a few times before failing loud. `attempt`
/// issues the ioctl once and reports (result, out-field). Returns
/// Some(pages filled) or None on EEXIST. pub(crate): the FC serve's
/// fill_extent runs the same protocol over its typed request structs.
pub(crate) fn fill_extent_ioctl(
    run: usize,
    mut attempt: impl FnMut() -> (std::io::Result<i64>, i64),
) -> std::io::Result<Option<u64>> {
    let mut retries = 0u32;
    loop {
        let (r, done) = attempt();
        match r {
            Ok(_) => return Ok(Some(run as u64)),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => return Ok(None),
            Err(e) if e.raw_os_error() == Some(libc::EAGAIN) && done > 0 => {
                // Partial fill: the tail past the stop is populated (its
                // faults never fire); anything still missing re-faults and
                // is re-served — correctness is kernel-guaranteed.
                return Ok(Some(done as u64 / PAGE_SIZE));
            }
            Err(e) if e.raw_os_error() == Some(libc::EAGAIN) && retries < 3 => {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Phase 11 Design item 5: the readahead run from a faulting slot —
/// contiguous same-class (non-zero / zero) slots starting at `slot`,
/// capped at `readahead` pages (0 = exactly the faulting page, the 9b
/// per-page behavior), and never crossing the block's slot count or the
/// VMA's end. Pure: the unit tests pin the run arithmetic here.
pub fn slot_run(blk: &BlockManifest, vma: &Vma, slot: usize, readahead: usize) -> usize {
    let zero = zero_chunk_hash();
    let class = blk.page_hashes[slot] != zero; // true = copy-class
    let cap = readahead.max(1);
    // Exclusive slot bound: one past the last slot the VMA maps.
    let vma_end_slot = (vma.file_off + (vma.end - vma.start)) / PAGE_SIZE;
    let limit = (vma_end_slot as usize).min(blk.page_hashes.len());
    let mut n = 1;
    while n < cap && slot + n < limit && (blk.page_hashes[slot + n] != zero) == class {
        n += 1;
    }
    n
}

/// Phase 11 serve-loop knobs (Design items 4+5).
#[derive(Default)]
pub struct ServeLoopOpts {
    /// Fill-extent cap in pages; 0 = per-page fills (the 9b behavior
    /// bit-for-bit).
    pub readahead: usize,
    /// The touched-set recorder plus the served block's index in the
    /// manifest (its bitmaps are per manifest block); None disables
    /// recording. Shared: the serve loop can outlive its owner (the uffd
    /// read need not observe the child's exit), so the set rides an Arc.
    pub touched: Option<(Arc<Mutex<TouchedSet>>, usize)>,
    /// Live stats snapshot (Gate 11 finding): the uffd read does NOT
    /// observe the child's exit, so the loop can never be joined for its
    /// return value — without a live snapshot the CLI's exit SERVED line
    /// printed zeros while the real counters died with the abandoned
    /// thread (the 9b/9.7 gates only ever grepped the periodic progress
    /// lines). With Some, the loop publishes its current ServeStats after
    /// every fault (one lock per fault — the loop already locks the
    /// touched set per fault and the chunk source per page); the owner
    /// reads the snapshot once the child is gone. The blocking read is
    /// unchanged — a stop-flag/poll design was tried and rejected: poll()
    /// on a uffd reports POLLERR promptly (never waits), and a
    /// nonblocking sleep tick taxes every trickle fault (Gate 11 warmup:
    /// cont->verify 111 ms -> 9,695 ms).
    pub live_stats: Option<Arc<Mutex<ServeStats>>>,
}

/// Serve uffd events until EOF (child exit). A missing or malformed chunk
/// is fatal (never fabricate page content). Each fault fills an extent:
/// contiguous same-class slots from the faulting slot (one page under
/// `readahead 0`), resolved through the ChunkSource per slot — the first
/// miss's coalesced fetch already covers much of the run (artifact order ≈
/// slot order) — then ONE UFFDIO_COPY / UFFDIO_ZEROPAGE for the whole run.
/// Kernel extent semantics: a short out-field is a partial fill (the run
/// stopped at an already-populated page — that page stays, its fault never
/// fires; anything still missing re-faults and is re-served), EEXIST = the
/// whole extent is present → skip, as today per page.
pub fn serve_loop_ext(
    uffd: RawFd,
    vmas: &[Vma],
    blk: &crate::memsnap::BlockManifest,
    chunks: &SharedChunks,
    opts: &ServeLoopOpts,
    log: &mut dyn FnMut(&str),
) -> Result<ServeStats> {
    let zero = zero_chunk_hash();
    let mut stats = ServeStats::default();
    let mut msg = [0u8; 32];
    let mut next_log = 64u64;
    let mut f = unsafe { std::fs::File::from_raw_fd(uffd) };
    loop {
        match f.read_exact(&mut msg) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(CasError::Io(e)),
        }
        if msg[0] != UFFD_EVENT_PAGEFAULT {
            log(&format!("uffd event {:#x} (ignored)", msg[0]));
            continue;
        }
        stats.faults += 1;
        let addr = u64::from_ne_bytes(msg[16..24].try_into().unwrap()) & !(PAGE_SIZE - 1);
        let Some(vma) = vmas.iter().find(|v| addr >= v.start && addr < v.end) else {
            return Err(err(format!("fault at {addr:#x} outside every registered VMA")));
        };
        let slot = ((vma.file_off + (addr - vma.start)) / PAGE_SIZE) as usize;
        let Some(h) = blk.page_hashes.get(slot) else {
            return Err(err(format!("fault slot {slot} past manifest block")));
        };
        let run = slot_run(blk, vma, slot, opts.readahead);

        if *h == zero {
            // uffdio_zeropage { range: {addr, len}, mode: 0, zeropage: 0 }
            let mut req = [0u8; 32];
            req[0..8].copy_from_slice(&addr.to_ne_bytes());
            req[8..16].copy_from_slice(&(run as u64 * PAGE_SIZE).to_ne_bytes());
            match fill_extent_ioctl(run, || {
                let r = ioctl_full(uffd, UFFDIO_ZEROPAGE, req.as_mut_ptr() as usize);
                (r, i64::from_ne_bytes(req[24..32].try_into().unwrap()))
            })
            .map_err(|e| err(format!("UFFDIO_ZEROPAGE {addr:#x}: {e}")))?
            {
                Some(pages) => {
                    stats.pages_served += pages;
                    stats.bytes_served += pages * PAGE_SIZE;
                    stats.extents_served += 1;
                }
                None => continue, // EEXIST: the whole extent is already present
            }
        } else {
            // Touched bits land at resolution, before the copy attempt, so
            // an EEXIST skip still counts — for every slot of the extent.
            if let Some((t, bi)) = &opts.touched {
                let mut t = t.lock().unwrap();
                for s in slot..slot + run {
                    t.mark(*bi, s);
                }
            }
            let mut payload = vec![0u8; run * PAGE_SIZE as usize];
            for (i, h) in blk.page_hashes[slot..slot + run].iter().enumerate() {
                // p114: the page bytes land directly in the payload slice —
                // no per-page body Vec, no extra copy.
                chunks
                    .page_into(h, &mut payload[i * PAGE_SIZE as usize..(i + 1) * PAGE_SIZE as usize])?;
            }
            // uffdio_copy { dst, src, len, mode: 0, copy: 0 }
            let mut req = [0u8; 40];
            req[0..8].copy_from_slice(&addr.to_ne_bytes());
            req[8..16].copy_from_slice(&(payload.as_ptr() as u64).to_ne_bytes());
            req[16..24].copy_from_slice(&(run as u64 * PAGE_SIZE).to_ne_bytes());
            match fill_extent_ioctl(run, || {
                let r = ioctl_full(uffd, UFFDIO_COPY, req.as_mut_ptr() as usize);
                (r, i64::from_ne_bytes(req[32..40].try_into().unwrap()))
            })
            .map_err(|e| err(format!("UFFDIO_COPY {addr:#x}: {e}")))?
            {
                Some(pages) => {
                    stats.pages_served += pages;
                    stats.bytes_served += pages * PAGE_SIZE;
                    stats.extents_served += 1;
                }
                None => continue, // EEXIST: the whole extent is already present
            }
        }
        if let Some(live) = &opts.live_stats {
            *live.lock().unwrap() = stats.clone();
        }
        if stats.pages_served >= next_log {
            log(&format!(
                "served pages={} bytes={}",
                stats.pages_served, stats.bytes_served
            ));
            next_log = stats.pages_served + 64;
        }
    }
    // Do not close the fd on exit path semantics: the child is gone.
    std::mem::forget(f);
    log(&format!(
        "done pages={} bytes={}",
        stats.pages_served, stats.bytes_served
    ));
    Ok(stats)
}

/// The original one-page-per-fault form (the 9b behavior bit-for-bit);
/// `serve_child` rides `serve_loop_ext` with the CLI's `--readahead`.
pub fn serve_loop(
    uffd: RawFd,
    vmas: &[Vma],
    blk: &crate::memsnap::BlockManifest,
    chunks: &SharedChunks,
    log: &mut dyn FnMut(&str),
) -> Result<ServeStats> {
    serve_loop_ext(uffd, vmas, blk, chunks, &ServeLoopOpts::default(), log)
}

// -- hint prefetch / prefault (Phase 11 Design item 4; Phase 12 Track B) --------

/// Phase 12 Track B: drive one prefetch worklist to completion, one span
/// per prefetch_runs call. Since the split-mutex follow-up a span's GET
/// runs outside the resolver's state lock, so the drive no longer holds
/// the fault path behind network time at all — only short plan/adopt/
/// commit sections serialize. `hints` restricts the warm to the hinted
/// hashes' artifact indices; None warms every missing record in artifact
/// order. Ok(None) = the resolver has no fetch capability (LocalChunks —
/// the caller's Phase-11 per-slot fallback owns that case; nothing was
/// fetched and no PREFETCH line was logged).
pub fn prefetch_drive(
    chunks: &SharedChunks,
    min_span_records: usize,
    hints: Option<&[Hash]>,
    log: &mut dyn FnMut(&str),
) -> Result<Option<PrefetchStats>> {
    let mut total: Option<PrefetchStats> = None;
    loop {
        let step = chunks.prefetch_runs(min_span_records, hints)?;
        let Some(step) = step else {
            return Ok(None);
        };
        let acc = total.get_or_insert_with(PrefetchStats::default);
        acc.add(&step);
        if step.spans == 0 {
            break;
        }
    }
    let total = total.unwrap_or_default();
    log(&format!(
        "PREFETCH spans={} adopted={} bytes={} fetched={}",
        total.spans, total.records_adopted, total.bytes_adopted, total.bytes_fetched
    ));
    Ok(Some(total))
}

/// Resolve every hinted slot of `bitmap` (bit i = block slot i was
/// COPY-served by the recording serve). Under a fetching resolver the warm
/// rides Phase 12's scheduler-engaging big spans (prefetch_drive — the
/// hinted slots map to sorted artifact indices; the spans' merged/padded
/// records come along); a local-only resolver keeps the Phase-11 per-slot
/// walk below (near-no-op warm reads on a fully local store). Zero slots
/// are skipped even if a corrupt hint sets their bit (the zero chunk is
/// not in the export artifact's chunk sequence). The warm no longer
/// serializes on network time (split-mutex follow-up): a span's GET runs
/// outside the resolver's state lock, so the fault path only ever waits
/// behind a short plan/adopt/commit section.
pub fn prefetch_hints(
    chunks: &SharedChunks,
    blk: &BlockManifest,
    bitmap: &[u8],
    min_span_records: usize,
    log: &mut dyn FnMut(&str),
) -> Result<u64> {
    let zero = zero_chunk_hash();
    let mut hashes = Vec::new();
    for (slot, h) in blk.page_hashes.iter().enumerate() {
        let hinted = match bitmap.get(slot / 8) {
            Some(b) => b >> (slot % 8) & 1 == 1,
            None => false,
        };
        if *h == zero || !hinted {
            continue;
        }
        hashes.push(*h);
    }
    let warmed = hashes.len() as u64;
    if prefetch_drive(chunks, min_span_records, Some(&hashes), log)?.is_some() {
        return Ok(warmed);
    }
    // Phase-11 fallback (LocalChunks): per-slot warm reads. A local-miss
    // read only — the fetching resolver above already owns every fetch, so
    // this walk never issues GETs of its own (a transient miss races with
    // the drive and resolves to an absent body; a genuine store error
    // stays loud).
    let mut n = 0u64;
    for h in &hashes {
        match chunks.resolve_local(h)? {
            Some(_) => {} // warm; the body is the fault path's business
            None => continue,
        }
        n += 1;
        if n.is_multiple_of(512) {
            log(&format!("hint prefetch warmed={n}"));
        }
    }
    Ok(warmed)
}

/// The prefault worklist: every hinted slot as (guest address, chunk hash),
/// mapping slots to addresses through the VMAs (the serve loop's slot
/// arithmetic in reverse). Slots no VMA maps are skipped — with the whole
/// block registered that is none of them.
fn prefault_slots(vmas: &[Vma], blk: &BlockManifest, bitmap: &[u8]) -> Vec<(u64, Hash)> {
    let zero = zero_chunk_hash();
    let mut out = Vec::new();
    for (slot, h) in blk.page_hashes.iter().enumerate() {
        let hinted = match bitmap.get(slot / 8) {
            Some(b) => b >> (slot % 8) & 1 == 1,
            None => false,
        };
        if *h == zero || !hinted {
            continue;
        }
        let file_off = slot as u64 * PAGE_SIZE;
        let Some(vma) = vmas
            .iter()
            .find(|v| file_off >= v.file_off && file_off < v.file_off + (v.end - v.start))
        else {
            continue;
        };
        out.push((vma.start + (file_off - vma.file_off), *h));
    }
    out
}

/// Push a prefault worklist into guest RAM: per-page UFFDIO_COPYs through a
/// dup of the registered uffd. EEXIST = a fault already materialized the
/// page — skip. Any other failure stops the walk: the fault path stays the
/// correctness owner, a prefault gap just faults later (a hint is an
/// optimization, never a correctness oracle). pub(crate): the FC serve's
/// prefault thread runs the same loop over its region-mapped worklist.
pub(crate) fn prefault_copy_slots(
    uffd: RawFd,
    slots: &[(u64, Hash)],
    chunks: &SharedChunks,
    log: &mut dyn FnMut(&str),
) {
    let mut copied = 0u64;
    for (addr, h) in slots {
        let chunk = match chunks.chunk(h) {
            Ok(c) => c,
            Err(e) => {
                log(&format!("prefault: chunk {h}: {e}"));
                return;
            }
        };
        if chunk.len() != 8 + PAGE_SIZE as usize {
            log(&format!("prefault: chunk {h}: stored length is not one page"));
            return;
        }
        // uffdio_copy { dst, src, len: 4096, mode: 0, copy: 0 }
        let mut req = [0u8; 40];
        req[0..8].copy_from_slice(&addr.to_ne_bytes());
        req[8..16].copy_from_slice(&(chunk[8..].as_ptr() as u64).to_ne_bytes());
        req[16..24].copy_from_slice(&PAGE_SIZE.to_ne_bytes());
        match ioctl_full(uffd, UFFDIO_COPY, req.as_mut_ptr() as usize) {
            Ok(_) => copied += 1,
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => continue,
            Err(e) => {
                log(&format!("prefault: UFFDIO_COPY {addr:#x}: {e}"));
                return;
            }
        }
    }
    log(&format!("prefault: copied {copied} of {} hinted slots", slots.len()));
}

// -- QMP + orchestration ---------------------------------------------------------------

fn qmp_execute<W: Write, R: Read>(w: &mut W, r: &mut R, cmd: &serde_json::Value) -> Result<serde_json::Value> {
    writeln!(w, "{cmd}").map_err(CasError::Io)?;
    w.flush().map_err(CasError::Io)?;
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut byte = [0u8; 1];
        loop {
            match r.read(&mut byte) {
                Ok(0) => return Err(err("QMP closed the connection")),
                Ok(_) => {
                    if byte[0] == b'\n' {
                        break;
                    }
                    line.push(byte[0]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(CasError::Io(e)),
            }
        }
        let v: serde_json::Value = serde_json::from_slice(&line)
            .map_err(|e| err(format!("QMP reply not json: {e}")))?;
        if let Some(ret) = v.get("return") {
            return Ok(ret.clone());
        }
        if v.get("error").is_some() {
            return Err(err(format!("QMP error: {v}")));
        }
        // async event: skip
    }
}

/// Connect to the child's QMP (retrying until the monitor answers),
/// issue `migrate-incoming file:<stream>` for the `-incoming defer` child,
/// then poll `query-migrate` until `completed`.
pub fn qmp_migrate_incoming(sock: &Path, stream: &Path, timeout: std::time::Duration) -> Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    let stream_s = stream.to_string_lossy().into_owned();
    loop {
        match wait_qmp_completed_once(sock, Some(&stream_s), deadline) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if std::time::Instant::now() > deadline {
                    return Err(e);
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
}

fn wait_qmp_completed_once(
    sock: &Path,
    incoming: Option<&str>,
    deadline: std::time::Instant,
) -> Result<()> {
    let stream = std::os::unix::net::UnixStream::connect(sock).map_err(CasError::Io)?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .map_err(CasError::Io)?;
    let (mut r, mut w) = (stream.try_clone().map_err(CasError::Io)?, stream);
    let mut byte = [0u8; 1];
    loop {
        match r.read(&mut byte) {
            Ok(0) => return Err(err("QMP closed before greeting")),
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(CasError::Io(e)),
        }
    }
    qmp_execute(&mut w, &mut r, &serde_json::json!({"execute": "qmp_capabilities"}))?;
    if let Some(uri) = incoming {
        // QEMU ≥ 9 mapped-ram (Gate 12 T1 warmup finding): a mapped-ram
        // stream's configuration record lists the capability and the
        // destination REFUSES the load without it ("Capability mapped-ram
        // is off, but received capability is on") — set it before
        // migrate-incoming. Legacy streams list no capabilities and skip
        // this entirely: byte-exact pre-QEMU-9 behavior.
        let mut sniff = vec![0u8; 64 * 1024];
        let mapped = std::fs::File::open(uri)
            .and_then(|mut f| f.read(&mut sniff))
            .map(|n| crate::memsnap_mapped::prefix_has_mapped_ram(&sniff[..n]))
            .unwrap_or(false);
        if mapped {
            qmp_execute(
                &mut w,
                &mut r,
                &serde_json::json!({"execute": "migrate-set-capabilities", "arguments": {"capabilities": [{"capability": "mapped-ram", "state": true}]}}),
            )?;
        }
        qmp_execute(
            &mut w,
            &mut r,
            &serde_json::json!({"execute": "migrate-incoming", "arguments": {"uri": format!("file:{uri}")}}),
        )?;
    }
    loop {
        let ret = qmp_execute(&mut w, &mut r, &serde_json::json!({"execute": "query-migrate"}))?;
        let st = ret.get("status").and_then(|s| s.as_str()).unwrap_or("");
        match st {
            "completed" => return Ok(()),
            "failed" | "cancelled" => return Err(err(format!("incoming migration {st}"))),
            _ => {
                if std::time::Instant::now() > deadline {
                    return Err(err(format!("incoming migration stuck at '{st}'")));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

/// Wait for the child's `-incoming file:` load to report `completed`.
pub fn wait_qmp_completed(sock: &Path, timeout: std::time::Duration) -> Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    let stream = loop {
        match std::os::unix::net::UnixStream::connect(sock) {
            Ok(s) => break s,
            Err(e) => {
                if std::time::Instant::now() > deadline {
                    return Err(err(format!("QMP connect {}: {e}", sock.display())));
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    };
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .map_err(CasError::Io)?;
    let (mut r, mut w) = (stream.try_clone().map_err(CasError::Io)?, stream);
    let mut greeting = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        // read the greeting line
        match r.read(&mut byte) {
            Ok(0) => return Err(err("QMP closed before greeting")),
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                greeting.push(byte[0]);
            }
            Err(e) => return Err(CasError::Io(e)),
        }
    }
    qmp_execute(&mut w, &mut r, &serde_json::json!({"execute": "qmp_capabilities"}))?;
    loop {
        let ret = qmp_execute(&mut w, &mut r, &serde_json::json!({"execute": "query-migrate"}))?;
        let st = ret.get("status").and_then(|s| s.as_str()).unwrap_or("");
        match st {
            "completed" => return Ok(()),
            "failed" | "cancelled" => return Err(err(format!("incoming migration {st}"))),
            _ => {
                if std::time::Instant::now() > deadline {
                    return Err(err(format!("incoming migration stuck at '{st}'")));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

/// Spawn the child QEMU (serve is its parent — the ptrace permission
/// structure). Stdio is inherited (the gate redirects the serve's own
/// stdout/stderr to the child's logs).
pub fn spawn_qemu(argv: &[String]) -> Result<Child> {
    if argv.is_empty() {
        return Err(err("empty qemu argv"));
    }
    Command::new(&argv[0])
        .args(&argv[1..])
        .spawn()
        .map_err(|e| err(format!("spawn {}: {e}", argv[0])))
}

// -- pool ctl protocol (Phase 12 Track C, Design 8) -----------------------------

/// One pool slot's assign message: a single newline-terminated JSON line on
/// the ctl socket (`memsnap serve --pool`). It carries exactly the
/// snapshot-pinned inputs the direct arm takes on its command line
/// (<lazy-block> <manifest-hex> <store-root>, --stream, the hint/prefault
/// flags, the fetch target) — the slot shape (RAM size, qemu argv, QMP and
/// ready paths, the prefetch knobs) is fixed when the slot is spawned.
/// fetch/proxy override the slot's CLI --fetch/--proxy defaults when
/// present; the optionals default out when absent. Unknown fields are
/// ignored (the QMP client's leniency); the semantic checks — store opens,
/// manifest loads, block present, stream readable — are the serve's: they
/// own the side effects and the error reply.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PoolAssign {
    pub manifest: String,
    pub store: PathBuf,
    pub light_stream: PathBuf,
    pub lazy_block: String,
    #[serde(default)]
    pub fetch: Option<String>,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub hints: Option<String>,
    #[serde(default)]
    pub hints_file: Option<PathBuf>,
    #[serde(default)]
    pub prefault: bool,
}

impl PoolAssign {
    /// Parse one assign line (shape only — see the struct doc).
    pub fn parse(line: &str) -> Result<Self> {
        serde_json::from_str(line).map_err(|e| err(format!("pool assign: {e}")))
    }
}

/// One ctl-protocol line (newline-terminated, the QMP client's byte-loop
/// shape). EOF before the newline is loud — a half-closed connection is
/// never a valid assign.
pub fn read_ctl_line(r: &mut impl Read) -> Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match r.read(&mut byte) {
            Ok(0) => return Err(err("ctl connection closed before a full line")),
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                line.push(byte[0]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(CasError::Io(e)),
        }
    }
    String::from_utf8(line).map_err(|e| err(format!("ctl line not utf-8: {e}")))
}

/// The slot's ok reply — one line, sent right after the ready file lands
/// (the checkout's serve is then live for the pool manager).
pub fn pool_reply_ok(ready: &Path) -> String {
    serde_json::json!({"ok": true, "ready": ready.to_string_lossy().into_owned()}).to_string()
}

/// The loud-failure reply (assign validation or a pre-ready serve failure);
/// the process exits nonzero after sending it.
pub fn pool_reply_err(what: &str) -> String {
    serde_json::json!({"ok": false, "error": what}).to_string()
}

/// Phase 11 serve options (Design items 4+5) for `serve_child`.
pub struct ServeChildOpts {
    /// Fill-extent cap in pages; 0 = per-page fills (the 9b behavior
    /// bit-for-bit).
    pub readahead: usize,
    /// A validated thint record (memsnap::load_thint's output) to prefetch:
    /// the lazy block's hinted slots resolve through the shared ChunkSource
    /// in ascending slot order, warming the store in bulk under --fetch.
    pub hints: Option<Thint>,
    /// Additionally UFFDIO_COPY the hinted slots into guest RAM once the
    /// registration is live and the ready file is written (default off:
    /// the light-child memory model is a feature; the gate reports the RSS
    /// delta openly).
    pub prefault: bool,
    /// Phase 12 Track B: the prefetch span floor in records
    /// (--prefetch-min-run; PREFETCH_MIN_RUN_DEFAULT = >4 MiB, engaging
    /// the dfdaemon scheduler; 1 = the Phase-11 per-slot shape).
    pub prefetch_min_run: usize,
    /// Phase 12 Track B: with NO hints, drive the unconditional
    /// artifact-order warm (--prefetch-all). Opt-in, default off: the
    /// frozen gate arms (gate 9.7 cold, gate11 r2a) run --fetch without
    /// hints and must see the exact Phase-11 behavior — no prefetch work
    /// at all. With hints the hinted warm is default-on and this field is
    /// irrelevant.
    pub prefetch_all: bool,
}

/// What a completed serve produced: the fault stats plus the touched-set
/// (Phase 11) — the CLI writes it as the thint record (write_thint) and
/// prints TOUCHED.
pub struct ServeOutcome {
    pub stats: ServeStats,
    pub touched: TouchedSet,
}

/// What the snapshot-free prefix produced: the running child, its pc.ram
/// VMA table, the memfd path, the dup'd uffd (the serve thread's fd), and
/// the `used_length` the VMA discovery pinned (the memdev `size=` of the
/// child argv).
pub struct ServePrefix {
    pub child: Child,
    pub pid: i32,
    pub vmas: Vec<Vma>,
    pub memfd_path: PathBuf,
    pub uffd_file: std::fs::File,
    pub used_length: u64,
}

impl ServePrefix {
    /// Kill + reap the child. serve_assign_tail's fail path does the same
    /// mid-serve; a pool slot calls this when the assign fails after the
    /// prefix — the child is registered-but-unserved, so it must die, not
    /// stall.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The snapshot-free half of the serve (Phase 12 Track C pool phase a):
/// spawn the child QEMU (serve is its parent — the ptrace permission
/// structure), wait for its pc.ram memfd VMAs of `used_length`, open the
/// memfd, inject the uffd MISSING registration, and dup the fd back.
/// `used_length` is the memdev `size=` of the child argv: the direct arm
/// reads it from the manifest block, a pool slot from --ram-size-mib (the
/// manifest doesn't exist until the assign). Any failure kills the child.
pub fn serve_spawn_prefix(
    used_length: u64,
    qemu_argv: &[String],
    log: &mut dyn FnMut(&str),
) -> Result<ServePrefix> {
    let mut child = spawn_qemu(qemu_argv)?;
    let pid = child.id() as i32;
    let fail = |e: CasError, child: &mut Child| -> CasError {
        let _ = child.kill();
        let _ = child.wait();
        e
    };

    // The child boots with `-incoming defer`: machine init runs but the
    // migration load waits for our QMP migrate-incoming. Registration is
    // therefore live BEFORE the load — device-state load reads of guest RAM
    // (kvm-tpr-opt's vapic_post_load patching the option-ROM area —
    // kvmvapic.c; the virtio-fs vring index restore reading the guest's
    // ring indices) fault to us and are served from the snapshot like any
    // guest fault.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let vmas = loop {
        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).map_err(CasError::Io)?;
        let vmas = parse_memfd_vmas(&maps, used_length);
        if !vmas.is_empty() {
            break vmas;
        }
        if std::time::Instant::now() > deadline {
            return Err(fail(
                err(format!("no memfd VMA of size {used_length} in /proc/{pid}/maps after 30s")),
                &mut child,
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };

    let memfd_path = match open_child_memfd(pid, used_length) {
        Ok(p) => p,
        Err(e) => return Err(fail(e, &mut child)),
    };
    let uffd_num = match inject_register_uffd(pid, &vmas) {
        Ok(n) => n,
        Err(e) => return Err(fail(e, &mut child)),
    };
    log(&format!("injected uffd fd {uffd_num} into child pid {pid}"));

    let uffd_raw = match dup_child_fd(pid, uffd_num) {
        Ok(f) => f,
        Err(e) => return Err(fail(e, &mut child)),
    };
    let uffd_file = unsafe { std::fs::File::from_raw_fd(uffd_raw) };
    Ok(ServePrefix {
        child,
        pid,
        vmas,
        memfd_path,
        uffd_file,
        used_length,
    })
}

/// The prefetch/prefault thread (Phase 11 Design 4; Phase 12 Track B),
/// factored out of serve_child so a pool slot can spawn it at assign time —
/// its inputs (the shared resolver, the lazy block, the hint bitmap) don't
/// exist before the assign, so the slot's warm simply starts at assign.
/// The direct arm spawns it first in serve_child: the thread needs no
/// uffd, so the bulk warm rides the child's boot and the incoming load.
/// With hints it warms the hinted set (Phase 12's big spans under a
/// fetching resolver, the Phase-11 per-slot walk on a local one) —
/// default-on. WITHOUT hints it drives unconditional artifact-order runs
/// only when `opts.prefetch_all` (--prefetch-all, default off: the frozen
/// --fetch-without-hints gate arms must see zero prefetch work); either
/// drive no-ops on a local-only resolver. The prefault half blocks on the
/// channel until serve_assign_tail sends a dup'd uffd + the VMA table
/// (registration live AND the ready file written); None is returned when
/// prefault is unarmed — including the no-thread case, where no channel
/// can outlive the unspawned thread.
pub fn spawn_prefetch_thread(
    chunks: &SharedChunks,
    blk: &BlockManifest,
    opts: &ServeChildOpts,
) -> Option<mpsc::Sender<(RawFd, Vec<Vma>)>> {
    let hint_bitmap = opts
        .hints
        .as_ref()
        .and_then(|h| h.blocks.iter().find(|b| b.name == blk.name))
        .map(|tb| tb.bitmap.clone());
    // No hints and no --prefetch-all: the exact Phase-11 behavior — no
    // prefetch thread at all (prefault can't be armed either: it requires
    // hints by CLI/assign validation).
    if hint_bitmap.is_none() && !opts.prefetch_all {
        return None;
    }
    let pf_chunks = Arc::clone(chunks);
    let pf_blk = blk.clone();
    let do_prefault = opts.prefault && hint_bitmap.is_some();
    let min_run = opts.prefetch_min_run;
    let (tx, rx) = mpsc::channel::<(RawFd, Vec<Vma>)>();
    let prefault_tx = if do_prefault { Some(tx) } else { None };
    std::thread::spawn(move || {
        let mut plog = |line: &str| eprintln!("memsnap serve: {line}");
        match &hint_bitmap {
            Some(bitmap) => {
                match prefetch_hints(&pf_chunks, &pf_blk, bitmap, min_run, &mut plog) {
                    Ok(n) => plog(&format!("hint prefetch resolved {n} slots")),
                    // A hint is an optimization: the fault path re-hits any
                    // real failure loudly, so a stopped prefetch just logs.
                    Err(e) => {
                        plog(&format!("hint prefetch stopped: {e}"));
                        return;
                    }
                }
            }
            None => {
                // Track B, --prefetch-all: no hints — warm every missing
                // record in artifact order (the >4 MiB spans engage the
                // dfdaemon scheduler). A local-only resolver no-ops out of
                // the drive; a stopped prefetch stays an optimization, as
                // above.
                if let Err(e) = prefetch_drive(&pf_chunks, min_run, None, &mut plog) {
                    plog(&format!("prefetch stopped: {e}"));
                    return;
                }
            }
        }
        if !do_prefault {
            return;
        }
        let Ok((uffd, vmas)) = rx.recv() else {
            return; // the serve failed before ready; nothing to prefault
        };
        let bitmap = hint_bitmap.as_ref().expect("prefault implies hints");
        let slots = prefault_slots(&vmas, &pf_blk, bitmap);
        prefault_copy_slots(uffd, &slots, &pf_chunks, &mut plog);
        unsafe { libc::close(uffd) };
    });
    prefault_tx
}

/// The snapshot-bound half of the serve (pool phase c; also serve_child's
/// back half): serve loop → migrate-incoming → clawback → ready file →
/// prefault handoff → child.wait. The serve loop MUST start before QMP: a
/// registered-but-unserved child parks its main thread in a MISSING fault
/// mid-machine-init, so QMP is unresponsive until the loop runs (the
/// direct arm's ordering, preserved). `on_ready` fires once, right after
/// the ready file lands (a pool slot's ok reply rides it). Any failure
/// kills the child and returns Err.
#[allow(clippy::too_many_arguments)]
pub fn serve_assign_tail(
    prefix: ServePrefix,
    manifest: &Manifest,
    blk: &BlockManifest,
    blk_index: usize,
    qmp_sock: &Path,
    stream: &Path,
    ready_file: &Path,
    chunks: SharedChunks,
    opts: &ServeChildOpts,
    prefault_tx: Option<mpsc::Sender<(RawFd, Vec<Vma>)>>,
    on_ready: Option<Box<dyn FnOnce() + '_>>,
    log: &mut dyn FnMut(&str),
) -> Result<ServeOutcome> {
    let ServePrefix {
        mut child,
        pid,
        vmas,
        memfd_path,
        uffd_file,
        used_length,
    } = prefix;
    let fail = |e: CasError, child: &mut Child| -> CasError {
        let _ = child.kill();
        let _ = child.wait();
        e
    };

    // Phase 11: the touched-set recorder (marked by the serve thread, read
    // here after the child's exit — no new faults can exist once the mm is
    // gone; an in-flight fault's bit is a one-page race on a hint, benign).
    let touched = Arc::new(Mutex::new(TouchedSet::new(manifest)));

    // Start serving now: the incoming load itself faults on pc.ram (device
    // post_loads reading guest RAM) and those pages must come from us. The
    // loop publishes its stats live (it never returns — the uffd read does
    // not observe the child's exit), so stats_arc is always current.
    let stats_arc = std::sync::Arc::new(std::sync::Mutex::new(ServeStats::default()));
    let loop_res = std::sync::Arc::new(std::sync::Mutex::new(None));
    let loop_res_thr = std::sync::Arc::clone(&loop_res);
    let loop_blk = blk.clone();
    let loop_vmas = vmas.clone();
    let loop_chunks = Arc::clone(&chunks);
    let loop_uffd = uffd_file.as_raw_fd();
    let loop_opts = ServeLoopOpts {
        readahead: opts.readahead,
        touched: Some((Arc::clone(&touched), blk_index)),
        live_stats: Some(std::sync::Arc::clone(&stats_arc)),
    };
    std::thread::spawn(move || {
        let r = serve_loop_ext(loop_uffd, &loop_vmas, &loop_blk, &loop_chunks, &loop_opts, &mut |line| {
            eprintln!("memsnap serve: {line}");
        });
        if let Err(e) = r {
            eprintln!("memsnap serve: serve loop failed: {e}");
            *loop_res_thr.lock().unwrap() = Some(e.to_string());
        }
    });

    // Kick off the deferred load, then wait for it to finish (device state
    // restored), then claw back the pages machine init populated
    // (-kernel/-initrd/linuxboot).
    if let Err(e) = qmp_migrate_incoming(qmp_sock, stream, std::time::Duration::from_secs(60)) {
        return Err(fail(e, &mut child));
    }

    // Clawback via our own mapping of the child's memfd.
    let memfd = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&memfd_path)
    {
        Ok(f) => f,
        Err(e) => return Err(fail(err(format!("open memfd: {e}")), &mut child)),
    };
    let map = unsafe {
        let p = libc::mmap(
            std::ptr::null_mut(),
            used_length as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            memfd.as_raw_fd(),
            0,
        );
        if p == libc::MAP_FAILED {
            return Err(fail(
                err(format!("mmap memfd: {}", std::io::Error::last_os_error())),
                &mut child,
            ));
        }
        std::slice::from_raw_parts_mut(p as *mut u8, used_length as usize)
    };
    let fixed = match clawback(map, blk, &chunks) {
        Ok(n) => n,
        Err(e) => {
            unsafe { libc::munmap(map.as_mut_ptr() as *mut libc::c_void, map.len()) };
            return Err(fail(e, &mut child));
        }
    };
    unsafe { libc::munmap(map.as_mut_ptr() as *mut libc::c_void, map.len()) };
    log(&format!("clawback fixed {fixed} machine-init pages"));

    if let Err(e) = std::fs::write(ready_file, b"ready\n") {
        return Err(fail(err(format!("write ready file: {e}")), &mut child));
    }
    if let Some(on_ready) = on_ready {
        on_ready();
    }

    // Registration is live and the ready file is written: hand the prefault
    // thread a dup of the uffd (the serve thread owns the original) and the
    // VMA table. A dead receiver just closes the dup.
    if let Some(tx) = prefault_tx {
        let dup = unsafe { libc::dup(loop_uffd) };
        if dup < 0 {
            log(&format!(
                "prefault: dup uffd: {}",
                std::io::Error::last_os_error()
            ));
        } else if tx.send((dup, vmas.clone())).is_err() {
            unsafe { libc::close(dup) };
        }
    }

    // The uffd read does NOT observe the child's exit (verified in the
    // hermetic test: read stays blocked with no mm left to fault), so the
    // loop thread is abandoned as in 9b — but its ServeStats ride the live
    // snapshot, so the exit SERVED line is exact to the last served fault
    // (Gate 11 finding: without it the line printed zeros — the 9b/9.7
    // gates only ever grepped the periodic progress lines).
    let _ = child.wait();
    log(&format!("child {pid} exited"));
    if let Some(e) = loop_res.lock().unwrap().take() {
        return Err(err(format!("serve loop failed: {e}")));
    }
    let stats = stats_arc.lock().unwrap().clone();
    let touched = touched.lock().unwrap().clone();
    Ok(ServeOutcome { stats, touched })
}

/// The full serve flow: spawn → wait load → discover → inject → clawback →
/// ready → serve. Any failure kills the child and returns Err. Chunk
/// resolution rides the shared `chunks` resolver (Phase 9.7): the serve
/// thread and clawback share it lock-free (ChunkSource is internally
/// synchronized), one MemStore writer.
/// Phase 11: faults fill same-class extents (`opts.readahead`), every
/// COPY-served slot is recorded in the touched-set returned at exit, and a
/// `--hints` record spawns a prefetch thread (store warming from the start;
/// the prefault half waits for the ready signal below). Phase 12 Track B:
/// the hinted warm rides scheduler-engaging spans by default; without
/// hints the unconditional artifact-order drive is opt-in
/// (`opts.prefetch_all`, --prefetch-all — default off, the exact Phase-11
/// behavior). Phase 12 Track C: the flow is phased for the pool slot as
/// serve_spawn_prefix + spawn_prefetch_thread + serve_assign_tail; the
/// direct arm composes the same three, with the prefetch thread first (it
/// needs no uffd — the warm rides the child's boot).
#[allow(clippy::too_many_arguments)]
pub fn serve_child(
    manifest: &Manifest,
    lazy_block: &[u8],
    qmp_sock: &Path,
    stream: &Path,
    ready_file: &Path,
    qemu_argv: &[String],
    chunks: SharedChunks,
    opts: &ServeChildOpts,
    log: &mut dyn FnMut(&str),
) -> Result<ServeOutcome> {
    let Some(blk) = manifest.blocks.iter().find(|b| b.name == lazy_block) else {
        return Err(err(format!(
            "lazy ramblock '{}' not in the manifest",
            String::from_utf8_lossy(lazy_block)
        )));
    };
    let blk_index = manifest
        .blocks
        .iter()
        .position(|b| b.name == lazy_block)
        .expect("found above");
    let blk = blk.clone();
    // The prefetch thread rides the child's boot, so it spawns before the
    // prefix. (It spawned one statement later — right after spawn_qemu —
    // before Track C phased the flow; it has no child dependency, and the
    // boot window it warms against starts at the VMA wait either way.)
    let prefault_tx = spawn_prefetch_thread(&chunks, &blk, opts);
    let prefix = serve_spawn_prefix(blk.used_length, qemu_argv, log)?;
    serve_assign_tail(
        prefix,
        manifest,
        &blk,
        blk_index,
        qmp_sock,
        stream,
        ready_file,
        chunks,
        opts,
        prefault_tx,
        None,
        log,
    )
}

