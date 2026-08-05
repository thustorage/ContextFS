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

use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use crate::error::{CasError, Result};
use crate::hash::Hash;
use crate::memsnap::{
    adopt, decode_manifest, distinct_chunk_order, encode_thint, zero_chunk_hash, BlockManifest,
    Manifest, RangeSource, Thint, CHUNK_RECORD_LEN, CHUNK_TAG, MMAN_TAG, PAGE_SIZE, THINT_TAG,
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

/// Load just the manifest (serve needs no tail — the page-less stream
/// already carried the device state).
pub fn load_manifest(store: &MemStore, manifest: &Hash) -> Result<Manifest> {
    let mbody = store.read_record(MMAN_TAG, manifest)?;
    decode_manifest(&mbody)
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
/// unresolvable chunk is an Err, and a fatal one.
pub trait ChunkSource {
    fn chunk(&mut self, h: &Hash) -> Result<Vec<u8>>;
    /// The backing store. Phase 11's exit-time thint record is written and
    /// committed through the same handle that served — a second MemStore on
    /// the same root would append at a stale cursor and corrupt the pack.
    fn store_mut(&mut self) -> &mut MemStore;
}

/// The shared resolver: serve thread (per fault) and clawback (per page)
/// lock per call — one MemStore writer, serialized by construction.
pub type SharedChunks = Arc<Mutex<Box<dyn ChunkSource + Send>>>;

pub fn shared_chunks<C: ChunkSource + Send + 'static>(c: C) -> SharedChunks {
    Arc::new(Mutex::new(Box::new(c)))
}

/// Local store only — the Phase 9b behavior bit-for-bit.
pub struct LocalChunks {
    store: MemStore,
}

impl LocalChunks {
    pub fn new(store: MemStore) -> Self {
        Self { store }
    }
}

impl ChunkSource for LocalChunks {
    fn chunk(&mut self, h: &Hash) -> Result<Vec<u8>> {
        self.store.read_record(CHUNK_TAG, h)
    }

    fn store_mut(&mut self) -> &mut MemStore {
        &mut self.store
    }
}

/// What the fetching resolver moved (gate accounting); atomics so the CLI
/// can read them after the Arc<Mutex<…>> has been shared with the serve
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

/// Local-first, fetch-on-miss: a miss fetches the maximal run of
/// consecutive-in-artifact-order missing records starting at the wanted
/// index (capped at `window`) from the remote 9.5 export artifact — one
/// ranged GET, every record frame + checksum + re-hash verified before
/// adoption (`memsnap::adopt`), then committed so a later warm serve is
/// fully local. A hash the manifest's chunk sequence doesn't name is an
/// error (the artifact can never hold it). Retries a failed GET at
/// +250 ms/+1 s/+4 s, then gives up — the serve dies and the guest stalls;
/// content is never fabricated.
pub struct FetchingChunks<S: RangeSource> {
    store: MemStore,
    source: S,
    artifact: String,
    order: Vec<Hash>,
    index: std::collections::HashMap<Hash, u64>,
    header_len: u64,
    window: usize,
    stats: Arc<ServeFetchStats>,
    log: Box<dyn FnMut(&str) + Send>,
}

impl<S: RangeSource> FetchingChunks<S> {
    /// `store` must already hold the manifest + tail (pre-warm via
    /// `memsnap::fetch_prefix`); `header_len` is that call's second return
    /// (the artifact chunk area's base offset). `window` is clamped to ≥ 1.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: MemStore,
        source: S,
        artifact: String,
        m: &Manifest,
        header_len: u64,
        window: usize,
        stats: Arc<ServeFetchStats>,
        log: Box<dyn FnMut(&str) + Send>,
    ) -> Self {
        let order = distinct_chunk_order(m);
        let index = order
            .iter()
            .enumerate()
            .map(|(i, h)| (*h, header_len + (i as u64) * CHUNK_RECORD_LEN))
            .collect();
        Self {
            store,
            source,
            artifact,
            order,
            index,
            header_len,
            window: window.max(1),
            stats,
            log,
        }
    }

    fn get_range_retry(&mut self, off: u64, len: u64) -> Result<Vec<u8>> {
        let mut delays = [250u64, 1000, 4000].into_iter();
        loop {
            match self.source.get_range(&self.artifact, off, len) {
                Ok(b) => return Ok(b),
                Err(e) => match delays.next() {
                    Some(d) => {
                        self.stats.retries.fetch_add(1, Ordering::Relaxed);
                        (self.log)(&format!(
                            "fetch retry off={off} len={len} in {d}ms: {e}"
                        ));
                        std::thread::sleep(std::time::Duration::from_millis(d));
                    }
                    None => return Err(e),
                },
            }
        }
    }
}

impl<S: RangeSource + Send> ChunkSource for FetchingChunks<S> {
    fn chunk(&mut self, h: &Hash) -> Result<Vec<u8>> {
        if self.store.contains(h) {
            return self.store.read_record(CHUNK_TAG, h);
        }
        let Some(&off) = self.index.get(h) else {
            return Err(err(format!("chunk {h}: not in the artifact's chunk sequence")));
        };
        // Artifact offsets are arithmetic in the layout (spec 9.5):
        // index i sits at header_len + i × CHUNK_RECORD_LEN.
        let start = ((off - self.header_len) / CHUNK_RECORD_LEN) as usize;
        let mut n = 0usize;
        while n < self.window {
            match self.order.get(start + n) {
                Some(h2) if !self.store.contains(h2) => n += 1,
                _ => break,
            }
        }
        let len = n as u64 * CHUNK_RECORD_LEN;
        let bytes = self.get_range_retry(off, len)?;
        if bytes.len() as u64 != len {
            return Err(err(format!(
                "fetch batch off={off}: got {} bytes, want {len}",
                bytes.len()
            )));
        }
        for (i, h2) in self.order[start..start + n].iter().enumerate() {
            let pos = i * CHUNK_RECORD_LEN as usize;
            adopt(
                &bytes[pos..pos + CHUNK_RECORD_LEN as usize],
                h2,
                CHUNK_TAG,
                &mut self.store,
            )?;
            self.stats.records.fetch_add(1, Ordering::Relaxed);
        }
        self.store.commit()?;
        self.stats.batches.fetch_add(1, Ordering::Relaxed);
        self.stats.bytes.fetch_add(len, Ordering::Relaxed);
        (self.log)(&format!("fetch batch off={off} records={n} bytes={len}"));
        self.store.read_record(CHUNK_TAG, h)
    }

    fn store_mut(&mut self) -> &mut MemStore {
        &mut self.store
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
    let mut g = chunks.lock().unwrap();
    let h = g.store_mut().write_record(THINT_TAG, &body)?;
    g.store_mut().commit()?;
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
        let chunk = chunks.lock().unwrap().chunk(h)?;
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
            let mut payload = Vec::with_capacity(run * PAGE_SIZE as usize);
            for h in &blk.page_hashes[slot..slot + run] {
                let chunk = chunks.lock().unwrap().chunk(h)?;
                if chunk.len() != 8 + PAGE_SIZE as usize {
                    return Err(err(format!("chunk {h}: stored length is not one page")));
                }
                payload.extend_from_slice(&chunk[8..]);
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

// -- hint prefetch / prefault (Phase 11 Design item 4) ---------------------------

/// Resolve every hinted slot of `bitmap` (bit i = block slot i was
/// COPY-served by the recording serve) through the shared resolver in
/// ascending slot order. Under FetchingChunks each miss rides the existing
/// coalesced window fetch, so the walk warms the local store in bulk ahead
/// of the guest's faults; on a fully local store it is a near-no-op. Zero
/// slots are skipped even if a corrupt hint sets their bit (the zero chunk
/// is not in the export artifact's chunk sequence). Caveat (spec): this
/// serializes with fault serving on the SharedChunks mutex across a network
/// batch — correct, potentially head-of-line; measured, not hidden.
pub fn prefetch_hints(
    chunks: &SharedChunks,
    blk: &BlockManifest,
    bitmap: &[u8],
    log: &mut dyn FnMut(&str),
) -> Result<u64> {
    let zero = zero_chunk_hash();
    let mut warmed = 0u64;
    for (slot, h) in blk.page_hashes.iter().enumerate() {
        let hinted = match bitmap.get(slot / 8) {
            Some(b) => b >> (slot % 8) & 1 == 1,
            None => false,
        };
        if *h == zero || !hinted {
            continue;
        }
        chunks.lock().unwrap().chunk(h)?; // warm; the body is the fault path's business
        warmed += 1;
        if warmed.is_multiple_of(512) {
            log(&format!("hint prefetch warmed={warmed}"));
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
        let chunk = match chunks.lock().unwrap().chunk(h) {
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
}

/// What a completed serve produced: the fault stats plus the touched-set
/// (Phase 11) — the CLI writes it as the thint record (write_thint) and
/// prints TOUCHED.
pub struct ServeOutcome {
    pub stats: ServeStats,
    pub touched: TouchedSet,
}

/// The full serve flow: spawn → wait load → discover → inject → clawback →
/// ready → serve. Any failure kills the child and returns Err. Chunk
/// resolution rides the shared `chunks` resolver (Phase 9.7): the serve
/// thread and clawback serialize on its mutex, one MemStore writer.
/// Phase 11: faults fill same-class extents (`opts.readahead`), every
/// COPY-served slot is recorded in the touched-set returned at exit, and a
/// `--hints` record spawns a prefetch thread (store warming from the start;
/// the prefault half waits for the ready signal below).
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
    let used_length = blk.used_length;
    let mut child = spawn_qemu(qemu_argv)?;
    let pid = child.id() as i32;
    let fail = |e: CasError, child: &mut Child| -> CasError {
        let _ = child.kill();
        let _ = child.wait();
        e
    };

    // Phase 11: the touched-set recorder (marked by the serve thread, read
    // here after the child's exit — no new faults can exist once the mm is
    // gone; an in-flight fault's bit is a one-page race on a hint, benign).
    let touched = Arc::new(Mutex::new(TouchedSet::new(manifest)));

    // The hint prefetch needs no uffd — start it now so a bulk warm rides
    // the child's boot and the incoming load. The prefault half blocks on
    // the channel until registration is live AND the ready file is written.
    let mut prefault_tx: Option<mpsc::Sender<(RawFd, Vec<Vma>)>> = None;
    if let Some(hints) = &opts.hints {
        if let Some(tb) = hints.blocks.iter().find(|b| b.name == lazy_block) {
            let pf_chunks = Arc::clone(&chunks);
            let pf_blk = blk.clone();
            let pf_bitmap = tb.bitmap.clone();
            let do_prefault = opts.prefault;
            let (tx, rx) = mpsc::channel::<(RawFd, Vec<Vma>)>();
            if do_prefault {
                prefault_tx = Some(tx);
            }
            std::thread::spawn(move || {
                let mut plog = |line: &str| eprintln!("memsnap serve: {line}");
                match prefetch_hints(&pf_chunks, &pf_blk, &pf_bitmap, &mut plog) {
                    Ok(n) => plog(&format!("hint prefetch resolved {n} slots")),
                    // A hint is an optimization: the fault path re-hits any
                    // real failure loudly, so a stopped prefetch just logs.
                    Err(e) => {
                        plog(&format!("hint prefetch stopped: {e}"));
                        return;
                    }
                }
                if !do_prefault {
                    return;
                }
                let Ok((uffd, vmas)) = rx.recv() else {
                    return; // the serve failed before ready; nothing to prefault
                };
                let slots = prefault_slots(&vmas, &pf_blk, &pf_bitmap);
                prefault_copy_slots(uffd, &slots, &pf_chunks, &mut plog);
                unsafe { libc::close(uffd) };
            });
        }
    }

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
    let fixed = match clawback(map, &blk, &chunks) {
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

    // Registration is live and the ready file is written: hand the prefault
    // thread a dup of the uffd (the serve thread owns the original) and the
    // VMA table. A dead receiver just closes the dup.
    if let Some(tx) = prefault_tx.take() {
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

