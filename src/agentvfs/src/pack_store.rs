//! Pack storage engine: the append-only single-file CAS backend.
//! Implements docs/superpowers/specs/2026-07-29-agentvfs-single-file-cas-design.md.
//! Phase 8.5 adds two ordinary record tags (the format is tag-agnostic):
//! `b"chunk"` (body = le64(len) ‖ bytes, deduplicated through the index)
//! and `b"bman"` (blob manifest: le64(total_len) ‖ count u32 ‖ count × 32B
//! chunk hashes, indexed under the whole-file blob hash — or, on v4 stores
//! (Phase 23), under the manifest body's own hash).
//!
//! Layout (`<root>/`):
//!   version    "2\n".."5\n" (pack layout and mode — compression and the
//!              Phase 23 v4 chunk-list identity; "1\n" is the directory
//!              layout, which has no v4 mode); p69 adds "6\n".."9\n" — the
//!              same four modes after a meta.log prefix compaction (the
//!              formats are byte-identical; the +4 values exist so pre-p69
//!              binaries fail closed on a store whose covered index
//!              envelopes were dropped, instead of cold-scanning it)
//!   data.pack  8-byte magic "avpdata1", then self-framing object records
//!   mem.pack   8-byte magic "avpmem1\0", then memory-snapshot records (9a)
//!   meta.log   8-byte magic "avpmeta1", then Index, Head, IndexMem envelopes
//!   index.snap / data.idx / mem.idx  open-time caches (below) — caches,
//!   never authoritative. index.snap is the FS half's tiny heads cache
//!   (v2: d0 + branch heads; the pre-p68 v1, with the inline index, is
//!   read for migration only); data.idx and mem.idx are the two halves'
//!   p66/p68 sorted tables (mmap'd, probed in place). The pre-p66
//!   index-mem.snap is read for migration only, removed at the first merge
//!
//! data.pack record:
//!   "AVD1"(4) ‖ payload_len u32 LE ‖ tag_len u8 ‖ tag ‖ body ‖ checksum u64 LE
//!   payload_len counts (tag_len ‖ tag ‖ body); the checksum is
//!   blake3(all preceding record bytes)[..8]. record_len = 16 + payload_len.
//!
//! meta.log envelope:
//!   kind u8 (1 = Index, 2 = Head) ‖ payload_len u32 LE ‖ payload ‖
//!   checksum u64 LE (blake3(kind ‖ len ‖ payload)[..8]).
//!   Index payload (48 bytes): hash(32) ‖ offset u64 LE ‖ record_len u64 LE.
//!   Head payload: name_len u16 LE ‖ name ‖ root_hash(32) ‖ seqno u64 LE ‖
//!   data_sync_offset u64 LE.
//!
//! Durability contract: writes are volatile until checkpoint. The checkpoint
//! fsyncs data.pack BEFORE meta.log, never the reverse, so an Index record
//! visible after recovery implies its data record was fsynced first. Branch
//! heads are ordinary Head records: fork and rollback are single appends.
//!
//! Recovery scans both files and truncates each to its last consistent
//! prefix. A torn tail is the expected crash signature and never an error;
//! corruption inside the fsynced region anchored by the last Head's
//! data_sync_offset means the storage stack violated the ordering rule and
//! is `Corrupt` — continuing would invent state.
//!
//! Index caches make opens O(tail), not O(history), persisted via
//! tmp-file + rename with a payload checksum. The FS half rides two: the
//! tiny index.snap (version 2 — d0 + branch heads — rewritten at every
//! fsynced-prefix advance: the RW open's post-scan state, write_ref,
//! compact) and data.idx, the chunk index as a sorted table (git .idx v2
//! shape) that the open mmaps and probes in place — no load-first, no
//! store-sized HashMap held in RAM. The table covers the entries at its
//! last MERGE; everything since is the small in-memory delta, folded in
//! by write_ref on the merge cadence (pack_idx_merge_lag, below): the
//! merge rewrites the whole table, so it amortizes instead of taxing
//! every checkpoint with a full store-sized serialization (and, pre-p68,
//! a whole-map clone under the read-state write lock). The mem half rides
//! the same table format as mem.idx, merged by MemStore::commit; the
//! pre-p68 v1 snap (extents + heads + inline index) and the pre-p66
//! index-mem.snap are read for migration only. An opener adopts a table
//! only when it verifies (magic/version/blake3 trailer), names the same
//! (dev, ino) pack files — a compact rename swap invalidates it — and
//! both files still reach the tabled extents — a recover-truncate below
//! them invalidates it; anything else falls back to the migration snap or
//! the full scan, and the tail past the extents gets exactly the full
//! scan's validation. An adopted prefix is trusted, not re-read:
//! corruption inside it (never a crash signature — the storage stack
//! lying about fsynced bytes) is then detected only lazily at read, not
//! at open. Read-only opens never write or delete the caches.
//!
//! Phase 6 adds a read-only open mode (`open_read_only`) for the lower layer
//! of a forked child's layered store: same scan, but no create, no append
//! handles, and no truncate — the store may stay another live store's
//! single-writer append target while this snapshot serves reads.
//!
//! Phase 9a adds mem.pack (memory snapshots; spec: 2026-07-31 phase-9a
//! design): page chunks / device tails / manifests live in a second data
//! file whose index envelopes ride the shared meta.log as kind 3 (IndexMem,
//! same 48-byte payload; the kind byte is the pack discriminator). The FS
//! recovery keeps IndexMem records in the meta prefix without indexing them;
//! MemStore (below) is the only writer/reader of the mem half and never
//! truncates anything (the FS daemon may be live).
//!
//! Locking: the owning ObjectStore's pending mutex serializes all appends;
//! mutating PackStore methods take the caller's pending guard as proof.
//! Internal lock order: pending → ref_mutation → append → read.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use crate::commit::{decode_commit, COMMIT_TAG};
use crate::error::{CasError, Result};
use crate::fan_in::{FanInStepStatus, StoredFanInReport};
use crate::hash::{hash_to_hex, object_hash, Hash, ZERO_HASH};
use crate::merge_state::{MergeResolution, StoredMergePlan};
use crate::object_store::{manifest_chunk_count, BlobHandle};
use crate::tree_serialize::deserialize_tree_entries;
use crate::working_tree::EntryKind;

pub(crate) struct GcPlans<'a> {
    pub merge: &'a [StoredMergePlan],
    pub fan_in: &'a [StoredFanInReport],
    pub rebase: &'a [crate::rebase_state::StoredRebasePlan],
}

pub const DATA_PACK_FILE: &str = "data.pack";
pub const META_LOG_FILE: &str = "meta.log";
pub const MEM_PACK_FILE: &str = "mem.pack";
/// p112: the mem-GC reachability edges — land-appended (fs_root, mman)
/// pairs; swept to live anchors at GC time.
pub const MEM_ANCHORS_FILE: &str = "mem-anchors";
/// p112: fork-child pins live in the parent's store dir under this name.
pub const PINS_DIR: &str = "pins";
/// p112: the pin-dir's mutual-exclusion file (shared on pin create,
/// exclusive across a GC sweep).
pub const PINS_LOCK_FILE: &str = "pins.lock";
/// Open-time caches (see the module doc): index.snap is the FS half's tiny
/// heads cache (v2: d0 + heads; the pre-p68 v1 with the inline index is
/// migration-only), data.idx / mem.idx the two halves' sorted mmap-probed
/// tables. index-mem.snap is the pre-p66 mem cache: kept as a reader for
/// migration only (a first merge writes mem.idx and removes it), never
/// written anymore.
pub const INDEX_SNAP_FILE: &str = "index.snap";
pub const MEM_SNAP_FILE: &str = "index-mem.snap";
pub const MEM_IDX_FILE: &str = "mem.idx";
/// p68: the FS half's on-disk chunk-index table (same format as mem.idx;
/// the IdxKind discriminates by file name + magic).
pub const DATA_IDX_FILE: &str = "data.idx";
/// p70: the cross-process append-epoch lock (MemStore::begin_append_epoch) —
/// flock'd by sibling mem-side writers (the fanout serve legs' exit thints);
/// an inert empty file otherwise.
pub const APPEND_LOCK_FILE: &str = "mem-append.lock";
/// The store root's single-writer flock file: `init_layout` takes
/// LOCK_EX|LOCK_NB here before touching any store file, and the lock fd
/// rides the AppendState until the writer drops. Read-only opens
/// (`open_read_only`) never take it.
pub const WRITER_LOCK_FILE: &str = "writer.lock";
pub const PACK_VERSION: &[u8; 2] = b"2\n";
/// Phase 20: "3\n" = pack layout whose records may use the seekable-
/// compressed encoding (compress.rs c-tags). Old binaries refuse a "3\n"
/// store at open via the version check; a "2\n" store never gains c-records.
pub const PACK_VERSION_COMPRESSED: &[u8; 2] = b"3\n";
/// Phase 23: "4\n" = pack layout whose chunked blobs (> 1 MiB) are named by
/// the manifest-body hash instead of the legacy whole-file stream hash (the
/// v4 chunk-list identity — what makes the ranged DAX-ingest splice
/// derivable without a content pass). Old binaries refuse it at open via the
/// same version check (fail closed on version skew, the Phase 20 precedent).
pub const PACK_VERSION_V4: &[u8; 2] = b"4\n";
/// Phase 23: "5\n" = v4 identity AND the seekable-compressed encoding.
pub const PACK_VERSION_V4_COMPRESSED: &[u8; 2] = b"5\n";
pub const DATA_FILE_MAGIC: &[u8; 8] = b"avpdata1";
pub const META_FILE_MAGIC: &[u8; 8] = b"avpmeta1";
pub const MEM_FILE_MAGIC: &[u8; 8] = b"avpmem1\0";
/// p112: mem-anchors file magic.
const MEM_ANCHORS_MAGIC: &[u8; 8] = b"avpanch1";
/// Every offset in either file is anchored after the immutable 8-byte magic.
const MAGIC_LEN: u64 = 8;
const RECORD_MAGIC: &[u8; 4] = b"AVD1";
const META_KIND_INDEX: u8 = 1;
const META_KIND_HEAD: u8 = 2;
/// Phase 9a: hash → (offset, len) in mem.pack. Same 48-byte payload shape as
/// Index; the kind byte is the pack discriminator (no pack-id field).
const META_KIND_INDEX_MEM: u8 = 3;
/// magic(4) + payload_len(4) + checksum(8).
const DATA_RECORD_OVERHEAD: u64 = 16;
/// kind(1) + payload_len(4) + checksum(8).
const META_ENVELOPE_OVERHEAD: u64 = 13;
const INDEX_PAYLOAD_LEN: usize = 48;
/// Largest accepted meta payload. Legitimate records are 48 (Index) or at
/// most 2 + 128 + 48 (Head); anything larger is garbage and ends the prefix.
const MAX_META_PAYLOAD: u64 = 4096;
/// Read chunk for streaming record checksums at recovery.
const SCAN_CHUNK: usize = 65536;

#[derive(Clone, Copy)]
pub(crate) struct IndexEntry {
    offset: u64,
    record_len: u64,
}

#[derive(Clone, Copy)]
struct HeadState {
    root: Hash,
    seqno: u64,
}

/// Append-side file handles and lengths. Only touched while the caller holds
/// the ObjectStore pending mutex (lock order: pending → append).
struct AppendState {
    data: std::fs::File,
    meta: std::fs::File,
    /// The store root's single-writer flock (WRITER_LOCK_FILE), taken at
    /// init_layout and held until the AppendState (and with it the writer)
    /// drops. `None` for states installed without the writer role.
    writer_lock: Option<WriterLock>,
    data_len: u64,
    meta_len: u64,
}

/// Read-side state: index, branch heads, and the pread fd for data.pack.
/// Compaction replaces all three under one write lock so readers never see
/// new offsets against the old file. p68: the index is the two-tier form
/// (mmap'd data.idx base + small delta) — FUSE-path lookups probe it in
/// place at file-open granularity.
struct ReadState {
    index: TieredIndex,
    heads: BTreeMap<String, HeadState>,
    data: Option<std::fs::File>,
}

/// Phase 20-F4: decoded c-record bodies, content-hash keyed (records are
/// immutable — no invalidation, compaction-safe), FIFO-bounded. Absorbs the
/// sequential 128 KiB FUSE reads through one 1 MiB chunk: without it each
/// FUSE read re-reads the whole compressed record and re-decodes (the 20-F3
/// readback finding, +14.8% on a cold bulk read).
struct DecodeCache {
    map: HashMap<Hash, std::sync::Arc<Vec<u8>>>,
    order: std::collections::VecDeque<Hash>,
    cap: usize,
}

impl DecodeCache {
    fn get(&mut self, h: &Hash) -> Option<std::sync::Arc<Vec<u8>>> {
        self.map.get(h).cloned()
    }

    fn insert(&mut self, h: Hash, body: Vec<u8>) {
        if self.map.contains_key(&h) {
            return;
        }
        while self.map.len() >= self.cap {
            let Some(victim) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&victim);
        }
        self.order.push_back(h);
        self.map.insert(h, std::sync::Arc::new(body));
    }
}

/// The 20-F4 cache bound: 32 decoded chunks ≈ 32 MiB per store — generous
/// for the sequential-read pattern it exists for (1–2 hot entries).
const DECODE_CACHE_CAP: usize = 32;

/// p69: the measurements a successful `PackStore::compact_meta` leaves for
/// the caller's one-line summary (memsnap compact-meta).
#[derive(Clone, Debug)]
pub struct CompactMetaReport {
    /// C = min(mem.idx.b_len, data.idx.b_len): the dropped prefix's end.
    pub cutoff: u64,
    /// Bytes dropped from meta.log (cutoff − magic).
    pub reclaimed: u64,
    /// The new meta.log length.
    pub meta_len: u64,
    /// Live branch heads re-carried into the new prefix.
    pub carried_heads: usize,
    /// mem.idx's meta.log coverage (b_len), before → after the rebase.
    pub mem_b_len: (u64, u64),
    /// data.idx's meta.log coverage (b_len), before → after the rebase.
    pub data_b_len: (u64, u64),
    /// The version file's transition (old → new, newline-free).
    pub version: (String, String),
}

/// p69: `PackStore::compact_meta`'s outcome.
#[derive(Clone, Debug)]
pub enum CompactMetaOutcome {
    /// The dead prefix was dropped and every cache rebased.
    Done(CompactMetaReport),
    /// Nothing to do (no adoptable table pair → no provably dead prefix,
    /// or the reclaimable span is below the caller's threshold): the store
    /// is untouched, the version file included.
    Noop(String),
}

pub struct PackStore {
    root: PathBuf,
    ref_mutation: Mutex<()>,
    /// None until init_layout completes.
    append: Mutex<Option<AppendState>>,
    read: RwLock<ReadState>,
    /// Serializes this store's .idx table writes (the merge cadence and
    /// compact's fresh tables). The write tmp is named by pid alone, so two
    /// writers on one root truncate each other's in-flight table and adopt a
    /// 0-byte one — a SIGBUS in the mmap prober. Always taken AFTER
    /// ref_mutation / append and BEFORE any read-state lock.
    idx_write: Mutex<()>,
    /// Phase 20: this store's records may use the compressed encoding
    /// (version "3\n"); set from the version file at open, from the
    /// AGENTVFS_STORE_ZSTD env at creation (default ON since p117;
    /// =0/off/false opts out — see default_compress).
    compress: std::sync::atomic::AtomicBool,
    /// Phase 23: this store names chunked blobs by the manifest-body hash
    /// (version "4\n"/"5\n"); set from the version file at open, from the
    /// AGENTVFS_STORE_V4 env at creation.
    identity_v4: std::sync::atomic::AtomicBool,
    /// Phase 20-F4: decoded c-chunk bodies (bounded; see DecodeCache).
    decode_cache: Mutex<DecodeCache>,
    /// p68: the ON-DISK data.idx table's recorded meta.log coverage, as
    /// adopted at open (MAGIC_LEN when no table was adopted). The FS merge
    /// cadence's lag baseline; advanced only by a successful merge
    /// (single-writer-sequenced: write_ref and compact).
    idx_meta_end: std::sync::atomic::AtomicU64,
    /// Group commit: bumped after every completed append to data.pack /
    /// meta.log, under the append lock. `sync_to` makes everything up to a
    /// given sequence durable.
    write_seq: std::sync::atomic::AtomicU64,
    /// Group-commit coordination: what is already durable, whether a batch
    /// is running, and whether a batch ever failed (fail-stop).
    sync_state: Mutex<SyncState>,
    sync_cv: std::sync::Condvar,
}

/// Group-commit bookkeeping (see `PackStore::sync_to`).
#[derive(Default)]
struct SyncState {
    /// Every append with a sequence at or below this is durable.
    synced_seq: u64,
    /// The data file identity and length covered by the last successful batch.
    synced_data: Option<(u64, u64, u64)>,
    /// A batch is running; other callers wait instead of starting one.
    syncing: bool,
    /// A batch failed: the store refuses every further mutation.
    failed: bool,
}

/// Live writer-lock handles, so a refused open can name the handle that is
/// still holding the flock and say whether its `Drop` ever ran.
static WRITER_LOCK_HANDLES: Mutex<Vec<(u64, String, std::thread::ThreadId)>> =
    Mutex::new(Vec::new());
static WRITER_LOCK_NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
/// Bounded acquire/release history: a holder that is already gone by the time
/// a refused open reports is only visible here. Every entry is prefixed with
/// microseconds since WRITER_LOCK_EPOCH.
static WRITER_LOCK_EVENTS: Mutex<std::collections::VecDeque<String>> =
    Mutex::new(std::collections::VecDeque::new());
const WRITER_LOCK_EVENTS_CAP: usize = 64;
/// Monotonic clock base for the event ring. An `Instant` cannot step
/// backwards, so a wall-clock adjustment can never make a later event look
/// earlier than one that preceded it.
static WRITER_LOCK_EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn writer_lock_event(kind: &str, id: u64, root: &Path) {
    if let Ok(mut events) = WRITER_LOCK_EVENTS.lock() {
        // Read the clock INSIDE the critical section: ring order is then
        // timestamp order even when two threads record at once.
        let at = WRITER_LOCK_EPOCH
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_micros();
        if events.len() == WRITER_LOCK_EVENTS_CAP {
            events.pop_front();
        }
        events.push_back(format!(
            "+{at}us {kind} handle {id} root {} tid {:?}",
            root.display(),
            std::thread::current().id()
        ));
    }
}

/// The store root's single-writer flock (WRITER_LOCK_FILE). Registers itself
/// on creation and deregisters on drop, so a leaked handle is visible.
struct WriterLock {
    /// Owns the lock fd; nothing reads it, closing it is the point. `None`
    /// once `Drop` has closed it.
    file: Option<std::fs::File>,
    id: u64,
    root: String,
}

impl WriterLock {
    fn new(file: std::fs::File, root: &Path) -> Self {
        let id = WRITER_LOCK_NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut registry) = WRITER_LOCK_HANDLES.lock() {
            registry.push((id, root.display().to_string(), std::thread::current().id()));
        }
        writer_lock_event("acquire", id, root);
        Self {
            file: Some(file),
            id,
            root: root.display().to_string(),
        }
    }
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        // Close the fd FIRST — that is what releases the flock — so neither
        // the registry nor the event ring can claim the lock is free while
        // this handle still holds it. A refused open that lands before this
        // point still sees an acquire with no matching release.
        drop(self.file.take());
        if let Ok(mut registry) = WRITER_LOCK_HANDLES.lock() {
            registry.retain(|(id, _, _)| *id != self.id);
        }
        writer_lock_event("release", self.id, Path::new(&self.root));
    }
}

/// Diagnostic for a refused open. `own_fd` is the lock fd THIS call just
/// opened, so it is excluded: anything else holding the file names the real
/// holder. Reports other fds in this process (tolerating a `(deleted)`
/// suffix), the registered live handles for this root, and any OTHER process
/// with the file open — a flock is per open file description, so a child that
/// outlives its parent keeps it.
fn writer_lock_fds(root: &Path, own_fd: i32) -> String {
    let target = root.join(WRITER_LOCK_FILE).display().to_string();
    let matches = |link: &str| link == target || link.starts_with(&format!("{target} "));

    let mut mine = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc/self/fd") {
        for entry in entries.flatten() {
            let fd = entry.file_name().to_string_lossy().to_string();
            if fd.parse::<i32>().ok() == Some(own_fd) {
                continue;
            }
            let Ok(link) = std::fs::read_link(entry.path()) else {
                continue;
            };
            let link = link.display().to_string();
            if matches(&link) {
                mine.push(format!("fd {fd} -> {link}"));
            }
        }
    }

    let mut others = Vec::new();
    if let Ok(processes) = std::fs::read_dir("/proc") {
        for process in processes.flatten() {
            let pid = process.file_name().to_string_lossy().to_string();
            if !pid.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let Ok(fds) = std::fs::read_dir(process.path().join("fd")) else {
                continue;
            };
            for fd in fds.flatten() {
                let Ok(link) = std::fs::read_link(fd.path()) else {
                    continue;
                };
                let link = link.display().to_string();
                if matches(&link) {
                    let status = std::fs::read_to_string(process.path().join("status"))
                        .unwrap_or_default();
                    let field = |key: &str| {
                        status
                            .lines()
                            .find(|line| line.starts_with(key))
                            .and_then(|line| line.split(':').nth(1))
                            .unwrap_or("?")
                            .trim()
                            .to_string()
                    };
                    // ppid + start time separate "our own child" from a
                    // leftover process of an earlier run.
                    let (holder_ppid, holder_start) = proc_stat_fields(&pid);
                    others.push(format!(
                        "pid {pid} (name {}) ppid {} start {} state {} fd {}",
                        field("Name:"),
                        holder_ppid,
                        holder_start,
                        field("State:"),
                        fd.file_name().to_string_lossy()
                    ));
                }
            }
        }
    }

    let live: Vec<String> = WRITER_LOCK_HANDLES
        .lock()
        .map(|registry| {
            registry
                .iter()
                .filter(|(_, registered_root, _)| registered_root == &root.display().to_string())
                .map(|(id, _, tid)| format!("handle {id} created on {tid:?}"))
                .collect()
        })
        .unwrap_or_default();
    // The kernel's own lock table names the holder by pid and inode, even
    // when its fd is invisible to /proc (another user, another namespace).
    let mut kernel = Vec::new();
    let lockfile_state = match std::fs::metadata(root.join(WRITER_LOCK_FILE)) {
        Ok(meta) => {
            use std::os::unix::fs::MetadataExt;
            let want = format!(
                "{:02x}:{:02x}:{}",
                (meta.dev() >> 8) & 0xff,
                meta.dev() & 0xff,
                meta.ino()
            );
            if let Ok(locks) = std::fs::read_to_string("/proc/locks") {
                for line in locks.lines() {
                    if line.contains(&want) {
                        kernel.push(line.trim().to_string());
                    }
                }
            }
            format!("stat ok ({want})")
        }
        Err(error) => format!("stat FAILED: {error}"),
    };

    // Only this root's events: an acquire with no matching release at the
    // moment of the conflict would be the in-process holder.
    let root_display = root.display().to_string();
    let history: Vec<String> = WRITER_LOCK_EVENTS
        .lock()
        .map(|events| {
            events
                .iter()
                .filter(|event| event.contains(&root_display))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let (_, own_start) = proc_stat_fields(&std::process::id().to_string());
    format!(
        "; own fd {own_fd} excluded; this pid {} start {own_start}; other fds here: {mine:?}; registered live handles: {live:?}; other processes: {others:?}; lockfile {lockfile_state}; /proc/locks on this inode: {kernel:?}; recent lock events: {history:?}",
        std::process::id()
    )
}

/// (ppid, start time in clock ticks) from /proc/<pid>/stat. The comm field can
/// contain spaces and parentheses, so everything is taken after the last ')'.
fn proc_stat_fields(pid: &str) -> (String, String) {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return ("?".into(), "?".into());
    };
    let Some(end) = stat.rfind(')') else {
        return ("?".into(), "?".into());
    };
    let fields: Vec<&str> = stat[end + 2..].split(' ').collect();
    (
        fields.get(1).unwrap_or(&"?").to_string(),
        fields.get(19).unwrap_or(&"?").to_string(),
    )
}

fn lock_poisoned(name: &str) -> CasError {
    CasError::InvalidInput(format!("{name} lock poisoned"))
}

fn not_initialized() -> CasError {
    CasError::InvalidInput("pack store not initialized (init_layout) or opened read-only".into())
}

/// blake3(bytes)[..8] as u64 LE — the record checksum (spec: the store's
/// hash doubles as the record checksum; no new crate dependency).
fn checksum8(bytes: &[u8]) -> u64 {
    let digest = blake3::hash(bytes);
    let mut b = [0u8; 8];
    b.copy_from_slice(&digest.as_bytes()[..8]);
    u64::from_le_bytes(b)
}

/// The two mode axes recorded in the pack `version` file: the record
/// encoding (Phase 20 compression) and the chunked-blob content identity
/// (Phase 23 v4). One store, one mode — chosen at creation, read at open,
/// never a per-open flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackMode {
    /// Records may use the seekable-compressed encoding (c-tags).
    pub compress: bool,
    /// Chunked blobs are named by the manifest-body hash (v4 identity).
    pub identity_v4: bool,
}

/// Phase 20/23: parse the store `version` file — Some(mode) for a supported
/// pack layout, None for anything else (callers format the not-a-pack-store
/// error with the root path they have; an unknown version is how old
/// binaries refuse newer stores — fail closed). p69: "6\n".."9\n" map to
/// the SAME modes as "2\n".."5\n" — the compacted-meta forms are
/// byte-identical layouts; the distinct values exist only so pre-p69
/// binaries refuse a prefix-compacted store (fail closed).
fn version_mode(content: &[u8]) -> Option<PackMode> {
    match content {
        b"2\n" | b"6\n" => Some(PackMode {
            compress: false,
            identity_v4: false,
        }),
        b"3\n" | b"7\n" => Some(PackMode {
            compress: true,
            identity_v4: false,
        }),
        b"4\n" | b"8\n" => Some(PackMode {
            compress: false,
            identity_v4: true,
        }),
        b"5\n" | b"9\n" => Some(PackMode {
            compress: true,
            identity_v4: true,
        }),
        _ => None,
    }
}

/// p117: whether a NEWLY created store compresses (the creation-time
/// default; the version file is the store property from then on). On by
/// default; AGENTVFS_STORE_ZSTD=0/off/false opts out. The memsnap bin's
/// synthetic fetch-target stores read the same default so a flipped fleet
/// stays one encoding.
pub fn default_compress() -> bool {
    std::env::var_os("AGENTVFS_STORE_ZSTD")
        .map(|v| v != "0" && v != "off" && v != "false")
        .unwrap_or(true)
}

/// p69: the version file's compacted-meta form — the base version + 4
/// ("2\n"→"6\n" .. "5\n"→"9\n"), or the value unchanged when already ≥ 6
/// (a re-compaction of a compacted store keeps it). None for anything
/// version_mode rejects.
fn compacted_version(content: &[u8]) -> Option<&'static [u8; 2]> {
    match content {
        b"2\n" | b"6\n" => Some(b"6\n"),
        b"3\n" | b"7\n" => Some(b"7\n"),
        b"4\n" | b"8\n" => Some(b"8\n"),
        b"5\n" | b"9\n" => Some(b"9\n"),
        _ => None,
    }
}

/// write_all over an IoSlice list, absorbing the short writes
/// write_vectored is allowed to return. (std's write_all_vectored is
/// unstable on this toolchain, hence the local loop.)
fn write_all_vectored(
    f: &mut std::fs::File,
    mut iov: &mut [std::io::IoSlice<'_>],
) -> std::io::Result<()> {
    while !iov.is_empty() {
        match f.write_vectored(iov) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "write_vectored wrote zero bytes",
                ))
            }
            Ok(n) => std::io::IoSlice::advance_slices(&mut iov, n),
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// ---- p112: mem-GC anchors + fork-child pins -------------------------------

/// p112: what a GC sweep moved (reporting; the verb returns it as JSON).
#[derive(Clone, Copy, Debug, Default)]
pub struct GcOutcome {
    pub data_bytes_before: u64,
    pub data_bytes_after: u64,
    pub mem_bytes_reclaimed: u64,
    pub fs_objects_kept: usize,
}

/// p112: append one (fs_root, mman_hash) anchor when a manifest lands — the
/// mem-GC reachability edge. Append + fsync; swept to live anchors at GC
/// time. Free function: the writer is the memsnap land side (MemStore),
/// the reader the GC (PackStore) — both key off the store root.
pub(crate) fn append_mem_anchor(root: &Path, fs_root: &Hash, mman: &Hash) -> Result<()> {
    let path = root.join(MEM_ANCHORS_FILE);
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(CasError::Io)?;
    if f.metadata().map_err(CasError::Io)?.len() == 0 {
        f.write_all(MEM_ANCHORS_MAGIC).map_err(CasError::Io)?;
    }
    let mut rec = [0u8; 64];
    rec[..32].copy_from_slice(&fs_root.0);
    rec[32..].copy_from_slice(&mman.0);
    f.write_all(&rec).map_err(CasError::Io)?;
    #[cfg(test)]
    crate::sync_seam::note(crate::sync_seam::SyncKind::MemAnchor);
    f.sync_all().map_err(CasError::Io)?;
    Ok(())
}

/// p112: every complete (fs_root, mman_hash) anchor in append order; a torn
/// tail is dropped (the next land re-writes its anchor). A missing file is
/// an empty set.
pub(crate) fn read_mem_anchors(root: &Path) -> Result<Vec<(Hash, Hash)>> {
    let path = root.join(MEM_ANCHORS_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(CasError::Io(e)),
    };
    if bytes.len() < MEM_ANCHORS_MAGIC.len()
        || bytes[..MEM_ANCHORS_MAGIC.len()] != MEM_ANCHORS_MAGIC[..]
    {
        return Err(CasError::Corrupt("mem-anchors: bad magic".into()));
    }
    let mut out = Vec::new();
    for rec in bytes[MEM_ANCHORS_MAGIC.len()..].chunks_exact(64) {
        let mut r = [0u8; 32];
        let mut m = [0u8; 32];
        r.copy_from_slice(&rec[..32]);
        m.copy_from_slice(&rec[32..]);
        out.push((Hash(r), Hash(m)));
    }
    Ok(out)
}

/// Bounded pin-operation history. A scan that conflicts with a pin whose
/// holder opened and closed it microseconds ago can only be explained from
/// here — by the time the conflict is reported the fd and `/proc/locks`
/// views are already empty. Entries are prefixed with monotonic micros.
static PIN_EVENTS: Mutex<std::collections::VecDeque<String>> =
    Mutex::new(std::collections::VecDeque::new());
const PIN_EVENTS_CAP: usize = 128;
static PIN_EVENTS_EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
/// Pins this process created and may still hold: (path, fd, creating tid).
/// A `File`'s close is not observable from here, so release is inferred by
/// checking whether the fd still points at the pin.
static PIN_HELD: Mutex<Vec<(String, i32, String)>> = Mutex::new(Vec::new());

fn pin_event(kind: &str, path: &Path) {
    if let Ok(mut events) = PIN_EVENTS.lock() {
        // Clock read INSIDE the critical section: ring order is timestamp
        // order even when two threads record at once.
        let at = PIN_EVENTS_EPOCH
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_micros();
        if events.len() == PIN_EVENTS_CAP {
            events.pop_front();
        }
        events.push_back(format!(
            "+{at}us {kind} {} tid {:?}",
            path.display(),
            std::thread::current().id()
        ));
    }
}

/// Record a `create-release` for every tracked pin whose fd no longer points
/// at it. Called after a create-lock and before the ring is dumped.
fn pin_reconcile_releases() {
    let gone: Vec<(String, i32, String)> = {
        let Ok(mut held) = PIN_HELD.lock() else {
            return;
        };
        let mut gone = Vec::new();
        held.retain(|(path, fd, tid)| {
            let still = std::fs::read_link(format!("/proc/self/fd/{fd}"))
                .map(|link| link.display().to_string() == *path)
                .unwrap_or(false);
            if !still {
                gone.push((path.clone(), *fd, tid.clone()));
            }
            still
        });
        gone
    };
    for (path, fd, tid) in gone {
        pin_event(
            &format!("create-release fd {fd} (created on {tid})"),
            Path::new(&path),
        );
    }
}

/// The ring entries for one pin path, oldest first (last 12), after folding
/// in any releases that happened since the last event.
fn pin_recent_events(path: &Path) -> String {
    pin_reconcile_releases();
    let target = path.display().to_string();
    let (total, recent): (usize, Vec<String>) = PIN_EVENTS
        .lock()
        .map(|events| {
            let matching: Vec<String> = events
                .iter()
                .filter(|event| event.contains(&target))
                .cloned()
                .collect();
            let total = matching.len();
            let tail: Vec<String> = matching
                .into_iter()
                .rev()
                .take(12)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            (total, tail)
        })
        .unwrap_or((0, Vec::new()));
    format!("; recent pin events ({total}): {recent:?}")
}

/// p112: create the child's pin in the parent's store dir and hold its
/// flock; the returned File keeps the pin alive (dropping it releases the
/// lock — the pin goes stale, its roots stay protected). Content: every
/// protected root, 32 B each — the complete closure the child can ever
/// reference (its fork point's live head set; a child can never name
/// parent objects appended after its open).
///
/// Race closure (with the GC side in ObjectStore::gc): pin creation rides
/// a SHARED lock on `pins.lock` while the GC holds it EXCLUSIVE across the
/// sweep — a child arriving mid-sweep blocks until the sweep ends, then
/// pins the parent's current heads (always GC-safe); a child pinned before
/// the sweep is seen by the pin scan (its live flock) and the GC refuses.
pub(crate) fn create_store_pin(
    parent_root: &Path,
    child_id: &str,
    roots: &[Hash],
) -> Result<std::fs::File> {
    if child_id.is_empty()
        || !child_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        return Err(CasError::InvalidInput(format!(
            "pin id '{child_id}' is not [A-Za-z0-9._-]+"
        )));
    }
    let dir = parent_root.join(PINS_DIR);
    std::fs::create_dir_all(&dir).map_err(CasError::Io)?;
    let dirlock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(PINS_LOCK_FILE))
        .map_err(CasError::Io)?;
    dirlock.lock_shared().map_err(CasError::Io)?;
    let path = dir.join(child_id);
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .map_err(CasError::Io)?;
    pin_event("create-open", &path);
    let mut content = Vec::with_capacity(roots.len() * 32);
    for r in roots {
        content.extend_from_slice(&r.0);
    }
    f.write_all(&content).map_err(CasError::Io)?;
    f.sync_all().map_err(CasError::Io)?;
    // Loud, never blocking: a live pin with the same id means another live
    // mount owns it (a same-process second mount would otherwise deadlock
    // on the flock, since flock is per open file description).
    match f.try_lock() {
        Ok(()) => {}
        Err(error) => {
            pin_event(&format!("create-lock-failed {error:?}"), &path);
            return Err(CasError::InvalidInput(format!(
                "pin id '{child_id}' is already held by a live mount"
            )));
        }
    }
    {
        use std::os::unix::io::AsRawFd;
        let fd = f.as_raw_fd();
        if let Ok(mut held) = PIN_HELD.lock() {
            held.push((
                path.display().to_string(),
                fd,
                format!("{:?}", std::thread::current().id()),
            ));
        }
    }
    pin_event("create-lock", &path);
    pin_reconcile_releases();
    drop(dirlock); // the shared hold ends; the pin's own flock persists
    Ok(f)
}
/// p112: scan a store's pins dir → (protected roots, live-pin count). A
/// flock-held pin means a live child — the GC refuses to run. A stale pin
/// (unlocked) contributes its recorded roots and GC proceeds.
pub(crate) fn collect_store_pins(root: &Path) -> Result<(Vec<Hash>, usize)> {
    let dir = root.join(PINS_DIR);
    let mut roots = Vec::new();
    let mut live = 0usize;
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((roots, 0)),
        Err(e) => return Err(CasError::Io(e)),
    };
    for entry in entries {
        let entry = entry.map_err(CasError::Io)?;
        if !entry.file_type().map_err(CasError::Io)?.is_file() {
            continue;
        }
        // the pins.lock mutex is not a pin (the GC holds it exclusively
        // across the sweep — scanning it would always look "live")
        if entry.file_name() == PINS_LOCK_FILE {
            continue;
        }
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(entry.path())
            .map_err(CasError::Io)?;
        pin_event("scan-open", &entry.path());
        // A pin that looks live can be a fork window: a child spawned with
        // `pre_exec` (merge_plugins) inherits this process's fds between fork
        // and exec, so a flock whose owner already closed its fd stays held
        // for microseconds (CLOEXEC closes the inherited fd only at exec).
        // Retry a bounded handful of times before declaring the pin live — a
        // genuinely live pin still conflicts after the retries, so the
        // fail-closed rule is unchanged.
        const PIN_LOCK_ATTEMPTS: u32 = 8;
        const PIN_LOCK_BACKOFF: std::time::Duration = std::time::Duration::from_millis(2);
        let mut attempt = 0u32;
        let outcome = loop {
            match f.try_lock() {
                Ok(()) => break Ok(()),
                Err(std::fs::TryLockError::WouldBlock) => {
                    attempt += 1;
                    if attempt >= PIN_LOCK_ATTEMPTS {
                        break Err(std::fs::TryLockError::WouldBlock);
                    }
                    std::thread::sleep(PIN_LOCK_BACKOFF);
                }
                Err(other) => break Err(other),
            }
        };
        match outcome {
            Ok(()) => {
                // Stale pin: the lock was free. Read its roots, then release.
                pin_event("scan-lock", &entry.path());
                let bytes = std::fs::read(entry.path()).map_err(CasError::Io)?;
                for rec in bytes.chunks_exact(32) {
                    let mut h = [0u8; 32];
                    h.copy_from_slice(rec);
                    roots.push(Hash(h));
                }
                let _ = f.unlock();
                pin_event("scan-unlock", &entry.path());
            }
            // A live child holds it: EWOULDBLOCK is the real conflict and
            // the GC must refuse. Named (not `Err(_)`) so an errno can
            // never be mistaken for a holder silently.
            Err(std::fs::TryLockError::WouldBlock) => {
                live += 1;
                pin_event(
                    &format!("scan-conflict after {attempt} attempts"),
                    &entry.path(),
                );
                eprintln!(
                    "agentvfs: collect_store_pins: pin '{}' is LIVE (try_lock EWOULDBLOCK, errno 11, {attempt} attempts); gc will refuse{}{}",
                    entry.path().display(),
                    pin_lock_holders(&entry.path()),
                    pin_recent_events(&entry.path())
                );
            }
            // NOT a conflict: an errno (ENOLCK, EINTR, EACCES, ...). Fail
            // closed exactly as before — count it live — but say what
            // actually happened, so a spurious "live child pin" refusal is
            // distinguishable from a real holder.
            Err(std::fs::TryLockError::Error(error)) => {
                live += 1;
                pin_event("scan-error", &entry.path());
                eprintln!(
                    "agentvfs: collect_store_pins: pin '{}' try_lock FAILED: {error} (kind {:?}, errno {:?}); counting it live",
                    entry.path().display(),
                    error.kind(),
                    error.raw_os_error()
                );
            }
        }
    }
    Ok((roots, live))
}

/// Diagnostic for a pin that looks live: WHO holds its flock? Lists this
/// process's fds on the pin, the tasks whose fd table shows them (the only
/// thread-level view `/proc` offers), the kernel's own lock rows for the
/// pin's inode, and any OTHER process with the file open. Runs only on the
/// rare conflict branch, so the scan cost never touches the normal path.
fn pin_lock_holders(path: &Path) -> String {
    const TASK_REPORT_CAP: usize = 16;
    let target = path.display().to_string();
    let matches = |link: &str| link == target || link.starts_with(&format!("{target} "));

    let mut mine: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc/self/fd") {
        for entry in entries.flatten() {
            let Ok(link) = std::fs::read_link(entry.path()) else {
                continue;
            };
            let link = link.display().to_string();
            if matches(&link) {
                mine.push(format!(
                    "fd {} -> {link}",
                    entry.file_name().to_string_lossy()
                ));
            }
        }
    }

    // Threads: a tid whose fd table lists the pin. Threads sharing one
    // files_struct all show it, so this narrows the holder only when some
    // thread has its own table — the count still says which.
    let mut tasks: Vec<String> = Vec::new();
    let mut task_total = 0usize;
    if let Ok(entries) = std::fs::read_dir("/proc/self/task") {
        for entry in entries.flatten() {
            let tid = entry.file_name().to_string_lossy().to_string();
            let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
                continue;
            };
            let mut hit: Vec<String> = Vec::new();
            for fd in fds.flatten() {
                let Ok(link) = std::fs::read_link(fd.path()) else {
                    continue;
                };
                if matches(&link.display().to_string()) {
                    hit.push(fd.file_name().to_string_lossy().to_string());
                }
            }
            if hit.is_empty() {
                continue;
            }
            task_total += 1;
            if tasks.len() < TASK_REPORT_CAP {
                let comm =
                    std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
                tasks.push(format!("tid {tid} ({}) fds {hit:?}", comm.trim()));
            }
        }
    }

    // The kernel's lock table names the holder by pid and inode, even when
    // its fd is invisible here (another user, another namespace).
    let mut kernel: Vec<String> = Vec::new();
    let pin_state = match std::fs::metadata(path) {
        Ok(meta) => {
            use std::os::unix::fs::MetadataExt;
            let want = format!(
                "{:02x}:{:02x}:{}",
                (meta.dev() >> 8) & 0xff,
                meta.dev() & 0xff,
                meta.ino()
            );
            if let Ok(locks) = std::fs::read_to_string("/proc/locks") {
                for line in locks.lines() {
                    if line.contains(&want) {
                        kernel.push(line.trim().to_string());
                    }
                }
            }
            format!("stat ok ({want})")
        }
        Err(error) => format!("stat FAILED: {error}"),
    };

    let own_pid = std::process::id().to_string();
    let mut others: Vec<String> = Vec::new();
    if let Ok(processes) = std::fs::read_dir("/proc") {
        for process in processes.flatten() {
            let pid = process.file_name().to_string_lossy().to_string();
            if !pid.chars().all(|c| c.is_ascii_digit()) || pid == own_pid {
                continue;
            }
            let Ok(fds) = std::fs::read_dir(process.path().join("fd")) else {
                continue;
            };
            for fd in fds.flatten() {
                let Ok(link) = std::fs::read_link(fd.path()) else {
                    continue;
                };
                if !matches(&link.display().to_string()) {
                    continue;
                }
                let status =
                    std::fs::read_to_string(process.path().join("status")).unwrap_or_default();
                let field = |key: &str| {
                    status
                        .lines()
                        .find(|line| line.starts_with(key))
                        .and_then(|line| line.split(':').nth(1))
                        .unwrap_or("?")
                        .trim()
                        .to_string()
                };
                let (ppid, start) = proc_stat_fields(&pid);
                others.push(format!(
                    "pid {pid} (name {}) ppid {ppid} start {start} state {} fd {}",
                    field("Name:"),
                    field("State:"),
                    fd.file_name().to_string_lossy()
                ));
            }
        }
    }

    format!(
        "; this pid {own_pid} tid {:?}; fds here: {mine:?}; tasks holding them ({task_total}): {tasks:?}; pin {pin_state}; /proc/locks on this inode: {kernel:?}; other processes: {others:?}",
        std::thread::current().id()
    )
}

pub(crate) fn encode_data_record(tag: &[u8], body: &[u8]) -> Result<Vec<u8>> {
    if tag.len() > u8::MAX as usize {
        return Err(CasError::InvalidInput(
            "object tag exceeds u8 length".into(),
        ));
    }
    let payload_len = 1 + tag.len() + body.len();
    if payload_len > u32::MAX as usize {
        return Err(CasError::InvalidInput(
            "object too large for a pack record".into(),
        ));
    }
    let mut rec = Vec::with_capacity(DATA_RECORD_OVERHEAD as usize + payload_len);
    frame_data_record_into(tag, body, &mut rec)?;
    Ok(rec)
}

/// Frame one data record onto `out`: magic ‖ le32 payload_len ‖ u8 tag_len
/// ‖ tag ‖ body ‖ le64 checksum8 — the exact bytes encode_data_record
/// returns, shared by the batch flush and the p108 parallel land's workers
/// so all framing sites produce identical bytes by construction.
pub(crate) fn frame_data_record_into(tag: &[u8], body: &[u8], out: &mut Vec<u8>) -> Result<()> {
    if tag.len() > u8::MAX as usize {
        return Err(CasError::InvalidInput(
            "object tag exceeds u8 length".into(),
        ));
    }
    let payload_len = 1 + tag.len() + body.len();
    if payload_len > u32::MAX as usize {
        return Err(CasError::InvalidInput(
            "object too large for a pack record".into(),
        ));
    }
    let rec_start = out.len();
    out.extend_from_slice(RECORD_MAGIC);
    out.extend_from_slice(&(payload_len as u32).to_le_bytes());
    out.push(tag.len() as u8);
    out.extend_from_slice(tag);
    out.extend_from_slice(body);
    let c = checksum8(&out[rec_start..]);
    out.extend_from_slice(&c.to_le_bytes());
    Ok(())
}

fn encode_meta_envelope(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut rec = Vec::with_capacity(META_ENVELOPE_OVERHEAD as usize + payload.len());
    rec.push(kind);
    rec.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    rec.extend_from_slice(payload);
    let c = checksum8(&rec);
    rec.extend_from_slice(&c.to_le_bytes());
    rec
}

fn encode_index_record(hash: &Hash, offset: u64, record_len: u64) -> Vec<u8> {
    let mut p = Vec::with_capacity(INDEX_PAYLOAD_LEN);
    p.extend_from_slice(&hash.0);
    p.extend_from_slice(&offset.to_le_bytes());
    p.extend_from_slice(&record_len.to_le_bytes());
    encode_meta_envelope(META_KIND_INDEX, &p)
}

fn encode_head_record(name: &str, root: &Hash, seqno: u64, data_sync_offset: u64) -> Vec<u8> {
    let mut p = Vec::with_capacity(2 + name.len() + 32 + 8 + 8);
    p.extend_from_slice(&(name.len() as u16).to_le_bytes());
    p.extend_from_slice(name.as_bytes());
    p.extend_from_slice(&root.0);
    p.extend_from_slice(&seqno.to_le_bytes());
    p.extend_from_slice(&data_sync_offset.to_le_bytes());
    encode_meta_envelope(META_KIND_HEAD, &p)
}

enum MetaRecord {
    Index {
        hash: Hash,
        offset: u64,
        record_len: u64,
    },
    Head {
        name: String,
        root: Hash,
        seqno: u64,
        data_sync_offset: u64,
    },
    /// Phase 9a: hash → (offset, len) in mem.pack. The FS recovery keeps
    /// these in the meta prefix (position-advancing) but never indexes them;
    /// MemStore re-harvests them against mem.pack's own scanned extent.
    IndexMem {
        hash: Hash,
        offset: u64,
        record_len: u64,
    },
}

/// Parse the envelope at `pos`. Ok(Some) = valid record and its total length;
/// Ok(None) = torn or garbage tail (stop the prefix scan here); Err = io
/// failure (not a crash signature — propagated).
fn parse_meta_envelope_with(
    mut read_at: impl FnMut(u64, &mut [u8]) -> std::io::Result<()>,
    pos: u64,
    file_len: u64,
) -> Result<Option<(MetaRecord, u64)>> {
    if pos + 5 > file_len {
        return Ok(None);
    }
    let mut hdr = [0u8; 5];
    read_at(pos, &mut hdr)?;
    let kind = hdr[0];
    if kind != META_KIND_INDEX && kind != META_KIND_HEAD && kind != META_KIND_INDEX_MEM {
        return Ok(None);
    }
    let payload_len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as u64;
    if payload_len > MAX_META_PAYLOAD {
        return Ok(None);
    }
    let total = META_ENVELOPE_OVERHEAD + payload_len;
    if pos + total > file_len {
        return Ok(None);
    }
    let mut rest = vec![0u8; (payload_len + 8) as usize];
    read_at(pos + 5, &mut rest)?;
    let (payload, cksum) = rest.split_at(payload_len as usize);
    let mut h = blake3::Hasher::new();
    h.update(&hdr);
    h.update(payload);
    if h.finalize().as_bytes()[..8] != cksum[..] {
        return Ok(None);
    }
    let rec =
        match kind {
            k if k == META_KIND_INDEX || k == META_KIND_INDEX_MEM => {
                if payload.len() != INDEX_PAYLOAD_LEN {
                    return Ok(None);
                }
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&payload[..32]);
                let offset =
                    u64::from_le_bytes(payload[32..40].try_into().map_err(|_| {
                        CasError::Corrupt("meta index record: offset field".into())
                    })?);
                let record_len = u64::from_le_bytes(payload[40..48].try_into().map_err(|_| {
                    CasError::Corrupt("meta index record: record_len field".into())
                })?);
                if k == META_KIND_INDEX_MEM {
                    MetaRecord::IndexMem {
                        hash: Hash(hash),
                        offset,
                        record_len,
                    }
                } else {
                    MetaRecord::Index {
                        hash: Hash(hash),
                        offset,
                        record_len,
                    }
                }
            }
            _ => {
                // Head: name_len u16 ‖ name ‖ root(32) ‖ seqno(8) ‖ dso(8).
                if payload.len() < 2 + 32 + 8 + 8 {
                    return Ok(None);
                }
                let name_len = u16::from_le_bytes([payload[0], payload[1]]) as usize;
                if payload.len() != 2 + name_len + 32 + 8 + 8 {
                    return Ok(None);
                }
                let name = match std::str::from_utf8(&payload[2..2 + name_len]) {
                    Ok(n) => n.to_string(),
                    Err(_) => return Ok(None),
                };
                let base = 2 + name_len;
                let mut root = [0u8; 32];
                root.copy_from_slice(&payload[base..base + 32]);
                let seqno = u64::from_le_bytes(
                    payload[base + 32..base + 40]
                        .try_into()
                        .map_err(|_| CasError::Corrupt("meta head record: seqno field".into()))?,
                );
                let data_sync_offset =
                    u64::from_le_bytes(payload[base + 40..base + 48].try_into().map_err(|_| {
                        CasError::Corrupt("meta head record: data_sync_offset".into())
                    })?);
                MetaRecord::Head {
                    name,
                    root: Hash(root),
                    seqno,
                    data_sync_offset,
                }
            }
        };
    Ok(Some((rec, total)))
}

struct BufferedTail {
    file: std::fs::File,
    buf: Vec<u8>,
    start: u64,
    end: u64,
}

impl BufferedTail {
    fn new(file: std::fs::File) -> Self {
        Self {
            file,
            buf: vec![0; 1 << 20],
            start: 0,
            end: 0,
        }
    }

    fn read_at(&mut self, mut pos: u64, mut out: &mut [u8]) -> std::io::Result<()> {
        while !out.is_empty() {
            if pos < self.start || pos >= self.end {
                let read = self.file.read_at(&mut self.buf, pos)?;
                if read == 0 {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                self.start = pos;
                self.end = pos + read as u64;
            }
            let offset = (pos - self.start) as usize;
            let count = out.len().min((self.end - pos) as usize);
            out[..count].copy_from_slice(&self.buf[offset..offset + count]);
            pos += count as u64;
            out = &mut out[count..];
        }
        Ok(())
    }
}

fn parse_meta_envelope(
    file: &std::fs::File,
    pos: u64,
    file_len: u64,
) -> Result<Option<(MetaRecord, u64)>> {
    parse_meta_envelope_with(|at, buf| file.read_exact_at(buf, at), pos, file_len)
}

fn parse_meta_envelope_buffered(
    reader: &mut BufferedTail,
    pos: u64,
    file_len: u64,
) -> Result<Option<(MetaRecord, u64)>> {
    parse_meta_envelope_with(|at, buf| reader.read_at(at, buf), pos, file_len)
}

/// Validate framing + checksum of the data record at `pos`; returns its total
/// length. Ok(None) = incomplete/invalid record (torn tail or garbage);
/// Err = io failure.
fn scan_data_record_with(
    mut read_at: impl FnMut(u64, &mut [u8]) -> std::io::Result<()>,
    pos: u64,
    file_len: u64,
) -> Result<Option<u64>> {
    if pos + 8 > file_len {
        return Ok(None);
    }
    let mut hdr = [0u8; 8];
    read_at(pos, &mut hdr)?;
    if hdr[..4] != RECORD_MAGIC[..] {
        return Ok(None);
    }
    let payload_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
    let total = DATA_RECORD_OVERHEAD + payload_len;
    if pos + total > file_len {
        return Ok(None);
    }
    // Stream-hash the record bytes [pos, pos + 8 + payload_len).
    let mut h = blake3::Hasher::new();
    let mut remaining = 8 + payload_len;
    let mut off = pos;
    let mut chunk = [0u8; SCAN_CHUNK];
    while remaining > 0 {
        let n = remaining.min(SCAN_CHUNK as u64) as usize;
        read_at(off, &mut chunk[..n])?;
        h.update(&chunk[..n]);
        off += n as u64;
        remaining -= n as u64;
    }
    let mut expected = [0u8; 8];
    read_at(pos + 8 + payload_len, &mut expected)?;
    if h.finalize().as_bytes()[..8] != expected[..] {
        return Ok(None);
    }
    Ok(Some(total))
}

fn scan_data_record(file: &std::fs::File, pos: u64, file_len: u64) -> Result<Option<u64>> {
    scan_data_record_with(|at, buf| file.read_exact_at(buf, at), pos, file_len)
}

fn scan_data_record_buffered(
    reader: &mut BufferedTail,
    pos: u64,
    file_len: u64,
) -> Result<Option<u64>> {
    scan_data_record_with(|at, buf| reader.read_at(at, buf), pos, file_len)
}

struct RecoveredState {
    index: TieredIndex,
    heads: BTreeMap<String, HeadState>,
    /// The head anchor (last Head's data_sync_offset) at `meta_len`.
    d0: u64,
    data_len: u64,
    meta_len: u64,
}

/// A trusted prefix adopted from a valid cache: meta.log envelopes before
/// `meta_len` and data.pack records before `data_len` are not re-parsed;
/// the scan state starts from the cached index/heads. p68: the index is
/// the two-tier form — an adopted data.idx table is the base and the
/// scanned tail appends to the delta (a pre-p68 index.snap is the
/// migration fallback: its whole map becomes the delta over an empty
/// base).
struct TrustedBase {
    d0: u64,
    data_len: u64,
    meta_len: u64,
    index: TieredIndex,
    heads: BTreeMap<String, HeadState>,
}

/// Open-path recovery (spec: Recovery). Both files' magics are already
/// validated by the caller. Truncates both files to the consistent prefix.
fn recover(
    data: &std::fs::File,
    meta: &std::fs::File,
    base: Option<TrustedBase>,
) -> Result<RecoveredState> {
    let recovered = scan_consistent_prefix_from(data, meta, base)?;
    // Truncate crash garbage. The removed bytes were never fsynced, so no
    // fsync is owed here; the next checkpoint covers the kept prefix.
    data.set_len(recovered.data_len)?;
    meta.set_len(recovered.meta_len)?;
    Ok(recovered)
}

/// The scan half of recovery, shared with the read-only open: both files are
/// scanned to their last consistent prefix exactly as `recover` does, but
/// nothing is truncated (a read-only opener cannot, and must not: the file
/// may be another live store's append target). Returns the recovered
/// index/heads and the trusted extents. `base` is an adopted snapshot
/// prefix: the tail past its extents gets exactly the full scan's
/// envelope/record validation — same parsers, same prefix rules — only
/// starting mid-stream.
fn scan_consistent_prefix_from(
    data: &std::fs::File,
    meta: &std::fs::File,
    base: Option<TrustedBase>,
) -> Result<RecoveredState> {
    let data_file_len = data.metadata()?.len();
    let meta_file_len = meta.metadata()?.len();
    let TrustedBase {
        index,
        mut heads,
        d0: base_d0,
        data_len: base_data_len,
        meta_len: base_meta_len,
    } = base.unwrap_or(TrustedBase {
        d0: MAGIC_LEN,
        data_len: MAGIC_LEN,
        meta_len: MAGIC_LEN,
        index: TieredIndex::new(PackIdx::empty(), HashMap::new()),
        heads: BTreeMap::new(),
    });

    let mut meta_reader = BufferedTail::new(meta.try_clone()?);
    let mut data_reader = BufferedTail::new(data.try_clone()?);

    // 1. Scan meta.log envelope-by-envelope from the trusted extent to the
    //    last record with a valid length+checksum; the first bad record
    //    stops the scan.
    let mut records: Vec<(u64, MetaRecord)> = Vec::new();
    let mut pos = base_meta_len;
    while let Some((rec, len)) = parse_meta_envelope_buffered(&mut meta_reader, pos, meta_file_len)? {
        pos += len;
        records.push((pos, rec));
    }

    // 2. The last Head in the scanned prefix anchors the trusted data
    //    extent D0: the tail's last Head wins, the snapshot's anchor
    //    otherwise (default: just the magic).
    let d0 = records
        .iter()
        .rev()
        .find_map(|(_, r)| match r {
            MetaRecord::Head {
                data_sync_offset, ..
            } => Some(*data_sync_offset),
            _ => None,
        })
        .unwrap_or(base_d0);

    // 3. Scan data.pack forward from the trusted extent. Records before D0
    //    are inside the fsynced region: corruption there means the ordering
    //    rule was violated by the storage stack -> Corrupt (refuse to open).
    //    From D0 on, the first incomplete or invalid record ends the prefix
    //    (extent D1). With an adopted snapshot the already-trusted prefix
    //    [MAGIC_LEN, base_data_len) is not re-read (see the module doc).
    let mut d1 = base_data_len;
    let mut p = base_data_len;
    while p < data_file_len {
        match scan_data_record_buffered(&mut data_reader, p, data_file_len)? {
            Some(len) => {
                p += len;
                d1 = p;
            }
            None => {
                if p < d0 {
                    return Err(CasError::Corrupt(format!(
                        "data.pack: invalid record at offset {p} inside the fsynced region (anchor {d0})"
                    )));
                }
                break;
            }
        }
    }
    if d1 < d0 {
        return Err(CasError::Corrupt(format!(
            "data.pack: extent {d1} is short of the fsynced anchor {d0}"
        )));
    }

    // 4. Keep the longest meta tail in which every Index record resolves
    //    within D1; Heads are position-independent (latest per name wins).
    let mut kept_end = base_meta_len;
    for (end, rec) in records {
        match rec {
            MetaRecord::Index {
                hash,
                offset,
                record_len,
            } => {
                let beyond = match offset.checked_add(record_len) {
                    Some(record_end) => record_end > d1,
                    None => true,
                };
                if beyond {
                    break;
                }
                index.insert(hash, IndexEntry { offset, record_len })?;
            }
            MetaRecord::Head {
                name, root, seqno, ..
            } => {
                // p112: a Head with a ZERO_HASH root is the delete
                // tombstone — replay drops the head (a zero root is never
                // a valid tree root, so this is unambiguous).
                if root == ZERO_HASH {
                    heads.remove(&name);
                } else {
                    heads.insert(name, HeadState { root, seqno });
                }
            }
            // Phase 9a: IndexMem names a mem.pack extent, not a data.pack
            // one — it must not break the FS prefix (resolution is checked
            // by MemStore's own open against mem.pack's scanned extent), and
            // it must survive FS recovery-truncate so a live split's
            // durable index records are not lost.
            MetaRecord::IndexMem { .. } => {}
        }
        kept_end = end;
    }

    Ok(RecoveredState {
        index,
        heads,
        d0,
        data_len: d1,
        meta_len: kept_end,
    })
}

// -- the open-time FS caches (the tiny heads snap + the data.idx sorted
//    table; the mem half's mem.idx lives below, and the pre-p66
//    index-mem.snap reader hangs off MemStore::open for migration) -------

const INDEX_SNAP_MAGIC: &[u8; 8] = b"avpisnap";
const MEM_SNAP_MAGIC: &[u8; 8] = b"avpmsnap";
const SNAP_VERSION: u32 = 1;
/// p68: version 2 of index.snap — the FS heads cache only (d0 + heads;
/// the chunk index moved to data.idx). Version 1 files (extents + heads +
/// the inline index) are read for migration only, never written anymore.
const SNAP_VERSION_V2: u32 = 2;

fn snap_dev_ino(f: &std::fs::File) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = f.metadata()?;
    Ok((m.dev(), m.ino()))
}

fn snap_dev_ino_path(root: &Path, name: &str) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(root.join(name))?;
    Ok((m.dev(), m.ino()))
}

/// Serialize the p68 FS heads cache: magic ‖ version(2) ‖ the two pack
/// files' (dev, ino) identities ‖ d0 ‖ heads ‖ checksum. The chunk index
/// lives in data.idx, so this file stays tiny — a per-write_ref persist
/// costs microseconds, not the pre-p68 full-index serialization (and its
/// full-map clone under the read-state write lock).
fn encode_heads_snap(
    data_dev: u64,
    data_ino: u64,
    meta_dev: u64,
    meta_ino: u64,
    d0: u64,
    heads: &BTreeMap<String, HeadState>,
) -> Result<Vec<u8>> {
    let heads_len: usize = heads.keys().map(|n| 2 + n.len() + 40).sum();
    let mut b = Vec::with_capacity(8 + 4 + 5 * 8 + 4 + heads_len + 8);
    b.extend_from_slice(INDEX_SNAP_MAGIC);
    b.extend_from_slice(&SNAP_VERSION_V2.to_le_bytes());
    for v in [data_dev, data_ino, meta_dev, meta_ino, d0] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(&(heads.len() as u32).to_le_bytes());
    for (name, h) in heads {
        if name.len() > u16::MAX as usize {
            return Err(CasError::InvalidInput(
                "index.snap: head name too long".into(),
            ));
        }
        b.extend_from_slice(&(name.len() as u16).to_le_bytes());
        b.extend_from_slice(name.as_bytes());
        b.extend_from_slice(&h.root.0);
        b.extend_from_slice(&h.seqno.to_le_bytes());
    }
    let c = checksum8(&b);
    b.extend_from_slice(&c.to_le_bytes());
    Ok(b)
}

/// A strict little cursor for snapshot payloads: every length is checked
/// before it is trusted, and trailing bytes reject the file.
struct SnapCursor<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> SnapCursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.b.len() - self.pos < n {
            return None;
        }
        let s = &self.b[self.pos..self.pos + n];
        self.pos += n;
        Some(s)
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    /// Bounded-index parse: a claimed count can never exceed what the
    /// remaining bytes could hold (a corrupt count must not trigger a
    /// huge pre-allocation).
    fn index_entries(&mut self, count: u32) -> Option<HashMap<Hash, IndexEntry>> {
        if count as usize > (self.b.len() - self.pos) / 48 {
            return None;
        }
        let mut index = HashMap::with_capacity(count as usize);
        for _ in 0..count {
            let mut h = [0u8; 32];
            h.copy_from_slice(self.take(32)?);
            let offset = self.u64()?;
            let record_len = self.u64()?;
            index.insert(Hash(h), IndexEntry { offset, record_len });
        }
        Some(index)
    }

    fn done(&self) -> bool {
        self.pos == self.b.len()
    }
}

/// Read a snapshot file and validate its framing: magic, version, and the
/// trailing checksum over every preceding byte. None on any deviation —
/// a missing or corrupt cache means a full scan, never an error.
fn read_snap_file(root: &Path, name: &str, magic: &[u8; 8], version: u32) -> Option<Vec<u8>> {
    let b = std::fs::read(root.join(name)).ok()?;
    if b.len() < 8 + 4 + 8 || b[..8] != magic[..] {
        return None;
    }
    let (payload, cksum) = b.split_at(b.len() - 8);
    if checksum8(payload).to_le_bytes() != cksum[..] {
        return None;
    }
    if u32::from_le_bytes(payload[8..12].try_into().ok()?) != version {
        return None;
    }
    Some(b)
}

/// p68 migration: adopt the pre-p68 FS snapshot (version 1: trusted
/// extents + heads + the inline index) iff it parses, names these exact
/// pack files (dev+ino — a compact rename swap invalidates it), and both
/// files still reach its trusted extents (a recover-truncate below them
/// invalidates it). The inline map becomes the two-tier index's delta
/// over an empty base; the first merge then writes data.idx and the next
/// write_ref rewrites this file as version 2 (heads only). None of this
/// mutates anything — the read-only open uses it too.
fn load_index_snap(root: &Path, data: &std::fs::File, meta: &std::fs::File) -> Option<TrustedBase> {
    let b = read_snap_file(root, INDEX_SNAP_FILE, INDEX_SNAP_MAGIC, SNAP_VERSION)?;
    let mut c = SnapCursor {
        b: &b[12..b.len() - 8],
        pos: 0,
    };
    let (data_dev, data_ino) = (c.u64()?, c.u64()?);
    let (meta_dev, meta_ino) = (c.u64()?, c.u64()?);
    let (d0, data_len, meta_len) = (c.u64()?, c.u64()?, c.u64()?);
    if d0 < MAGIC_LEN || data_len < MAGIC_LEN || meta_len < MAGIC_LEN || d0 > data_len {
        return None;
    }
    let head_count = c.u32()?;
    let mut heads = BTreeMap::new();
    for _ in 0..head_count {
        let name_len = c.u16()? as usize;
        let name = std::str::from_utf8(c.take(name_len)?).ok()?.to_string();
        let mut root = [0u8; 32];
        root.copy_from_slice(c.take(32)?);
        let seqno = c.u64()?;
        // p112: a tombstoned head is never in a heads snap (the persist
        // follows the removal); skip one defensively if it ever appears.
        if Hash(root) == ZERO_HASH {
            continue;
        }
        heads.insert(
            name,
            HeadState {
                root: Hash(root),
                seqno,
            },
        );
    }
    let index_count = c.u32()?;
    let index = c.index_entries(index_count)?;
    if !c.done() {
        return None;
    }
    if snap_dev_ino(data).ok()? != (data_dev, data_ino)
        || snap_dev_ino(meta).ok()? != (meta_dev, meta_ino)
    {
        return None;
    }
    if data.metadata().ok()?.len() < data_len || meta.metadata().ok()?.len() < meta_len {
        return None;
    }
    Some(TrustedBase {
        d0,
        data_len,
        meta_len,
        index: TieredIndex::new(PackIdx::empty(), index),
        heads,
    })
}

/// Adopt the FS heads cache — either snap version: v2 (p68) parsed
/// directly; v1 (pre-p68, migration) parsed for its d0 + heads section
/// only, the inline index skipped (the data.idx ladder or the v1
/// migration path supplies the index). The returned d0 is the
/// persist-time fsync anchor (the scan's corruption boundary). Identity
/// rules per version, exactly the full readers'.
fn load_snap_heads(
    root: &Path,
    data: &std::fs::File,
    meta: &std::fs::File,
) -> Option<(u64, BTreeMap<String, HeadState>)> {
    let b = std::fs::read(root.join(INDEX_SNAP_FILE)).ok()?;
    if b.len() < 8 + 4 + 8 || b[..8] != INDEX_SNAP_MAGIC[..] {
        return None;
    }
    let (payload, cksum) = b.split_at(b.len() - 8);
    if checksum8(payload).to_le_bytes() != cksum[..] {
        return None;
    }
    let version = u32::from_le_bytes(payload[8..12].try_into().ok()?);
    let mut c = SnapCursor {
        b: &b[12..b.len() - 8],
        pos: 0,
    };
    let (data_dev, data_ino) = (c.u64()?, c.u64()?);
    let (meta_dev, meta_ino) = (c.u64()?, c.u64()?);
    let d0 = c.u64()?;
    // v1 carries the trusted extents between d0 and the heads; v2 does
    // not (they ride data.idx's watermarks now).
    let (data_len, meta_len) = match version {
        SNAP_VERSION => (c.u64()?, c.u64()?),
        SNAP_VERSION_V2 => (MAGIC_LEN, MAGIC_LEN),
        _ => return None,
    };
    if d0 < MAGIC_LEN {
        return None;
    }
    if version == SNAP_VERSION && (data_len < MAGIC_LEN || meta_len < MAGIC_LEN || d0 > data_len) {
        return None;
    }
    let head_count = c.u32()?;
    let mut heads = BTreeMap::new();
    for _ in 0..head_count {
        let name_len = c.u16()? as usize;
        let name = std::str::from_utf8(c.take(name_len)?).ok()?.to_string();
        let mut root = [0u8; 32];
        root.copy_from_slice(c.take(32)?);
        let seqno = c.u64()?;
        // p112: a tombstoned head is never in a heads snap (the persist
        // follows the removal); skip one defensively if it ever appears.
        if Hash(root) == ZERO_HASH {
            continue;
        }
        heads.insert(
            name,
            HeadState {
                root: Hash(root),
                seqno,
            },
        );
    }
    // v2 ends here (trailing bytes reject); v1's inline index is skipped —
    // the ladder supplies the index from data.idx or the v1 full reader.
    if version == SNAP_VERSION_V2 && !c.done() {
        return None;
    }
    if snap_dev_ino(data).ok()? != (data_dev, data_ino)
        || snap_dev_ino(meta).ok()? != (meta_dev, meta_ino)
    {
        return None;
    }
    if version == SNAP_VERSION
        && (data.metadata().ok()?.len() < data_len || meta.metadata().ok()?.len() < meta_len)
    {
        return None;
    }
    Some((d0, heads))
}

/// p68: the FS open's cache-adoption ladder, shared by the RW and
/// read-only opens. Best first: the heads snap (d0 + branch heads, either
/// snap version) over an adopted data.idx table — the two-tier base, with
/// the tail past its coverage replaying into the delta during the scan.
/// The table is adopted ONLY with a heads source: without one, branch
/// heads predating the table's coverage would be silently lost (a
/// cache-less open's full scan re-reads every Head envelope). Migration:
/// a pre-p68 v1 index.snap wholesale (its inline index becomes the delta
/// over an empty base; the first due merge writes data.idx, the next
/// write_ref rewrites the snap as v2). Nothing adopts → the cold full
/// scan. Returns the trusted base, the ON-DISK table's recorded meta.log
/// coverage (the merge cadence's lag baseline — MAGIC_LEN on the
/// migration and cold paths, so a table-less store past the lag
/// re-establishes the cache at its first due merge), and whether any
/// cache was adopted (the RW open's re-persist gate).
fn adopt_fs_base(
    root: &Path,
    data: &std::fs::File,
    meta: &std::fs::File,
) -> (TrustedBase, u64, bool) {
    if let (Some(idx), Some((d0, heads))) = (
        load_pack_idx(root, IdxKind::Data, data, meta),
        load_snap_heads(root, data, meta),
    ) {
        let meta_end = idx.b_len;
        let data_len = idx.a_len;
        return (
            TrustedBase {
                d0,
                data_len,
                meta_len: meta_end,
                index: TieredIndex::new(idx, HashMap::new()),
                heads,
            },
            meta_end,
            true,
        );
    }
    if let Some(tb) = load_index_snap(root, data, meta) {
        return (tb, MAGIC_LEN, true);
    }
    (
        TrustedBase {
            d0: MAGIC_LEN,
            data_len: MAGIC_LEN,
            meta_len: MAGIC_LEN,
            index: TieredIndex::new(PackIdx::empty(), HashMap::new()),
            heads: BTreeMap::new(),
        },
        MAGIC_LEN,
        false,
    )
}

/// Persist a snapshot via tmp-file + rename, so a concurrent reader sees
/// the old or the new self-consistent file, never a torn one. Best-effort
/// at every call site: a lost or unwritable cache costs one full scan at
/// the next open, never correctness.
fn persist_snap_file(root: &Path, name: &str, body: &[u8]) -> Result<()> {
    let tmp = root.join(format!("{name}.tmp"));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, root.join(name))?;
    Ok(())
}

/// p69: rewrite the `version` file with compact's rename discipline (tmp
/// write, fsync, rename, dir fsync). Unlike the caches this is
/// authoritative, never best-effort: compact_meta's version gate must be
/// durable before any later step may fail.
fn persist_version_file(root: &Path, value: &[u8; 2]) -> Result<()> {
    let tmp = root.join("version.tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    f.write_all(value)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, root.join("version"))?;
    std::fs::File::open(root)?.sync_all()?;
    Ok(())
}

/// The FS heads cache's persist choke points: the RW open's post-scan
/// state, write_ref's fsynced-prefix advance, and compact's rename swap.
/// Best-effort at every call site: a lost snapshot costs one full scan at
/// the next open, never correctness.
fn persist_heads_snap(root: &Path, d0: u64, heads: &BTreeMap<String, HeadState>) -> Result<()> {
    let (data_dev, data_ino) = snap_dev_ino_path(root, DATA_PACK_FILE)?;
    let (meta_dev, meta_ino) = snap_dev_ino_path(root, META_LOG_FILE)?;
    let b = encode_heads_snap(data_dev, data_ino, meta_dev, meta_ino, d0, heads)?;
    persist_snap_file(root, INDEX_SNAP_FILE, &b)
}

/// Parse the framing of the data record at `entry.offset`: returns
/// `(payload_len, tag)`. Validates the magic, the index-recorded length,
/// and the tag extent — the same rigor `open_blob` always applied.
fn read_record_header(file: &std::fs::File, entry: &IndexEntry) -> Result<(u64, Vec<u8>)> {
    if entry.record_len < DATA_RECORD_OVERHEAD + 1 {
        return Err(CasError::Corrupt("record header: short record".into()));
    }
    let payload_len = entry.record_len - DATA_RECORD_OVERHEAD;
    let mut hdr = [0u8; 9];
    file.read_exact_at(&mut hdr, entry.offset)
        .map_err(|e| CasError::Corrupt(format!("record header: short record: {e}")))?;
    if hdr[..4] != RECORD_MAGIC[..] {
        return Err(CasError::Corrupt(
            "record header: invalid record magic".into(),
        ));
    }
    if u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64 != payload_len {
        return Err(CasError::Corrupt(
            "record header: record length mismatch".into(),
        ));
    }
    let tag_len = hdr[8] as u64;
    if payload_len < 1 + tag_len {
        return Err(CasError::Corrupt("record header: truncated tag".into()));
    }
    let mut tag = vec![0u8; tag_len as usize];
    file.read_exact_at(&mut tag, entry.offset + 9)
        .map_err(|e| CasError::Corrupt(format!("record header: short record: {e}")))?;
    Ok((payload_len, tag))
}

/// Read and validate the (tag_len ‖ tag ‖ body) payload of the record
/// described by `entry`; returns the body. Tag and lengths are checked with
/// the same rigor as the directory backend (which checks the tag, not the
/// hash); record checksums are verified at open, not per read.
fn read_object_from(
    file: &std::fs::File,
    entry: &IndexEntry,
    tag: &[u8],
    hash: &Hash,
) -> Result<Vec<u8>> {
    let hex = hash_to_hex(hash);
    if entry.record_len < DATA_RECORD_OVERHEAD + 1 {
        return Err(CasError::Corrupt(format!(
            "read object {hex}: short record"
        )));
    }
    let payload_len = entry.record_len - DATA_RECORD_OVERHEAD;
    let mut payload = vec![0u8; payload_len as usize];
    file.read_exact_at(&mut payload, entry.offset + 8)
        .map_err(|e| CasError::Corrupt(format!("read object {hex}: short record: {e}")))?;
    let tag_len = payload[0] as usize;
    if payload.len() < 1 + tag_len {
        return Err(CasError::Corrupt(format!(
            "read object {hex}: truncated tag"
        )));
    }
    let stored_tag = &payload[1..1 + tag_len];
    if stored_tag == tag {
        return Ok(payload[1 + tag_len..].to_vec());
    }
    // Phase 20: a c-record transparently decodes to its plaintext object.
    if crate::compress::plain_tag(stored_tag) == Some(tag) {
        return crate::compress::decode(&payload[1 + tag_len..]);
    }
    Err(CasError::Corrupt(format!(
        "read object {hex}: invalid type tag"
    )))
}

impl PackStore {
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            ref_mutation: Mutex::new(()),
            idx_write: Mutex::new(()),
            append: Mutex::new(None),
            read: RwLock::new(ReadState {
                index: TieredIndex::new(PackIdx::empty(), HashMap::new()),
                heads: BTreeMap::new(),
                data: None,
            }),
            compress: std::sync::atomic::AtomicBool::new(false),
            identity_v4: std::sync::atomic::AtomicBool::new(false),
            decode_cache: Mutex::new(DecodeCache {
                map: HashMap::new(),
                order: std::collections::VecDeque::new(),
                cap: DECODE_CACHE_CAP,
            }),
            idx_meta_end: std::sync::atomic::AtomicU64::new(MAGIC_LEN),
            write_seq: std::sync::atomic::AtomicU64::new(0),
            sync_state: Mutex::new(SyncState::default()),
            sync_cv: std::sync::Condvar::new(),
        }
    }

    /// Phase 23: whether this store names chunked blobs by the
    /// manifest-body hash (the version-file property, "4\n"/"5\n").
    pub(crate) fn identity_v4(&self) -> bool {
        self.identity_v4.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Create (or validate) the pack layout and run open-path recovery.
    /// Idempotent: a second call on an initialized store is a no-op, matching
    /// the directory backend's re-init behavior. Before creating or modifying
    /// any store file (version, data.pack, meta.log) and before the recover
    /// truncate, takes the store's single-writer flock — LOCK_EX|LOCK_NB on
    /// the root's WRITER_LOCK_FILE — so a second live writer on the same root
    /// fails immediately (never blocks, never truncates the first's
    /// appends). The lock fd is installed with the AppendState, so it is held
    /// until this writer drops; every failure path releases it on the way
    /// out. Read-only opens (`open_read_only`) never take it.
    pub(crate) fn init_layout(&self) -> Result<()> {
        // Held across the whole init: the is_some check and the install below
        // are one critical section, so concurrent inits on the SAME instance
        // serialize (the second sees the install and returns Ok) instead of
        // racing to a flock their own open-file descriptions would deny.
        let mut ap_lk = self
            .append
            .lock()
            .map_err(|_| lock_poisoned("pack append"))?;
        if ap_lk.is_some() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.root)?;
        // Writer exclusion first — before version, data.pack, meta.log, and
        // the recover-truncate below. The lock file's content is never
        // meaningful; a conflict surfaces here as InvalidInput, nothing has
        // been touched yet.
        let writer_lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join(WRITER_LOCK_FILE))?;
        // A writer that is closing its handle releases the flock a few
        // microseconds after its last use, so a reopen that lands in that
        // window sees a conflict nobody holds by the time it is reported
        // (no other fd, no live handle, nothing in /proc/locks). Retry a
        // bounded handful of times before declaring a real conflict: a
        // genuinely live writer still fails, just a few milliseconds later.
        const LOCK_ATTEMPTS: u32 = 8;
        const LOCK_BACKOFF: std::time::Duration = std::time::Duration::from_millis(2);
        let mut attempt = 0;
        loop {
            match writer_lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    attempt += 1;
                    if attempt >= LOCK_ATTEMPTS {
                        use std::os::unix::io::AsRawFd;
                        return Err(CasError::InvalidInput(format!(
                            "store root '{}' already has a live writer (writer.lock is held, {attempt} attempts){}",
                            self.root.display(),
                            writer_lock_fds(&self.root, writer_lock.as_raw_fd())
                        )));
                    }
                    std::thread::sleep(LOCK_BACKOFF);
                }
                // Anything else is NOT a conflict — report it as what it is.
                Err(std::fs::TryLockError::Error(error)) => {
                    return Err(CasError::Io(std::io::Error::new(
                        error.kind(),
                        format!(
                            "cannot lock writer.lock for store root '{}': {error} (raw {:?})",
                            self.root.display(),
                            error.raw_os_error()
                        ),
                    )));
                }
            }
        }
        // version file: "2\n" = pack layout. A store root is exactly one
        // layout; a version file naming the directory layout is an error.
        let ver = self.root.join("version");
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&ver)
        {
            Ok(mut f) => {
                // Phase 20/23: a NEW store opts into the compressed encoding
                // and/or the v4 chunk-list identity via env at creation; the
                // choice is a store property (recorded in the version file),
                // never a per-open flag. p117: compression is now the
                // DEFAULT for new stores — AGENTVFS_STORE_ZSTD=0/off/false
                // opts out (the p20 opt-in era ended on the S0/S1/20-S2
                // evidence: fs −57%, mem −92%, serve path inside noise).
                let compress = default_compress();
                let v4 = std::env::var_os("AGENTVFS_STORE_V4").is_some();
                f.write_all(match (compress, v4) {
                    (false, false) => PACK_VERSION,
                    (true, false) => PACK_VERSION_COMPRESSED,
                    (false, true) => PACK_VERSION_V4,
                    (true, true) => PACK_VERSION_V4_COMPRESSED,
                })?;
                self.compress
                    .store(compress, std::sync::atomic::Ordering::Relaxed);
                self.identity_v4
                    .store(v4, std::sync::atomic::Ordering::Relaxed);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let content = std::fs::read(&ver)?;
                match version_mode(&content) {
                    Some(mode) => {
                        self.compress
                            .store(mode.compress, std::sync::atomic::Ordering::Relaxed);
                        self.identity_v4
                            .store(mode.identity_v4, std::sync::atomic::Ordering::Relaxed);
                    }
                    None => {
                        return Err(CasError::InvalidInput(format!(
                            "store root '{}' is not a pack-layout store (version: {})",
                            self.root.display(),
                            String::from_utf8_lossy(&content[..content.len().min(16)])
                        )))
                    }
                }
            }
            Err(e) => return Err(e.into()),
        }
        let data = self.open_or_create(DATA_PACK_FILE, DATA_FILE_MAGIC)?;
        let meta = self.open_or_create(META_LOG_FILE, META_FILE_MAGIC)?;
        // A crash mid-merge leaves the tmp orphaned (the rename never
        // happened, so the previous data.idx — or none — is intact);
        // sweep the orphans like the image builder's .staging-*/.copy-*
        // restarts (a live sibling's tagged tmp survives — p71).
        sweep_idx_tmps(&self.root, IdxKind::Data);
        let (base, mut idx_meta_end, adopted) = adopt_fs_base(&self.root, &data, &meta);
        let base_extents = adopted.then_some((base.data_len, base.meta_len));
        let recovered = recover(&data, &meta, Some(base))?;
        // Re-persist the heads cache only when the open moved state past
        // the adopted caches — a clean reopen rewrites nothing. The
        // data.idx merge fires on the shared cadence (a crash-recovery
        // open that moved state past the lag completes the cache here;
        // migrations complete at the first due write_ref).
        if base_extents != Some((recovered.data_len, recovered.meta_len)) {
            let _ = persist_heads_snap(&self.root, recovered.d0, &recovered.heads);
            let _idx_write = self
                .idx_write
                .lock()
                .map_err(|_| lock_poisoned("pack idx write"))?;
            if pack_idx_merge_due(
                recovered.index.total_len(),
                idx_meta_end,
                recovered.meta_len,
            ) && recovered
                .index
                .merge(
                    &self.root,
                    IdxKind::Data,
                    recovered.data_len,
                    recovered.meta_len,
                )
                .unwrap_or(false)
            {
                idx_meta_end = recovered.meta_len;
            }
        }
        let data_read = std::fs::OpenOptions::new()
            .read(true)
            .open(self.root.join(DATA_PACK_FILE))?;
        {
            let mut wr = self
                .read
                .write()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            wr.index = recovered.index;
            wr.heads = recovered.heads;
            wr.data = Some(data_read);
        }
        self.idx_meta_end
            .store(idx_meta_end, std::sync::atomic::Ordering::Relaxed);
        *ap_lk = Some(AppendState {
            data,
            meta,
            writer_lock: Some(WriterLock::new(writer_lock, &self.root)),
            data_len: recovered.data_len,
            meta_len: recovered.meta_len,
        });
        Ok(())
    }

    /// Phase 6: open an EXISTING pack store read-only — the lower layer of a
    /// forked child's layered store (spec: Layered store). No `create_dir_all`,
    /// no append-mode handles, no recovery-truncate: the index and heads are
    /// built by scanning to the meta.log prefix exactly like `init_layout`'s
    /// recovery, but the files are never modified (the store may be another
    /// live single-writer store's append target; append-only means the
    /// offsets frozen into this snapshot never move). Every mutating call on
    /// the returned store fails `not_initialized`. A missing store, a bad
    /// version/magic, or corruption inside the fsynced region fails the open.
    pub(crate) fn open_read_only(root: &Path) -> Result<PackStore> {
        let store = PackStore::new(root);
        store.init_layout_read_only()?;
        Ok(store)
    }

    /// The read-only half of `init_layout` (see `open_read_only`): validate
    /// the layout, scan to the consistent prefix, install the read state.
    /// The append state stays `None` forever.
    fn init_layout_read_only(&self) -> Result<()> {
        // No create_dir_all, no create: every file must already exist.
        let content = std::fs::read(self.root.join("version"))?;
        match version_mode(&content) {
            Some(mode) => {
                self.compress
                    .store(mode.compress, std::sync::atomic::Ordering::Relaxed);
                self.identity_v4
                    .store(mode.identity_v4, std::sync::atomic::Ordering::Relaxed);
            }
            None => {
                return Err(CasError::InvalidInput(format!(
                    "store root '{}' is not a pack-layout store (version: {})",
                    self.root.display(),
                    String::from_utf8_lossy(&content[..content.len().min(16)])
                )))
            }
        }
        let data = self.open_existing_read_only(DATA_PACK_FILE, DATA_FILE_MAGIC)?;
        let meta = self.open_existing_read_only(META_LOG_FILE, META_FILE_MAGIC)?;
        // The scan half of recovery only: a torn tail simply ends the prefix
        // here (nothing is truncated away). Valid caches are adopted
        // (read-only opens never write or delete them) and the scan covers
        // just the tail past their coverage.
        let open_t0 = std::time::Instant::now();
        let (base, idx_meta_end, _) = adopt_fs_base(&self.root, &data, &meta);
        let recovered = scan_consistent_prefix_from(&data, &meta, Some(base))?;
        // p68 measurement hook (the spike A/B scripts): env-gated
        // open-phase timing + tier sizes on stderr, quiet by default.
        if std::env::var_os("AGENTVFS_FS_OPEN_TIMING").is_some() {
            let (delta_len, base_len) = recovered.index.tier_sizes();
            eprintln!(
                "packstore open: {:.3} ms (base {base_len} entries, delta {delta_len} entries)",
                open_t0.elapsed().as_secs_f64() * 1e3,
            );
        }
        let mut wr = self
            .read
            .write()
            .map_err(|_| lock_poisoned("pack read-state"))?;
        wr.index = recovered.index;
        wr.heads = recovered.heads;
        wr.data = Some(data);
        drop(wr);
        self.idx_meta_end
            .store(idx_meta_end, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// Open an existing pack file read-only, validating its magic. Missing
    /// files and bad magic fail the open.
    fn open_existing_read_only(&self, name: &str, magic: &[u8; 8]) -> Result<std::fs::File> {
        let path = self.root.join(name);
        let f = std::fs::OpenOptions::new().read(true).open(&path)?;
        let mut buf = [0u8; MAGIC_LEN as usize];
        match f.read_exact_at(&mut buf, 0) {
            Ok(()) if &buf == magic => Ok(f),
            _ => Err(CasError::Corrupt(format!(
                "{}: bad magic (not a pack file)",
                path.display()
            ))),
        }
    }

    /// Open an existing pack file (validating its magic) or create it with
    /// the magic written. Opened read+append: appends go to the end, pread
    /// serves the recovery scan, set_len truncates crash garbage.
    fn open_or_create(&self, name: &str, magic: &[u8; 8]) -> Result<std::fs::File> {
        let path = self.root.join(name);
        match std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(magic)?;
                Ok(f)
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let f = std::fs::OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(&path)?;
                let mut buf = [0u8; MAGIC_LEN as usize];
                match f.read_exact_at(&mut buf, 0) {
                    Ok(()) if &buf == magic => Ok(f),
                    _ => Err(CasError::Corrupt(format!(
                        "{}: bad magic (not a pack file)",
                        path.display()
                    ))),
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// One record's wire bytes: framing plus the store's compression choice.
    /// Pure CPU work on `(tag, body)`, so a caller may run it before it
    /// takes the store-wide pending mutex (see
    /// `ObjectStore::write_object_keyed_impl`).
    pub(crate) fn encode_record(&self, tag: &[u8], body: &[u8]) -> Result<Vec<u8>> {
        if self.compress.load(std::sync::atomic::Ordering::Relaxed) {
            match crate::compress::maybe_encode(tag, body) {
                Some((ctag, cbody)) => encode_data_record(&ctag, &cbody),
                None => encode_data_record(tag, body),
            }
        } else {
            encode_data_record(tag, body)
        }
    }

    /// Append an object (spec: Write path). Caller holds the pending mutex,
    /// which serializes appends, and passes the record already encoded by
    /// [`Self::encode_record`]. The dedup check runs here, under that
    /// mutex: the index key is the plaintext hash, so a re-write of content
    /// the store already holds (in either encoding) is a hit, never a
    /// double-store — and it is what keeps two writers from appending the
    /// same content twice.
    pub(crate) fn write_object_encoded(
        &self,
        record: &[u8],
        hash: &Hash,
        pending: &mut BTreeSet<Hash>,
    ) -> Result<()> {
        // Dedup hit: the adoption-equivalent — no append, no pending entry.
        {
            let rd = self
                .read
                .read()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            if rd.index.contains(hash) {
                return Ok(());
            }
        }
        let record_len = record.len() as u64;
        let mut ap_lk = self
            .append
            .lock()
            .map_err(|_| lock_poisoned("pack append"))?;
        let ap = ap_lk.as_mut().ok_or_else(not_initialized)?;
        let offset = ap.data_len;
        let index_record = encode_index_record(hash, offset, record_len);
        // No fsync on either append — durability is deferred to checkpoint.
        if let Err(e) = ap.data.write_all(record) {
            let _ = ap.data.set_len(offset); // roll back a partial append
            return Err(CasError::Io(e));
        }
        ap.data_len += record_len;
        let meta_before = ap.meta_len;
        if let Err(e) = ap.meta.write_all(&index_record) {
            let _ = ap.meta.set_len(meta_before);
            let _ = ap.data.set_len(offset);
            ap.data_len = offset;
            return Err(CasError::Io(e));
        }
        ap.meta_len += index_record.len() as u64;
        self.write_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        #[cfg(test)]
        seam::park_if_armed(hash);
        // Insert into the in-memory index BEFORE releasing the append lock.
        // An index merge stamps the (data, meta) watermark its caller captured
        // under this lock, so every envelope that watermark covers must
        // already be in the delta — otherwise the next open replays only the
        // tail past the watermark and the entry is lost. Holding the append
        // lock across the insert is what makes that hold without the caller
        // serializing ref updates against object appends.
        {
            let wr = self
                .read
                .write()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            wr.index.insert(*hash, IndexEntry { offset, record_len })?;
        }
        pending.insert(*hash);
        drop(ap_lk);
        Ok(())
    }

    pub(crate) fn read_object(&self, tag: &[u8], hash: &Hash) -> Result<Vec<u8>> {
        let rd = self
            .read
            .read()
            .map_err(|_| lock_poisoned("pack read-state"))?;
        let entry = match rd.index.get(hash) {
            Some(e) => e,
            None => {
                // Verbatim prefix the C++ control plane matches on.
                return Err(CasError::Missing(format!(
                    "tree object missing: {}",
                    hash_to_hex(hash)
                )));
            }
        };
        let file = rd.data.as_ref().ok_or_else(not_initialized)?;
        read_object_from(file, &entry, tag, hash)
    }

    /// Header-validated blob view (spec: Reads). The returned handle carries
    /// a fresh read fd for data.pack and the record's payload start; callers
    /// seek to payload_offset and read payload_size bytes, the same
    /// discipline as the directory backend with payload_offset = 12.
    /// Phase 8.5: self-describing — a `b"bman"` record opens as a chunked
    /// handle (`chunks = Some`, payload_size = manifest total length) whose
    /// ranged reads map across chunk records (`pread_chunk`).
    pub(crate) fn open_blob(&self, hash: &Hash) -> Result<BlobHandle> {
        let hex = hash_to_hex(hash);
        let rd = self
            .read
            .read()
            .map_err(|_| lock_poisoned("pack read-state"))?;
        let entry = match rd.index.get(hash) {
            Some(e) => e,
            None => {
                return Err(CasError::Missing(format!("tree object missing: {hex}")));
            }
        };
        let file = rd.data.as_ref().ok_or_else(not_initialized)?;
        let (payload_len, tag) = read_record_header(file, &entry)?;
        let body_offset = entry.offset + 9 + tag.len() as u64;
        match tag.as_slice() {
            b"cblob" => {
                // Phase 20: decode whole at open; the handle serves preads
                // from memory (no raw payload offset exists for a c-record).
                let body_len = payload_len - 1 - tag.len() as u64;
                let mut cbody = vec![0u8; body_len as usize];
                file.read_exact_at(&mut cbody, body_offset).map_err(|e| {
                    CasError::Corrupt(format!("open cblob view: short record: {e}"))
                })?;
                let mut plain = crate::compress::decode(&cbody)?;
                if plain.len() < 8 {
                    return Err(CasError::Corrupt("open cblob view: short body".into()));
                }
                let payload_size = u64::from_le_bytes(
                    plain[..8]
                        .try_into()
                        .map_err(|_| CasError::Corrupt("open cblob view: length field".into()))?,
                );
                if payload_size != plain.len() as u64 - 8 {
                    return Err(CasError::Corrupt(
                        "open cblob view: encoded size does not match object".into(),
                    ));
                }
                drop(rd);
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(self.root.join(DATA_PACK_FILE))?;
                Ok(BlobHandle {
                    file,
                    payload_size,
                    payload_offset: 0,
                    chunks: None,
                    decoded: Some(plain.split_off(8)),
                })
            }
            b"blob" => {
                // blob body = le64(len) ‖ payload: length field must fit.
                if payload_len < 1 + tag.len() as u64 + 8 {
                    return Err(CasError::Corrupt("open blob view: short body".into()));
                }
                let mut lb = [0u8; 8];
                file.read_exact_at(&mut lb, body_offset)
                    .map_err(|e| CasError::Corrupt(format!("open blob view: short record: {e}")))?;
                let payload_size = u64::from_le_bytes(lb);
                if payload_size != payload_len - 1 - tag.len() as u64 - 8 {
                    return Err(CasError::Corrupt(
                        "open blob view: encoded size does not match object".into(),
                    ));
                }
                let payload_offset = body_offset + 8;
                if payload_size > (i64::MAX as u64) - payload_offset {
                    return Err(CasError::Corrupt(
                        "open blob view: payload size overflows offset".into(),
                    ));
                }
                drop(rd);
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(self.root.join(DATA_PACK_FILE))?;
                Ok(BlobHandle {
                    file,
                    payload_size,
                    payload_offset,
                    chunks: None,
                    decoded: None,
                })
            }
            b"bman" => {
                // manifest body = le64(total_len) ‖ count u32 ‖ count × 32B.
                let body_len = payload_len - 1 - tag.len() as u64;
                if body_len < 12 {
                    return Err(CasError::Corrupt("open blob view: short manifest".into()));
                }
                let mut mb = vec![0u8; body_len as usize];
                file.read_exact_at(&mut mb, body_offset).map_err(|e| {
                    CasError::Corrupt(format!("open blob view: short manifest: {e}"))
                })?;
                let total_len =
                    u64::from_le_bytes(mb[..8].try_into().map_err(|_| {
                        CasError::Corrupt("open blob view: manifest length".into())
                    })?);
                let count = u32::from_le_bytes(
                    mb[8..12]
                        .try_into()
                        .map_err(|_| CasError::Corrupt("open blob view: manifest count".into()))?,
                ) as u64;
                let expected = manifest_chunk_count(total_len)
                    .map_err(|_| CasError::Corrupt("open blob view: manifest length".into()))?;
                if count != expected || body_len != 12 + count * 32 {
                    return Err(CasError::Corrupt(
                        "open blob view: encoded size does not match manifest".into(),
                    ));
                }
                let chunks = mb[12..]
                    .chunks_exact(32)
                    .map(|c| {
                        let mut h = [0u8; 32];
                        h.copy_from_slice(c);
                        Hash(h)
                    })
                    .collect();
                drop(rd);
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(self.root.join(DATA_PACK_FILE))?;
                Ok(BlobHandle {
                    file,
                    payload_size: total_len,
                    payload_offset: 0,
                    chunks: Some(chunks),
                    decoded: None,
                })
            }
            _ => Err(CasError::Corrupt("open blob view: invalid type tag".into())),
        }
    }

    /// Ranged read within one chunk record (body = le64(len) ‖ bytes);
    /// returns the chunk's stored length. A range extending past the stored
    /// length is `Corrupt` (exact-read semantics).
    pub(crate) fn pread_chunk(&self, hash: &Hash, offset: u64, buf: &mut [u8]) -> Result<u64> {
        let hex = hash_to_hex(hash);
        let rd = self
            .read
            .read()
            .map_err(|_| lock_poisoned("pack read-state"))?;
        let entry = match rd.index.get(hash) {
            Some(e) => e,
            None => {
                return Err(CasError::Missing(format!("tree object missing: {hex}")));
            }
        };
        let file = rd.data.as_ref().ok_or_else(not_initialized)?;
        let (payload_len, tag) = read_record_header(file, &entry)?;
        if tag == b"cchunk" {
            // Phase 20-F4: the decoded body is cached by content hash —
            // a hit is a memcpy, a miss decodes once. Content offsets shift
            // by 8 (the c-record encodes the chunk BODY: le64(len) ‖ bytes)
            // and the returned length excludes the prefix — the plain
            // path's contract.
            let body = {
                let mut cache = self
                    .decode_cache
                    .lock()
                    .map_err(|_| lock_poisoned("decode cache"))?;
                match cache.get(hash) {
                    Some(b) => b,
                    None => {
                        let body_len = payload_len - 1 - tag.len() as u64;
                        let body_offset = entry.offset + 9 + tag.len() as u64;
                        let mut cbody = vec![0u8; body_len as usize];
                        file.read_exact_at(&mut cbody, body_offset).map_err(|e| {
                            CasError::Corrupt(format!("pread cchunk {hex}: short record: {e}"))
                        })?;
                        let decoded = crate::compress::decode(&cbody)?;
                        cache.insert(*hash, decoded);
                        cache.get(hash).expect("just inserted")
                    }
                }
            };
            let content_len = body.len() as u64 - 8; // decode() guarantees ≥ header
            if offset + buf.len() as u64 > content_len {
                return Err(CasError::Corrupt(format!(
                    "pread chunk {hex}: range [{offset}, +{}) past stored length {content_len}",
                    buf.len()
                )));
            }
            let from = (offset + 8) as usize;
            buf.copy_from_slice(&body[from..from + buf.len()]);
            return Ok(content_len);
        }
        if tag != b"chunk" {
            return Err(CasError::Corrupt(format!(
                "pread chunk {hex}: invalid type tag"
            )));
        }
        if payload_len < 1 + tag.len() as u64 + 8 {
            return Err(CasError::Corrupt(format!("pread chunk {hex}: short body")));
        }
        let mut lb = [0u8; 8];
        let len_offset = entry.offset + 9 + tag.len() as u64;
        file.read_exact_at(&mut lb, len_offset)
            .map_err(|e| CasError::Corrupt(format!("pread chunk {hex}: short record: {e}")))?;
        let len = u64::from_le_bytes(lb);
        if len != payload_len - 1 - tag.len() as u64 - 8 {
            return Err(CasError::Corrupt(format!(
                "pread chunk {hex}: encoded size does not match record"
            )));
        }
        if offset + buf.len() as u64 > len {
            return Err(CasError::Corrupt(format!(
                "pread chunk {hex}: range [{offset}, +{}) past stored length {len}",
                buf.len()
            )));
        }
        file.read_exact_at(buf, len_offset + 8 + offset)
            .map_err(|e| CasError::Corrupt(format!("pread chunk {hex}: short record: {e}")))?;
        Ok(len)
    }

    /// The stored length of a chunk record.
    pub(crate) fn chunk_len(&self, hash: &Hash) -> Result<u64> {
        self.pread_chunk(hash, 0, &mut [])
    }

    /// The record's type tag (diagnostics: store_dump's orphan-chunk count).
    pub(crate) fn object_tag(&self, hash: &Hash) -> Result<Vec<u8>> {
        let hex = hash_to_hex(hash);
        let rd = self
            .read
            .read()
            .map_err(|_| lock_poisoned("pack read-state"))?;
        let entry = match rd.index.get(hash) {
            Some(e) => e,
            None => {
                return Err(CasError::Missing(format!("tree object missing: {hex}")));
            }
        };
        let file = rd.data.as_ref().ok_or_else(not_initialized)?;
        let (_payload_len, tag) = read_record_header(file, &entry)?;
        // Phase 20: report the plaintext tag (diagnostics see blob/chunk,
        // not the storage encoding).
        Ok(match crate::compress::plain_tag(&tag) {
            Some(plain) => plain.to_vec(),
            None => tag,
        })
    }

    pub(crate) fn object_exists(&self, hash: &Hash) -> bool {
        match self.read.read() {
            Ok(rd) => rd.index.contains(hash),
            Err(_) => false,
        }
    }

    /// Diagnostics: the file that contains the object (spec: Dispatch).
    pub(crate) fn object_path(&self) -> PathBuf {
        self.root.join(DATA_PACK_FILE)
    }

    /// Iterate every object in the store in append order.
    pub(crate) fn for_each_object(&self, f: &mut dyn FnMut(&Hash)) -> Result<()> {
        let rd = self
            .read
            .read()
            .map_err(|_| lock_poisoned("pack read-state"))?;
        let mut entries = rd.index.entries();
        entries.sort_by_key(|(_, e)| e.offset);
        for (h, _) in &entries {
            f(h);
        }
        Ok(())
    }

    /// Checkpoint (spec: the fsync ordering rule): data.pack before meta.log.
    /// The caller removes its requested pending hashes after this succeeds.
    pub(crate) fn sync_pending(&self) -> Result<()> {
        self.check_writable()?;
        let seq = self.write_seq.load(std::sync::atomic::Ordering::SeqCst);
        self.sync_to(seq)
    }

    pub(crate) fn read_ref(&self, name: &str) -> Result<Option<Hash>> {
        let rd = self
            .read
            .read()
            .map_err(|_| lock_poisoned("pack read-state"))?;
        Ok(rd.heads.get(name).map(|h| h.root))
    }

    pub(crate) fn list_refs(&self) -> Result<Vec<(String, Hash)>> {
        let rd = self
            .read
            .read()
            .map_err(|_| lock_poisoned("pack read-state"))?;
        Ok(rd.heads.iter().map(|(n, h)| (n.clone(), h.root)).collect())
    }

    /// Fail-stop: once a group sync has failed the store refuses every
    /// mutation, so no writer can build on a head that never reached disk.
    fn check_writable(&self) -> Result<()> {
        if self
            .sync_state
            .lock()
            .map_err(|_| lock_poisoned("pack sync"))?
            .failed
        {
            return Err(CasError::Io(std::io::Error::other(
                "pack store sync failed; reopen the store",
            )));
        }
        Ok(())
    }

    /// Group commit: make every append up to `seq` durable. Concurrent
    /// callers batch into ONE data-then-meta fsync pair. The batch holds the
    /// append lock for the whole pair, so no envelope can land between the two
    /// fsyncs and the data-before-meta ordering rule still holds. Ref/pending
    /// locks are released before this wait, shortening outer critical sections.
    fn sync_to(&self, seq: u64) -> Result<()> {
        let mut st = self
            .sync_state
            .lock()
            .map_err(|_| lock_poisoned("pack sync"))?;
        loop {
            if st.failed {
                return Err(CasError::Io(std::io::Error::other(
                    "pack store sync failed; reopen the store",
                )));
            }
            if st.synced_seq >= seq {
                return Ok(());
            }
            if st.syncing {
                st = self
                    .sync_cv
                    .wait(st)
                    .map_err(|_| lock_poisoned("pack sync"))?;
                continue;
            }
            st.syncing = true;
            let synced_data = st.synced_data;
            drop(st);
            let batch = (|| -> Result<(u64, (u64, u64, u64))> {
                let ap_lk = self
                    .append
                    .lock()
                    .map_err(|_| lock_poisoned("pack append"))?;
                let ap = ap_lk.as_ref().ok_or_else(not_initialized)?;
                #[cfg(test)]
                seam::park_sync(&self.root);
                let target = self
                    .write_seq
                    .load(std::sync::atomic::Ordering::SeqCst)
                    .max(seq);
                let metadata = ap.data.metadata().map_err(CasError::Io)?;
                use std::os::unix::fs::MetadataExt;
                let data_extent = (metadata.dev(), metadata.ino(), metadata.len());
                if synced_data != Some(data_extent) {
                    #[cfg(test)]
                    crate::sync_seam::note(crate::sync_seam::SyncKind::PackData);
                    ap.data.sync_data().map_err(|e| {
                        CasError::Io(std::io::Error::new(
                            e.kind(),
                            "failed to fsync pack data file (group commit)",
                        ))
                    })?;
                }
                #[cfg(test)]
                crate::sync_seam::note(crate::sync_seam::SyncKind::PackMeta);
                ap.meta.sync_data().map_err(|e| {
                    CasError::Io(std::io::Error::new(
                        e.kind(),
                        "failed to fsync pack metadata file (group commit)",
                    ))
                })?;
                Ok((target, data_extent))
            })();
            let mut st = self
                .sync_state
                .lock()
                .map_err(|_| lock_poisoned("pack sync"))?;
            match &batch {
                Ok((target, data_extent)) => {
                    st.synced_seq = st.synced_seq.max(*target);
                    st.synced_data = Some(*data_extent);
                }
                Err(_) => st.failed = true,
            }
            st.syncing = false;
            self.sync_cv.notify_all();
            drop(st);
            // The batch target is max(write_seq, seq), so a successful batch
            // always covers this caller: no second pass needed.
            return batch.map(|_| ());
        }
    }

    /// Append a Head record and make it durable — a branch head is durable
    /// when this returns Ok, which is what makes rollback and fork O(1) and
    /// safe. The name is already validated.
    pub(crate) fn write_ref(&self, name: &str, root: &Hash) -> Result<()> {
        self.update_ref(name, root, None).map(|_| ())
    }

    /// Compare-and-swap a branch head. `Some(expected)` makes the update
    /// conditional; `expected == None` means the ref must not yet exist. The
    /// comparison and Head append share the append lock, so a failed CAS
    /// leaves both meta.log and the in-memory head untouched.
    pub(crate) fn compare_and_swap_ref(
        &self,
        name: &str,
        expected: Option<Hash>,
        root: &Hash,
    ) -> Result<bool> {
        self.update_ref(name, root, Some(expected))
    }

    /// `expected == None` is an unconditional write. `Some(Some(h))` requires
    /// the current head to be `h`; `Some(None)` requires no current head.
    fn update_ref(
        &self,
        name: &str,
        root: &Hash,
        expected: Option<Option<Hash>>,
    ) -> Result<bool> {
        self.check_writable()?;
        let ref_mutation = self
            .ref_mutation
            .lock()
            .map_err(|_| lock_poisoned("pack ref mutation"))?;
        let mut ap_lk = self
            .append
            .lock()
            .map_err(|_| lock_poisoned("pack append"))?;
        let ap = ap_lk.as_mut().ok_or_else(not_initialized)?;
        if let Some(expected) = expected {
            let current = self
                .read
                .read()
                .map_err(|_| lock_poisoned("pack read-state"))?
                .heads
                .get(name)
                .map(|h| h.root);
            if current != expected {
                return Ok(false);
            }
        }
        // No fsync here: `data_sync_offset` names an extent the group sync
        // below makes durable before this Head record can be.
        let data_sync_offset = ap.data_len;
        let seqno = {
            let rd = self
                .read
                .read()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            rd.heads.get(name).map(|h| h.seqno).unwrap_or(0) + 1
        };
        let record = encode_head_record(name, root, seqno, data_sync_offset);
        let meta_before = ap.meta_len;
        if let Err(e) = ap.meta.write_all(&record) {
            let _ = ap.meta.set_len(meta_before);
            return Err(CasError::Io(e));
        }
        ap.meta_len += record.len() as u64;
        let seq = self
            .write_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        // meta.log is shared with the memory-snapshot writer, whose
        // IndexMem flush appends between this store's own envelopes, so the
        // local append bookkeeping lags the real file. The index cache must
        // never carry a non-boundary extent — a later adopted open would
        // truncate meta.log to it, destroying fsynced envelopes — and every
        // writer appends whole envelopes per write(), so the file end is
        // always an envelope boundary: re-sync the bookkeeping to it.
        let meta_len = ap.meta.metadata().map_err(CasError::Io)?.len();
        ap.meta_len = meta_len;
        drop(ap_lk);
        {
            let mut wr = self
                .read
                .write()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            wr.heads
                .insert(name.to_string(), HeadState { root: *root, seqno });
        }
        drop(ref_mutation);
        // Group commit: this Head and every object written before it become
        // durable in one batched data-then-meta fsync, taken without the ref,
        // append, or pending locks. The in-memory head advanced above, which
        // keeps the CAS atomic against other writers; a failed batch puts the
        // store in fail-stop so nothing can build on an unsynced head.
        self.sync_to(seq)?;
        // Both caches advance on the same cadence. Skipping one while the
        // other's coverage moves ahead would hide replayed Head envelopes.
        // The data.idx merge is best-effort: its recorded watermarks bound
        // the next open's tail replay.
        let _idx_write = self
            .idx_write
            .lock()
            .map_err(|_| lock_poisoned("pack idx write"))?;
        let idx_meta_end = self.idx_meta_end.load(std::sync::atomic::Ordering::Relaxed);
        let total_len = self.read.read().map(|rd| rd.index.total_len()).unwrap_or(0);
        if pack_idx_merge_due(total_len, idx_meta_end, meta_len) {
            let heads = self
                .read
                .read()
                .map_err(|_| lock_poisoned("pack read-state"))?
                .heads
                .clone();
            let _ = persist_heads_snap(&self.root, data_sync_offset, &heads);
            let merged = self
                .read
                .read()
                .map_err(|_| lock_poisoned("pack read-state"))?
                .index
                .merge(&self.root, IdxKind::Data, data_sync_offset, meta_len)
                .unwrap_or(false);
            if merged {
                self.idx_meta_end
                    .store(meta_len, std::sync::atomic::Ordering::Relaxed);
            }
        }
        Ok(true)
    }

    /// p112: delete a branch ref — a Head record whose root is ZERO_HASH
    /// (never a valid tree root), appended and fsynced with write_ref's
    /// exact durability discipline (data.pack first when objects pend;
    /// meta fsync before the in-memory removal). Replay drops the head on
    /// the zero root, so a crash mid-delete replays to the pre-delete head
    /// (torn record truncated away) or to the deletion (complete record) —
    /// never a third state. Returns true when the ref existed.
    pub(crate) fn delete_ref(&self, name: &str, pending: &BTreeSet<Hash>) -> Result<bool> {
        self.delete_ref_inner(name, pending, None)
    }

    pub(crate) fn compare_and_delete_ref(
        &self,
        name: &str,
        expected: &Hash,
        pending: &BTreeSet<Hash>,
    ) -> Result<bool> {
        self.delete_ref_inner(name, pending, Some(*expected))
    }

    fn delete_ref_inner(
        &self,
        name: &str,
        pending: &BTreeSet<Hash>,
        expected: Option<Hash>,
    ) -> Result<bool> {
        let ref_mutation = self
            .ref_mutation
            .lock()
            .map_err(|_| lock_poisoned("pack ref mutation"))?;
        let mut ap_lk = self
            .append
            .lock()
            .map_err(|_| lock_poisoned("pack append"))?;
        let ap = ap_lk.as_mut().ok_or_else(not_initialized)?;
        {
            let rd = self
                .read
                .read()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            let current = rd.heads.get(name).map(|head| head.root);
            if current.is_none() || expected.is_some_and(|expected| current != Some(expected)) {
                return Ok(false);
            }
        }
        // Same ordering rule as write_ref: the tombstone's anchor must name
        // a fsynced data extent.
        if !pending.is_empty() {
            ap.data.sync_data().map_err(|e| {
                CasError::Io(std::io::Error::new(
                    e.kind(),
                    "failed to fsync pack data file before ref delete",
                ))
            })?;
        }
        let data_sync_offset = ap.data_len;
        let seqno = {
            let rd = self
                .read
                .read()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            rd.heads.get(name).map(|h| h.seqno).unwrap_or(0) + 1
        };
        let record = encode_head_record(name, &ZERO_HASH, seqno, data_sync_offset);
        let meta_before = ap.meta_len;
        if let Err(e) = ap.meta.write_all(&record) {
            let _ = ap.meta.set_len(meta_before);
            return Err(CasError::Io(e));
        }
        ap.meta_len += record.len() as u64;
        ap.meta.sync_data().map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                "failed to fsync pack metadata file for ref delete",
            ))
        })?;
        let meta_len = ap.meta.metadata().map_err(CasError::Io)?.len();
        ap.meta_len = meta_len;
        drop(ap_lk);
        let heads = {
            let mut wr = self
                .read
                .write()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            wr.heads.remove(name);
            wr.heads.clone()
        };
        drop(ref_mutation);
        // Same persist point as write_ref: the fsynced prefix advanced with
        // the tombstone as the anchor; the snap simply lacks the name.
        let _ = persist_heads_snap(&self.root, data_sync_offset, &heads);
        Ok(true)
    }

    /// p112: probe this store's own index (the layered child GC's parent
    /// fallback).
    pub(crate) fn probe_entry(&self, hash: &Hash) -> Option<IndexEntry> {
        self.read.read().ok()?.index.get(hash)
    }

    /// store_dump --list-objects: every (hash, offset, record-len) the
    /// index holds. Offline inspection only; never on a hot path.
    pub fn list_index_entries(&self) -> Vec<(Hash, u64, u64)> {
        match self.read.read() {
            Ok(r) => r.index.collect_entries(),
            Err(e) => e.into_inner().index.collect_entries(),
        }
    }

    /// p112: a dup of this store's data.pack read fd (the layered child
    /// GC's parent read-through; same try_clone shape as compact's own).
    pub(crate) fn read_fd_dup(&self) -> Result<std::fs::File> {
        let rd = self
            .read
            .read()
            .map_err(|_| lock_poisoned("pack read-state"))?;
        rd.data
            .as_ref()
            .ok_or_else(not_initialized)?
            .try_clone()
            .map_err(CasError::Io)
    }

    /// Mark-and-copy compaction (spec: GC = compaction). Offline and
    /// quiesced: caller holds the pending mutex and the pending set must be
    /// empty (run right after a checkpoint).
    ///
    /// Phase 9a: the memory half is carried across the swap — mem.pack's
    /// consistent prefix is copied verbatim (append-only, immutable
    /// offsets) and its IndexMem envelopes are replayed into the new
    /// meta.log, so memory snapshots survive compaction. A torn mem.pack
    /// tail is reclaimed by the prefix rule; complete records a crashed
    /// split never committed IndexMem envelopes for are carried as orphans
    /// (reachability-based reclaim — which snapshots the world still
    /// wants, a liveness policy — is the recorded future memory-aware GC).
    /// GC 结果度量（p112c/d）。
    #[cfg(test)]
    pub(crate) fn compact(&self, pending: &BTreeSet<Hash>) -> Result<()> {
        self.compact_ext(
            pending,
            &[],
            false,
            None,
            GcPlans { merge: &[], fan_in: &[], rebase: &[] },
        )
            .map(|_| ())
    }

    /// p112c/d: the parameterized sweep. `extra_roots` extend the mark root
    /// set beyond live heads (the pins' protected roots); `reclaim_mem`
    /// sweeps mem.pack by anchor reachability instead of carrying it
    /// verbatim; `parent` (a layered child's parent pack) lets the mark
    /// walk read THROUGH the layer — parent-resident objects mark fine and
    /// are never copied (the child's own index only ever names child-local
    /// records, so the copy phase is child-local by construction).
    pub(crate) fn compact_ext(
        &self,
        pending: &BTreeSet<Hash>,
        extra_roots: &[Hash],
        reclaim_mem: bool,
        parent: Option<&PackStore>,
        plans: GcPlans<'_>,
    ) -> Result<GcOutcome> {
        self.check_writable()?;
        if !pending.is_empty() {
            return Err(CasError::InvalidInput(
                "compact requires an empty pending set (checkpoint first)".into(),
            ));
        }
        let _ref_mutation = self
            .ref_mutation
            .lock()
            .map_err(|_| lock_poisoned("pack ref mutation"))?;
        let mut ap_lk = self
            .append
            .lock()
            .map_err(|_| lock_poisoned("pack append"))?;
        let ap = ap_lk.as_mut().ok_or_else(not_initialized)?;

        // Snapshot the read state (index + heads + a dup of the read fd).
        let (index_snap, heads_snap, read_fd) = {
            let rd = self
                .read
                .read()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            let fd = rd.data.as_ref().ok_or_else(not_initialized)?.try_clone()?;
            (
                rd.index
                    .entries()
                    .into_iter()
                    .collect::<HashMap<Hash, IndexEntry>>(),
                rd.heads.clone(),
                fd,
            )
        };
        let data_bytes_before = ap.data_len;

        // Mark roots are all Head targets plus caller pins. A target may be
        // a legacy tree or a versioned commit. Commits retain their complete
        // ancestry; trees retain attrs/blob/chunk objects. Every live tree
        // root is also recorded for the mem-anchor reachability check below.
        let mut marked: BTreeSet<Hash> = BTreeSet::new();
        let mut live_fs_roots: BTreeSet<Hash> = BTreeSet::new();
        let mut linked_mem_anchors: BTreeSet<(Hash, Hash)> = BTreeSet::new();
        let mut stack: Vec<Hash> = heads_snap.values().map(|h| h.root).collect();
        stack.extend_from_slice(extra_roots);
        fn push_merge_plan_roots(
            stack: &mut Vec<Hash>,
            marked: &mut BTreeSet<Hash>,
            plan: &crate::merge_state::MergePlan,
        ) {
            stack.push(plan.base);
            stack.push(plan.ours);
            stack.push(plan.theirs);
            if let Some(tree) = plan.tree {
                stack.push(tree);
            }
            if let Some(commit) = plan.prepared_commit {
                stack.push(commit);
            }
            for conflict in &plan.conflicts {
                if let Some(MergeResolution::Entry(entry)) = conflict.resolution {
                    if entry.kind == EntryKind::Tree && !entry.hash.is_zero() {
                        stack.push(entry.hash);
                    } else if !entry.hash.is_zero() {
                        marked.insert(entry.hash);
                    }
                    if let Some(attrs) = entry.attrs {
                        marked.insert(attrs);
                    }
                }
            }
        }
        // Active merge plans are retention roots: their three commits and
        // any resolved tree keep the whole DAG alive. Custom resolutions may
        // also introduce blob/attrs objects not yet named by a commit.
        for stored in plans.merge {
            marked.insert(stored.object_hash);
            push_merge_plan_roots(&mut stack, &mut marked, &stored.plan);
        }
        for stored in plans.rebase {
            marked.insert(stored.object_hash);
            let plan = &stored.plan;
            push_merge_plan_roots(&mut stack, &mut marked, &plan.merge);
            stack.push(plan.original_head);
            stack.push(plan.onto);
            stack.extend_from_slice(&plan.remaining);
            if let Some(commit) = plan.prepared_commit {
                stack.push(commit);
            }
        }
        for stored in plans.fan_in {
            // The report is a journal chain: the head alone does not
            // reconstruct it, so every record it names stays live.
            marked.insert(stored.object_hash);
            marked.extend(stored.chain.iter().copied());
            stack.push(stored.report.initial_head);
            stack.push(stored.report.final_head);
            for step in &stored.report.steps {
                stack.push(step.source_commit);
                match &step.status {
                    FanInStepStatus::Planned { plan } | FanInStepStatus::Conflicted { plan } => {
                        push_merge_plan_roots(&mut stack, &mut marked, plan);
                    }
                    FanInStepStatus::Integrated { commit, .. } => stack.push(*commit),
                    FanInStepStatus::Pending | FanInStepStatus::Failed { .. } => {}
                }
            }
        }
        let mut seen_versions: BTreeSet<Hash> = BTreeSet::new();
        while let Some(t) = stack.pop() {
            if !seen_versions.insert(t) {
                continue;
            }
            // p112: a layered child's walk falls through to the parent's
            // index+fd for parent-resident objects.
            let in_child = index_snap.get(&t);
            let (entry, from_parent) = match in_child {
                Some(e) => (*e, false),
                None => match parent.and_then(|p| p.probe_entry(&t)) {
                    Some(e) => (e, true),
                    None => {
                        return Err(CasError::Missing(format!(
                            "version object missing: {}",
                            hash_to_hex(&t)
                        )));
                    }
                },
            };
            let owner_fd = if from_parent {
                parent.expect("from_parent implies parent").read_fd_dup()?
            } else {
                read_fd.try_clone()?
            };
            let (_payload_len, tag) = read_record_header(&owner_fd, &entry)?;
            marked.insert(t);
            if tag == COMMIT_TAG {
                let body = read_object_from(&owner_fd, &entry, COMMIT_TAG, &t)?;
                let commit = decode_commit(&body).map_err(|_| {
                    CasError::Corrupt(format!("mark: corrupt commit object: {}", hash_to_hex(&t)))
                })?;
                live_fs_roots.insert(commit.tree);
                stack.push(commit.tree);
                stack.extend(commit.parents);
                if let Some(state) = commit.agent_state_ref {
                    marked.insert(state);
                }
                if let Some(mman) = commit.runtime_snapshot_ref {
                    marked.insert(mman);
                    linked_mem_anchors.insert((commit.tree, mman));
                }
                continue;
            }
            if tag != b"tree" {
                return Err(CasError::Corrupt(format!(
                    "mark: object {} has tag {:?}, expected commit or tree",
                    hash_to_hex(&t),
                    String::from_utf8_lossy(&tag)
                )));
            }
            live_fs_roots.insert(t);
            let body = read_object_from(&owner_fd, &entry, b"tree", &t)?;
            let entries = deserialize_tree_entries(&body).map_err(|_| {
                CasError::Corrupt(format!("mark: corrupt tree object: {}", hash_to_hex(&t)))
            })?;
            for (_name, e) in entries {
                if let Some(ah) = e.attrs {
                    if !ah.is_zero() {
                        marked.insert(ah);
                    }
                }
                match e.kind {
                    EntryKind::Tree => stack.push(e.hash),
                    EntryKind::Deleted => {}
                    _ => {
                        if !e.hash.is_zero() {
                            marked.insert(e.hash);
                        }
                    }
                }
            }
        }

        // Phase 8.5: extend the mark one level — a marked blob may be stored
        // as a manifest record whose chunk records are live exactly as long
        // as the manifest. Unreferenced chunks are reclaimed like
        // unreferenced blobs. A corrupt manifest fails closed, like a
        // corrupt tree.
        {
            let marked_snapshot: Vec<Hash> = marked.iter().copied().collect();
            for h in marked_snapshot {
                let entry = match index_snap.get(&h) {
                    Some(e) => e,
                    None => continue, // named by a tree but absent (copy skips it too)
                };
                let (_payload_len, tag) = read_record_header(&read_fd, entry)?;
                if tag != b"bman" {
                    continue;
                }
                let body = read_object_from(&read_fd, entry, b"bman", &h)?;
                if body.len() < 12 {
                    return Err(CasError::Corrupt(format!(
                        "mark: short manifest: {}",
                        hash_to_hex(&h)
                    )));
                }
                let count = u32::from_le_bytes(
                    body[8..12]
                        .try_into()
                        .map_err(|_| CasError::Corrupt("mark: manifest count field".into()))?,
                ) as usize;
                if body.len() != 12 + count * 32 {
                    return Err(CasError::Corrupt(format!(
                        "mark: corrupt manifest: {}",
                        hash_to_hex(&h)
                    )));
                }
                for c in body[12..].chunks_exact(32) {
                    let mut ch = [0u8; 32];
                    ch.copy_from_slice(c);
                    marked.insert(Hash(ch));
                }
            }
        }

        // Copy reachable objects, in original append order, to fresh files
        // with fresh offsets and fresh index records.
        let mut reachable: Vec<(Hash, IndexEntry)> = index_snap
            .iter()
            .filter(|(h, _)| marked.contains(*h))
            .map(|(h, e)| (*h, *e))
            .collect();
        reachable.sort_by_key(|(_, e)| e.offset);
        let reachable_count = reachable.len();

        let data_new_path = self.root.join("data.pack.new");
        let meta_new_path = self.root.join("meta.log.new");
        let mut data_new = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&data_new_path)?;
        let mut meta_new = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&meta_new_path)?;
        data_new.write_all(DATA_FILE_MAGIC)?;
        meta_new.write_all(META_FILE_MAGIC)?;
        let mut new_index: HashMap<Hash, IndexEntry> = HashMap::new();
        let mut data_len = MAGIC_LEN;
        let mut meta_len = MAGIC_LEN;
        for (h, entry) in reachable {
            let mut buf = vec![0u8; entry.record_len as usize];
            read_fd.read_exact_at(&mut buf, entry.offset)?;
            data_new.write_all(&buf)?;
            let index_record = encode_index_record(&h, data_len, entry.record_len);
            meta_new.write_all(&index_record)?;
            new_index.insert(
                h,
                IndexEntry {
                    offset: data_len,
                    record_len: entry.record_len,
                },
            );
            data_len += entry.record_len;
            meta_len += index_record.len() as u64;
        }
        // Phase 9a: carry the memory half across the swap. mem.pack is
        // append-only with immutable offsets, so copying its consistent
        // prefix verbatim keeps every harvested IndexMem envelope valid;
        // the envelopes are replayed into meta_new (before the heads, like
        // the object index records).
        //
        // p112 (reclaim_mem): instead of the verbatim carry, sweep by
        // anchor reachability — a manifest is live iff some live fs root
        // (heads ∪ pin roots) anchors it; its page chunks, its mtail and
        // the mman record itself ride along; thint hints are regenerable
        // and drop. Offsets rebase (the IndexMem envelopes are rewritten
        // with the fresh offsets — manifests name hashes, never offsets).
        // Fail-closed: a store with mem content but NO anchors file
        // predates anchor tracking — refuse the sweep rather than drop
        // everything.
        let mem_new_path = self.root.join("mem.pack.new");
        let anchors_new_path = self.root.join("mem-anchors.new");
        let mut mem_copied = false;
        let mut mem_bytes_reclaimed = 0u64;
        // p71 (the §4ba unification): the fresh mem.idx's inputs — copied
        // prefix length, the IndexMem section's end offset in meta_new
        // (the table's b_len coverage watermark), and the harvested
        // entries (last envelope wins, the open-harvest rule).
        let mut mem_table: Option<(u64, u64, HashMap<Hash, IndexEntry>)> = None;
        if let Ok(mem_old) = std::fs::OpenOptions::new()
            .read(true)
            .open(self.root.join(MEM_PACK_FILE))
        {
            let mem_file_len = mem_old.metadata()?.len();
            let mut mem_len = MAGIC_LEN;
            while mem_len < mem_file_len {
                match scan_data_record(&mem_old, mem_len, mem_file_len)? {
                    Some(len) => mem_len += len,
                    None => break,
                }
            }
            if mem_len > MAGIC_LEN {
                // Harvest IndexMem envelopes resolving within the copied
                // prefix from the CURRENT meta.log (the append handle's
                // pread view; compact is quiesced, so it is complete).
                let meta_file_len = ap.meta.metadata()?.len();
                let mut pos = MAGIC_LEN;
                let mut mem_index: HashMap<Hash, IndexEntry> = HashMap::new();
                while let Some((rec, len)) = parse_meta_envelope(&ap.meta, pos, meta_file_len)? {
                    pos += len;
                    if let MetaRecord::IndexMem {
                        hash,
                        offset,
                        record_len,
                    } = rec
                    {
                        let beyond = match offset.checked_add(record_len) {
                            Some(record_end) => record_end > mem_len,
                            None => true,
                        };
                        if beyond {
                            continue;
                        }
                        // Verbatim carry replays each envelope in meta.log
                        // order (last-wins on duplicates); the sweep writes
                        // fresh envelopes at copy time instead.
                        if !reclaim_mem {
                            let env = encode_index_mem_record(&hash, offset, record_len);
                            meta_new.write_all(&env)?;
                            meta_len += env.len() as u64;
                        }
                        mem_index.insert(hash, IndexEntry { offset, record_len });
                    }
                }
                if reclaim_mem {
                    // memsnap anchors deliberately keep their historical
                    // tree-root meaning. A root is live when it belongs to
                    // any live commit ancestry or legacy/pinned tree.
                    let roots = live_fs_roots;
                    let mut anchors = read_mem_anchors(&self.root)?;
                    anchors.extend(linked_mem_anchors);
                    if anchors.is_empty() {
                        return Err(CasError::InvalidInput(
                            "mem sweep refused: the store has mem content but no \
                             mem-anchors (it predates anchor tracking) — nothing is \
                             provably live"
                                .into(),
                        ));
                    }
                    // Live set: every live anchor's manifest chain + tails +
                    // page chunks, plus the zero chunk (every zero slot in
                    // every manifest names it). A v4 anchor keeps its whole
                    // parent chain — each layer's mman, mtail and its own
                    // named chunks — through manifest_gc_live's per-layer
                    // run walk (no dense page map is ever built). Fail-
                    // closed: a missing parent, a cycle, a broken depth or
                    // an over-deep chain refuses the sweep.
                    let mut live_mem: BTreeSet<Hash> = BTreeSet::new();
                    let mut zbody = 4096u64.to_le_bytes().to_vec();
                    zbody.extend_from_slice(&[0u8; 4096]);
                    live_mem.insert(object_hash(b"chunk", &zbody));
                    let mut live_anchors: Vec<(Hash, Hash)> = Vec::new();
                    for (fs_root, mman) in anchors {
                        if !roots.contains(&fs_root) {
                            continue;
                        }
                        if !mem_index.contains_key(&mman) {
                            return Err(CasError::Missing(format!(
                                "mem anchor's manifest missing: {}",
                                hash_to_hex(&mman)
                            )));
                        }
                        let live = crate::memsnap::manifest_gc_live(
                            &mut |h: &Hash| {
                                let entry = mem_index.get(h).ok_or_else(|| {
                                    CasError::Missing(format!(
                                        "mem anchor's parent manifest missing: {}",
                                        hash_to_hex(h)
                                    ))
                                })?;
                                read_object_from(&mem_old, entry, b"mman", h)
                            },
                            &mman,
                        )?;
                        live_mem.extend(live);
                        live_anchors.push((fs_root, mman));
                    }
                    // Copy live records in original offset order, rebasing.
                    let mut live: Vec<(Hash, IndexEntry)> = mem_index
                        .iter()
                        .filter(|(h, _)| live_mem.contains(*h))
                        .map(|(h, e)| (*h, *e))
                        .collect();
                    live.sort_by_key(|(_, e)| e.offset);
                    let mut mem_new = std::fs::OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&mem_new_path)?;
                    let mut new_mem_index: HashMap<Hash, IndexEntry> = HashMap::new();
                    let mut new_mem_len = MAGIC_LEN;
                    mem_new.write_all(MEM_FILE_MAGIC)?;
                    for (h, entry) in &live {
                        let mut buf = vec![0u8; entry.record_len as usize];
                        mem_old.read_exact_at(&mut buf, entry.offset)?;
                        mem_new.write_all(&buf)?;
                        let env = encode_index_mem_record(h, new_mem_len, entry.record_len);
                        meta_new.write_all(&env)?;
                        meta_len += env.len() as u64;
                        new_mem_index.insert(
                            *h,
                            IndexEntry {
                                offset: new_mem_len,
                                record_len: entry.record_len,
                            },
                        );
                        new_mem_len += entry.record_len;
                    }
                    mem_bytes_reclaimed = mem_len.saturating_sub(new_mem_len);
                    mem_new.sync_data()?;
                    drop(mem_new);
                    mem_copied = true;
                    // The mem table's coverage watermark: meta_new's offset
                    // at the end of the IndexMem section (heads follow).
                    let mem_b_len = meta_len;
                    mem_table = Some((new_mem_len, mem_b_len, new_mem_index));
                    // Sweep the anchors file to the live anchors.
                    {
                        let mut f = std::fs::OpenOptions::new()
                            .write(true)
                            .create(true)
                            .truncate(true)
                            .open(&anchors_new_path)?;
                        f.write_all(MEM_ANCHORS_MAGIC)?;
                        for (r, m) in &live_anchors {
                            f.write_all(&r.0)?;
                            f.write_all(&m.0)?;
                        }
                        f.sync_data()?;
                    }
                } else {
                    // Verbatim carry: copy the consistent prefix in bounded
                    // reads (the envelopes were already replayed above, in
                    // meta.log order).
                    // The mem table's coverage watermark: meta_new's offset
                    // at the end of the IndexMem section — the heads replay
                    // AFTER this and are not IndexMem, so the next open's
                    // harvest past b_len correctly skips them.
                    let mem_b_len = meta_len;
                    let mut mem_new = std::fs::OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&mem_new_path)?;
                    let mut off = 0u64;
                    let mut buf = vec![0u8; SCAN_CHUNK];
                    while off < mem_len {
                        let n = (mem_len - off).min(SCAN_CHUNK as u64) as usize;
                        mem_old.read_exact_at(&mut buf[..n], off)?;
                        mem_new.write_all(&buf[..n])?;
                        off += n as u64;
                    }
                    mem_new.sync_data()?;
                    drop(mem_new);
                    mem_copied = true;
                    mem_table = Some((mem_len, mem_b_len, mem_index));
                }
            }
        }

        // Heads replayed last; their data_sync_offset is the full new data
        // extent, which the fsync below (data before metadata) makes true.
        for (name, head) in &heads_snap {
            let record = encode_head_record(name, &head.root, head.seqno, data_len);
            meta_new.write_all(&record)?;
            meta_len += record.len() as u64;
        }
        data_new.sync_data()?;
        meta_new.sync_data()?;
        drop(data_new);
        drop(meta_new);

        // Rename swap, then fsync the root dir so the renames are durable.
        std::fs::rename(&data_new_path, self.root.join(DATA_PACK_FILE))?;
        std::fs::rename(&meta_new_path, self.root.join(META_LOG_FILE))?;
        if mem_copied {
            std::fs::rename(&mem_new_path, self.root.join(MEM_PACK_FILE))?;
        }
        // p112: the swept anchors file swaps in with the packs (reclaim_mem
        // path only — the file was written when the sweep built it).
        if reclaim_mem && mem_copied {
            std::fs::rename(&anchors_new_path, self.root.join(MEM_ANCHORS_FILE))?;
        }
        let dir = std::fs::File::open(&self.root)?;
        dir.sync_all()?;

        // Rebuild: swap the append handles (the old fds point at unlinked
        // inodes) and the read state atomically under the write lock. The
        // rename swap changed the pack files' inodes, invalidating any
        // prior caches by identity — persist the compacted state as the
        // new cache generation (replayed Heads all carry dso = the new
        // data extent): the tiny heads snap, plus a fresh full data.idx
        // (best-effort; a lost table costs one rescan at the next open,
        // with the whole recovered index riding the delta until the first
        // due merge).
        let data_append = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(self.root.join(DATA_PACK_FILE))?;
        let meta_append = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(self.root.join(META_LOG_FILE))?;
        let data_read = std::fs::OpenOptions::new()
            .read(true)
            .open(self.root.join(DATA_PACK_FILE))?;
        let snap_d0 = if heads_snap.is_empty() {
            MAGIC_LEN
        } else {
            data_len
        };
        let _ = persist_heads_snap(&self.root, snap_d0, &heads_snap);
        let mut new_sorted: Vec<(Hash, IndexEntry)> =
            new_index.iter().map(|(h, e)| (*h, *e)).collect();
        new_sorted.sort_unstable_by_key(|(h, _)| *h);
        let _idx_write = self
            .idx_write
            .lock()
            .map_err(|_| lock_poisoned("pack idx write"))?;
        let write_fresh_table = || -> Option<PackIdx> {
            let (a_dev, a_ino) = snap_dev_ino_path(&self.root, DATA_PACK_FILE).ok()?;
            let (b_dev, b_ino) = snap_dev_ino_path(&self.root, META_LOG_FILE).ok()?;
            let image = write_pack_idx(
                &self.root,
                IdxKind::Data,
                (a_dev, a_ino, b_dev, b_ino),
                data_len,
                meta_len,
                &PackIdx::empty(),
                &new_sorted,
            )
            .ok()?;
            let map = IdxMapping::map(&image.file, image.file_len).ok()?;
            Some(PackIdx {
                map: Some(map),
                a_dev,
                a_ino,
                b_dev,
                b_ino,
                a_len: data_len,
                b_len: meta_len,
                fanout: image.fanout,
                count: image.count,
            })
        };
        let new_tiered = match write_fresh_table() {
            Some(table) => TieredIndex::new(table, HashMap::new()),
            None => TieredIndex::new(PackIdx::empty(), new_index),
        };
        // p71: the shared table-rebase leg for the mem half — the copied
        // prefix kept every offset, so the collected IndexMem entries ARE
        // the new table's entries; write it through the same write_pack_idx
        // leg with the NEW files' identities (the rename swap dangled the
        // old table's, which used to cost the next mem open a full envelope
        // rescan — the recorded §4ba residual). Best-effort exactly like
        // the data side: a lost table costs one rescan, never a failed
        // compact. No mem pack present → no mem.idx (the mem_copied guard).
        if let Some((mem_a_len, mem_b_len, mem_index)) = mem_table {
            let mut mem_sorted: Vec<(Hash, IndexEntry)> = mem_index.into_iter().collect();
            mem_sorted.sort_unstable_by_key(|(h, _)| *h);
            let write_fresh_mem_table = || {
                let (a_dev, a_ino) = snap_dev_ino_path(&self.root, MEM_PACK_FILE).ok()?;
                let (b_dev, b_ino) = snap_dev_ino_path(&self.root, META_LOG_FILE).ok()?;
                write_pack_idx(
                    &self.root,
                    IdxKind::Mem,
                    (a_dev, a_ino, b_dev, b_ino),
                    mem_a_len,
                    mem_b_len,
                    &PackIdx::empty(),
                    &mem_sorted,
                )
                .ok()
            };
            let _ = write_fresh_mem_table();
        }
        {
            let mut wr = self
                .read
                .write()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            wr.index = new_tiered;
            wr.heads = heads_snap;
            wr.data = Some(data_read);
        }
        self.idx_meta_end
            .store(meta_len, std::sync::atomic::Ordering::Relaxed);
        *ap = AppendState {
            data: data_append,
            meta: meta_append,
            writer_lock: ap.writer_lock.take(),
            data_len,
            meta_len,
        };
        Ok(GcOutcome {
            data_bytes_before,
            data_bytes_after: data_len,
            mem_bytes_reclaimed,
            fs_objects_kept: reachable_count,
        })
    }

    /// p69: drop meta.log's dead prefix — the envelopes below C = min(
    /// mem.idx.b_len, data.idx.b_len), the span BOTH sorted tables already
    /// cover — and rebase every cache onto the shortened file. Neither
    /// pack file moves (append-only, immutable offsets), so the tables
    /// keep their entries and a_len watermarks; only their meta.log
    /// identity and b_len change. Live branch heads are re-carried into
    /// the new prefix (stale Head envelopes below C are dropped — the
    /// scan's latest-per-name rule makes them unreachable).
    ///
    /// Offline and quiesced: same contract as `compact` (caller holds the
    /// pending mutex and the pending set must be empty — run right after a
    /// checkpoint), PLUS no live MemStore / split / serve leg on the
    /// store: there is no flock, so the no-concurrent-writer rule is
    /// operator discipline (a live mem writer's IndexMem flush would
    /// interleave with the swap).
    ///
    /// `Noop(reason)` — never an error — when there is nothing to
    /// reclaim: either table missing or not adoptable (no provably dead
    /// prefix), or the reclaimable span below `min_reclaim_bytes`.
    pub(crate) fn compact_meta(
        &self,
        pending: &BTreeSet<Hash>,
        min_reclaim_bytes: u64,
    ) -> Result<CompactMetaOutcome> {
        self.check_writable()?;
        if !pending.is_empty() {
            return Err(CasError::InvalidInput(
                "compact_meta requires an empty pending set (checkpoint first)".into(),
            ));
        }
        let _ref_mutation = self
            .ref_mutation
            .lock()
            .map_err(|_| lock_poisoned("pack ref mutation"))?;
        let mut ap_lk = self
            .append
            .lock()
            .map_err(|_| lock_poisoned("pack append"))?;
        let ap = ap_lk.as_mut().ok_or_else(not_initialized)?;

        // Both tables must be present and adoptable (identity + watermarks
        // verified against the live files): the dead prefix is exactly the
        // span both cover. Anything less → nothing provably reclaimable.
        let mem_ro = match std::fs::OpenOptions::new()
            .read(true)
            .open(self.root.join(MEM_PACK_FILE))
        {
            Ok(f) => Some(f),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let mem_idx = mem_ro
            .as_ref()
            .and_then(|mem| load_pack_idx(&self.root, IdxKind::Mem, mem, &ap.meta));
        let data_idx = load_pack_idx(&self.root, IdxKind::Data, &ap.data, &ap.meta);
        let (Some(mem_idx), Some(data_idx)) = (mem_idx, data_idx) else {
            return Ok(CompactMetaOutcome::Noop(
                "mem.idx and data.idx not both present and adoptable (no dead prefix)".into(),
            ));
        };
        let cutoff = mem_idx.b_len.min(data_idx.b_len);
        // load_pack_idx guarantees b_len ≥ MAGIC_LEN.
        let reclaimable = cutoff - MAGIC_LEN;
        if reclaimable < min_reclaim_bytes {
            return Ok(CompactMetaOutcome::Noop(format!(
                "reclaimable prefix {reclaimable} bytes below the {min_reclaim_bytes}-byte threshold"
            )));
        }

        // The version gate FIRST: bump the version file to its compacted
        // form (base+4) before touching anything else. Any later crash
        // then leaves either the old format at version ≥6 (new binaries
        // read it identically — version_mode maps 6-9 onto 2-5's modes;
        // pre-p69 binaries refuse: availability loss only) or the new
        // format at version ≥6 (correct). A compacted store must never be
        // visible at ≤5: a pre-p69 binary would cold-scan it and lose the
        // covered index envelopes.
        let ver_old = std::fs::read(self.root.join("version"))?;
        let ver_new = compacted_version(&ver_old).ok_or_else(|| {
            CasError::InvalidInput(format!(
                "store root '{}' is not a pack-layout store (version: {})",
                self.root.display(),
                String::from_utf8_lossy(&ver_old[..ver_old.len().min(16)])
            ))
        })?;
        if ver_new != ver_old.as_slice() {
            persist_version_file(&self.root, ver_new)?;
        }

        // Snapshot the live heads (the read state under quiesce = the
        // durable heads) and the data extent: data.pack is untouched and
        // fully checkpointed, so its full extent is a true
        // data_sync_offset for every carried head.
        let heads = {
            let rd = self
                .read
                .read()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            rd.heads.clone()
        };
        let data_len = ap.data_len;
        let mut carried = Vec::new();
        for (name, head) in &heads {
            carried.extend_from_slice(&encode_head_record(name, &head.root, head.seqno, data_len));
        }
        let carried_prefix_len = MAGIC_LEN + carried.len() as u64;
        let rebase = |b_len: u64| b_len - cutoff + carried_prefix_len;

        // meta.log.new = magic ‖ carried live Head envelopes ‖ the
        // verbatim suffix [C, EOF), copied in bounded reads: every
        // envelope below C is either covered by both tables
        // (Index/IndexMem) or a stale head the carried set supersedes.
        let meta_eof = ap.meta.metadata().map_err(CasError::Io)?.len();
        let meta_new_path = self.root.join("meta.log.new");
        let mut meta_new = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&meta_new_path)?;
        meta_new.write_all(META_FILE_MAGIC)?;
        meta_new.write_all(&carried)?;
        let mut off = cutoff;
        let mut buf = vec![0u8; 1 << 20];
        while off < meta_eof {
            let n = (meta_eof - off).min(buf.len() as u64) as usize;
            ap.meta.read_exact_at(&mut buf[..n], off)?;
            meta_new.write_all(&buf[..n])?;
            off += n as u64;
        }
        meta_new.sync_data()?;
        let (b_dev, b_ino) = snap_dev_ino(&meta_new)?;
        drop(meta_new);

        // Rebase BOTH tables onto the new meta.log identity BEFORE the
        // rename: full rewrites through write_pack_idx (each tmp + fsync +
        // rename + dir fsync — the second dir fsync covers both), never
        // in-place header patches. The entries and a_len are unchanged
        // (neither pack file moves); b_len maps to the rebased coverage.
        let _idx_write = self
            .idx_write
            .lock()
            .map_err(|_| lock_poisoned("pack idx write"))?;
        write_pack_idx(
            &self.root,
            IdxKind::Mem,
            (mem_idx.a_dev, mem_idx.a_ino, b_dev, b_ino),
            mem_idx.a_len,
            rebase(mem_idx.b_len),
            &mem_idx,
            &[],
        )?;
        write_pack_idx(
            &self.root,
            IdxKind::Data,
            (data_idx.a_dev, data_idx.a_ino, b_dev, b_ino),
            data_idx.a_len,
            rebase(data_idx.b_len),
            &data_idx,
            &[],
        )?;

        // The heads snap must name the NEW meta identity while meta.log
        // still names the old file, so persist_heads_snap's path-stat is
        // hand-rolled here with the identity explicit; it lands BEFORE
        // the rename, with the dir fsync persist_snap_file omits.
        let snap_d0 = if heads.is_empty() {
            MAGIC_LEN
        } else {
            data_len
        };
        let (data_dev, data_ino) = snap_dev_ino_path(&self.root, DATA_PACK_FILE)?;
        let snap = encode_heads_snap(data_dev, data_ino, b_dev, b_ino, snap_d0, &heads)?;
        persist_snap_file(&self.root, INDEX_SNAP_FILE, &snap)?;
        std::fs::File::open(&self.root)?.sync_all()?;

        // The swap. Crash matrix (the ordering above exists for this):
        //  - crash BEFORE the rename: the rebased tables and the snap name
        //    meta.log.new's inode ≠ the live meta.log → adoption refused →
        //    a cold scan of the OLD, still-complete meta.log (every head,
        //    every envelope) → correct, just slow. The orphaned
        //    meta.log.new is overwritten by the next compaction.
        //  - crash AFTER: tables, snap, and meta.log all name the new
        //    identity → adopted. No mixed state loses data.
        std::fs::rename(&meta_new_path, self.root.join(META_LOG_FILE))?;
        std::fs::File::open(&self.root)?.sync_all()?;

        // Rebuild the in-memory state (compact's tail, minus the data.pack
        // swap — its append/read handles stay): a fresh meta.log append
        // handle, and the FS index re-tiered over the rebased data.idx
        // with the SAME delta (delta entries name pack offsets —
        // unaffected by the rebase). PackStore holds no mem-side index
        // state (that is MemStore's, which must not be live).
        let meta_append = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(self.root.join(META_LOG_FILE))?;
        let meta_len = meta_append.metadata().map_err(CasError::Io)?.len();
        let data_b_len = rebase(data_idx.b_len);
        let (delta, all_entries) = {
            let rd = self
                .read
                .read()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            (rd.index.delta_snapshot(), rd.index.entries())
        };
        let new_tiered = match load_pack_idx(&self.root, IdxKind::Data, &ap.data, &meta_append) {
            Some(table) => TieredIndex::new(table, delta),
            // Re-adopting the table just written should not fail; if it
            // does, ride the delta alone — the on-disk table still covers
            // data_b_len, so idx_meta_end below stays true.
            None => TieredIndex::new(PackIdx::empty(), all_entries.into_iter().collect()),
        };
        {
            let mut wr = self
                .read
                .write()
                .map_err(|_| lock_poisoned("pack read-state"))?;
            wr.index = new_tiered;
        }
        self.idx_meta_end
            .store(data_b_len, std::sync::atomic::Ordering::Relaxed);
        ap.meta = meta_append;
        ap.meta_len = meta_len;

        Ok(CompactMetaOutcome::Done(CompactMetaReport {
            cutoff,
            // Net file shrink: the dropped span minus the re-added carried
            // head envelopes (gross `reclaimable` is the threshold metric).
            // Saturates: on a tiny store the carried heads can exceed the
            // dropped span (the file grows) — allowed below the threshold.
            reclaimed: reclaimable.saturating_sub(carried_prefix_len - MAGIC_LEN),
            meta_len,
            carried_heads: heads.len(),
            mem_b_len: (mem_idx.b_len, rebase(mem_idx.b_len)),
            data_b_len: (data_idx.b_len, data_b_len),
            version: (
                String::from_utf8_lossy(&ver_old).trim_end().to_string(),
                String::from_utf8_lossy(ver_new).trim_end().to_string(),
            ),
        }))
    }
}

// ---------------------------------------------------------------------------
// Phase 9a: memory snapshots (mem.pack)
// ---------------------------------------------------------------------------

fn encode_index_mem_record(hash: &Hash, offset: u64, record_len: u64) -> Vec<u8> {
    let mut p = Vec::with_capacity(INDEX_PAYLOAD_LEN);
    p.extend_from_slice(&hash.0);
    p.extend_from_slice(&offset.to_le_bytes());
    p.extend_from_slice(&record_len.to_le_bytes());
    encode_meta_envelope(META_KIND_INDEX_MEM, &p)
}

/// Open `root/name` read+append, creating it with the magic written (or
/// validating the existing magic). Never truncates — the live-store rule.
fn open_pack_append(root: &Path, name: &str, magic: &[u8; 8]) -> Result<std::fs::File> {
    let path = root.join(name);
    match std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut f) => {
            f.write_all(magic)?;
            Ok(f)
        }
        Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .append(true)
                .open(&path)?;
            let mut buf = [0u8; MAGIC_LEN as usize];
            match f.read_exact_at(&mut buf, 0) {
                Ok(()) if &buf == magic => Ok(f),
                _ => Err(CasError::Corrupt(format!(
                    "{}: bad magic (not a pack file)",
                    path.display()
                ))),
            }
        }
        Err(e) => Err(e.into()),
    }
}

/// Open an existing pack data/meta file read-only, validating its magic.
/// Missing files and bad magic fail the open; nothing is created.
fn open_pack_existing(root: &Path, name: &str, magic: &[u8; 8]) -> Result<std::fs::File> {
    let path = root.join(name);
    let f = std::fs::OpenOptions::new()
        .read(true)
        .open(&path)
        .map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                format!("{}: {e}", path.display()),
            ))
        })?;
    let mut buf = [0u8; MAGIC_LEN as usize];
    match f.read_exact_at(&mut buf, 0) {
        Ok(()) if &buf == magic => Ok(f),
        _ => Err(CasError::Corrupt(format!(
            "{}: bad magic (not a pack file)",
            path.display()
        ))),
    }
}

/// The pre-p66 mem snapshot's adoption rule, mirroring load_index_snap:
/// parse + checksum + version, the same mem.pack/meta.log identities (a
/// compact rename swap invalidates), and both files still reaching the
/// snapshotted positions (a recover-truncate below them invalidates).
/// Migration only: the snap is never written anymore (the p66 mem.idx
/// merge replaced it) — an adopted snap becomes the two-tier index's
/// delta, and the first merge writes mem.idx and removes the snap.
fn load_mem_snap(
    root: &Path,
    mem: &std::fs::File,
    meta: &std::fs::File,
) -> Option<(u64, u64, HashMap<Hash, IndexEntry>)> {
    let b = read_snap_file(root, MEM_SNAP_FILE, MEM_SNAP_MAGIC, SNAP_VERSION)?;
    let mut c = SnapCursor {
        b: &b[12..b.len() - 8],
        pos: 0,
    };
    let (mem_dev, mem_ino) = (c.u64()?, c.u64()?);
    let (meta_dev, meta_ino) = (c.u64()?, c.u64()?);
    let (mem_len, meta_end) = (c.u64()?, c.u64()?);
    if mem_len < MAGIC_LEN || meta_end < MAGIC_LEN {
        return None;
    }
    let index_count = c.u32()?;
    let index = c.index_entries(index_count)?;
    if !c.done() {
        return None;
    }
    if snap_dev_ino(mem).ok()? != (mem_dev, mem_ino)
        || snap_dev_ino(meta).ok()? != (meta_dev, meta_ino)
    {
        return None;
    }
    if mem.metadata().ok()?.len() < mem_len || meta.metadata().ok()?.len() < meta_end {
        return None;
    }
    Some((mem_len, meta_end, index))
}

// -- p66/p68: the sorted .idx table (each pack half's on-disk index cache) ---

/// p68: the two pack halves share one table format; which half a table
/// caches is fixed by its file name and magic.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum IdxKind {
    Mem,
    Data,
}

impl IdxKind {
    fn file_name(self) -> &'static str {
        match self {
            IdxKind::Mem => MEM_IDX_FILE,
            IdxKind::Data => DATA_IDX_FILE,
        }
    }

    fn magic(self) -> &'static [u8; 8] {
        match self {
            IdxKind::Mem => b"avpmidx1",
            IdxKind::Data => b"avpdidx1",
        }
    }

    /// The half's data pack file + the shared meta.log — the table's two
    /// identity/coverage files.
    fn pack_files(self) -> (&'static str, &'static str) {
        match self {
            IdxKind::Mem => (MEM_PACK_FILE, META_LOG_FILE),
            IdxKind::Data => (DATA_PACK_FILE, META_LOG_FILE),
        }
    }
}

const PACK_IDX_VERSION: u32 = 1;
/// magic(8) ‖ version(4) ‖ pack-A (dev,ino) ‖ pack-B (dev,ino) ‖ a_len ‖
/// b_len — the header is everything before the fanout. Pack-A is the
/// half's data file (mem.pack / data.pack), pack-B the shared meta.log.
const PACK_IDX_HEADER_LEN: usize = 8 + 4 + 6 * 8;
const PACK_IDX_FANOUT_LEN: usize = 256 * 4;
/// The sorted hash array starts right after header+fanout; the offset
/// array after 32N bytes, the record-len array after 40N, and the 32-byte
/// blake3 trailer closes the file (44N + 1116 bytes total).
const PACK_IDX_HASHES_OFF: usize = PACK_IDX_HEADER_LEN + PACK_IDX_FANOUT_LEN;
const PACK_IDX_TRAILER_LEN: usize = 32;

/// A read-only MAP_PRIVATE mapping of one verified mem.idx table, unmapped
/// on drop. The table file is immutable once renamed into place — a merge
/// replaces it by rename, never writes in place — so the mapped bytes
/// cannot change under a reader (LiveMapping's immutability argument, with
/// the rename for the pause).
struct IdxMapping {
    addr: *mut u8,
    len: usize,
}

// SAFETY: PROT_READ and immutable-by-rename (above): no thread can mutate
// the mapped bytes while a reader holds the mapping, so a raw mmap address
// is a plain shared read-only buffer.
unsafe impl Send for IdxMapping {}
unsafe impl Sync for IdxMapping {}

impl IdxMapping {
    /// Map the first `len` bytes of `f` read-only, refusing a length the
    /// file does not reach. mmap itself accepts a length past the file's
    /// end: the mapping resolves and the first access to a page the file
    /// covers no part of raises SIGBUS — how a table emptied by a colliding
    /// writer's O_TRUNC (the pid-tagged merge tmp race) or replaced by a
    /// shorter file reached `PackIdx::probe` as a crash instead of an
    /// error. With the bound checked here every caller degrades to "no
    /// table adopted" and replays the tail. One fstat per adoption. The
    /// check narrows the window rather than closing it: a truncate landing
    /// between this fstat and the mmap still faults on access.
    fn map(f: &std::fs::File, len: u64) -> Result<IdxMapping> {
        let file_len = f.metadata()?.len();
        if len > file_len {
            return Err(CasError::Corrupt(format!(
                "idx table mapping of {len} bytes exceeds the file's {file_len} bytes"
            )));
        }
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                f.as_raw_fd(),
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(CasError::Io(std::io::Error::last_os_error()));
        }
        Ok(IdxMapping {
            addr: addr.cast(),
            len: len as usize,
        })
    }

    fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.addr.cast(), self.len) }
    }
}

impl Drop for IdxMapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.addr.cast(), self.len) };
    }
}

/// One verified .idx table, mmap'd read-only and probed in place (no
/// load-first): the git .idx v2 shape adapted to the append-only pack
/// layout. A 256-way fanout on the hash's first byte over a contiguous
/// sorted hash array, then parallel offset (u64) / record-len (u32)
/// arrays; a blake3 trailer over every preceding byte makes a torn or
/// partial table fail the open-time verify instead of answering wrong. A
/// probe touches only the fanout (cached here) plus ~log2(bucket) hash
/// lines and one offsets/lens line — faulted in from the page cache on
/// demand, never deserialized into RAM.
struct PackIdx {
    map: Option<IdxMapping>, // None: the empty table (no idx adopted)
    a_dev: u64,
    a_ino: u64,
    b_dev: u64,
    b_ino: u64,
    /// Coverage watermarks, same semantics as the old snap's: the table
    /// carries every Index/IndexMem envelope before b_len naming a record
    /// inside its pack file's consistent prefix before a_len.
    a_len: u64,
    b_len: u64,
    fanout: [u32; 256],
    count: u32,
}

impl PackIdx {
    fn empty() -> PackIdx {
        PackIdx {
            map: None,
            a_dev: 0,
            a_ino: 0,
            b_dev: 0,
            b_ino: 0,
            a_len: MAGIC_LEN,
            b_len: MAGIC_LEN,
            fanout: [0; 256],
            count: 0,
        }
    }

    /// The i-th hash of the sorted array (i < count), read out of the
    /// mapping; None past the end (the merge-join's exhaustion test).
    fn hash_at(&self, i: u32) -> Option<Hash> {
        if i >= self.count {
            return None;
        }
        let map = self.map.as_ref()?;
        let at = PACK_IDX_HASHES_OFF + 32 * i as usize;
        Some(Hash(
            map.bytes()[at..at + 32].try_into().expect("hash slot"),
        ))
    }

    /// The i-th (offset, record-len) pair of the parallel arrays.
    fn entry_at(&self, i: u32) -> IndexEntry {
        let map = self
            .map
            .as_ref()
            .expect("entry_at: i < count implies a table");
        let b = map.bytes();
        let n = self.count as usize;
        let i = i as usize;
        let offs = PACK_IDX_HASHES_OFF + 32 * n + 8 * i;
        let lens = PACK_IDX_HASHES_OFF + 40 * n + 4 * i;
        let offset = u64::from_le_bytes(b[offs..offs + 8].try_into().expect("offset slot"));
        let record_len = u32::from_le_bytes(b[lens..lens + 4].try_into().expect("len slot")) as u64;
        IndexEntry { offset, record_len }
    }

    /// hash → (offset, record-len): the fanout bucket for the hash's first
    /// byte, then a binary search inside it. Lock-free past the caller's
    /// Arc clone — the mapping is immutable.
    fn probe(&self, hash: &Hash) -> Option<IndexEntry> {
        self.map.as_ref()?;
        let bucket = hash.0[0] as usize;
        let mut lo = if bucket == 0 {
            0
        } else {
            self.fanout[bucket - 1]
        };
        let mut hi = self.fanout[bucket];
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let m = self.hash_at(mid).expect("mid < hi <= count");
            match m.0.cmp(&hash.0) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(self.entry_at(mid)),
            }
        }
        None
    }
}

/// Verify + map an .idx file: framing (magic, version), a monotone
/// fanout, exact length for the count it claims, and the blake3 trailer
/// over every preceding byte (streamed in bounded reads — the file is not
/// bulk-read into RAM, and the mapping is made only after the verify).
/// None on any deviation: a missing or torn cache means the
/// migration/envelope fallback, never an error. The pack-identity and
/// coverage adoption rules live in load_pack_idx.
fn read_pack_idx(f: &std::fs::File, kind: IdxKind) -> Option<PackIdx> {
    let file_len = f.metadata().ok()?.len();
    if file_len < (PACK_IDX_HASHES_OFF + PACK_IDX_TRAILER_LEN) as u64 {
        return None;
    }
    let mut hdr = [0u8; PACK_IDX_HEADER_LEN];
    f.read_exact_at(&mut hdr, 0).ok()?;
    if hdr[..8] != kind.magic()[..] {
        return None;
    }
    if u32::from_le_bytes(hdr[8..12].try_into().ok()?) != PACK_IDX_VERSION {
        return None;
    }
    let u64_at = |off: usize| -> Option<u64> {
        Some(u64::from_le_bytes(hdr[off..off + 8].try_into().ok()?))
    };
    let (a_dev, a_ino) = (u64_at(12)?, u64_at(20)?);
    let (b_dev, b_ino) = (u64_at(28)?, u64_at(36)?);
    let (a_len, b_len) = (u64_at(44)?, u64_at(52)?);
    let mut fanout_b = [0u8; PACK_IDX_FANOUT_LEN];
    f.read_exact_at(&mut fanout_b, PACK_IDX_HEADER_LEN as u64)
        .ok()?;
    let mut fanout = [0u32; 256];
    for (i, b) in fanout_b.chunks_exact(4).enumerate() {
        fanout[i] = u32::from_le_bytes(b.try_into().ok()?);
        if i > 0 && fanout[i] < fanout[i - 1] {
            return None; // the fanout is cumulative: monotone by construction
        }
    }
    let count = fanout[255];
    let want = PACK_IDX_HASHES_OFF as u64 + 44 * u64::from(count) + PACK_IDX_TRAILER_LEN as u64;
    if file_len != want {
        return None;
    }
    // The trailer: blake3 of every byte before the last 32, streamed.
    let mut h = blake3::Hasher::new();
    let mut off = 0u64;
    let body = file_len - PACK_IDX_TRAILER_LEN as u64;
    let mut chunk = vec![0u8; 1 << 20];
    while off < body {
        let n = (body - off).min(chunk.len() as u64) as usize;
        f.read_exact_at(&mut chunk[..n], off).ok()?;
        h.update(&chunk[..n]);
        off += n as u64;
    }
    let mut trailer = [0u8; PACK_IDX_TRAILER_LEN];
    f.read_exact_at(&mut trailer, body).ok()?;
    if h.finalize().as_bytes() != &trailer {
        return None;
    }
    let map = IdxMapping::map(f, file_len).ok()?;
    Some(PackIdx {
        map: Some(map),
        a_dev,
        a_ino,
        b_dev,
        b_ino,
        a_len,
        b_len,
        fanout,
        count,
    })
}

/// Adopt an .idx table iff it verifies (read_pack_idx), names these exact
/// pack files (dev+ino — a compact rename swap invalidates it), and both
/// files still reach its watermarks (a recover-truncate below them
/// invalidates it) — the same adoption rule the pre-p66 snap had.
fn load_pack_idx(
    root: &Path,
    kind: IdxKind,
    fa: &std::fs::File,
    fb: &std::fs::File,
) -> Option<PackIdx> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .open(root.join(kind.file_name()))
        .ok()?;
    let idx = read_pack_idx(&f, kind)?;
    if idx.a_len < MAGIC_LEN || idx.b_len < MAGIC_LEN {
        return None;
    }
    if snap_dev_ino(fa).ok()? != (idx.a_dev, idx.a_ino)
        || snap_dev_ino(fb).ok()? != (idx.b_dev, idx.b_ino)
    {
        return None;
    }
    if fa.metadata().ok()?.len() < idx.a_len || fb.metadata().ok()?.len() < idx.b_len {
        return None;
    }
    Some(idx)
}

/// Invoke `f` on every entry of base ∪ delta in hash order, the delta
/// winning ties: a hash in both is yielded once, as the delta's copy (its
/// content is identical by CAS construction, so the choice is otherwise
/// unobservable). Runs the two sorted streams together — no merged
/// intermediate is materialized (the 29 GB store's table is ~7M entries).
fn for_each_merged<E>(
    base: &PackIdx,
    delta_sorted: &[(Hash, IndexEntry)],
    f: &mut impl FnMut(&Hash, &IndexEntry) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    let mut bi = 0;
    let mut di = 0;
    loop {
        let b = base.hash_at(bi).map(|h| (h, base.entry_at(bi)));
        match (b, delta_sorted.get(di)) {
            (Some((bh, be)), Some((dh, de))) => match bh.0.cmp(&dh.0) {
                std::cmp::Ordering::Equal => {
                    f(dh, de)?;
                    bi += 1;
                    di += 1;
                }
                std::cmp::Ordering::Less => {
                    f(&bh, &be)?;
                    bi += 1;
                }
                std::cmp::Ordering::Greater => {
                    f(dh, de)?;
                    di += 1;
                }
            },
            (Some((bh, be)), None) => {
                f(&bh, &be)?;
                bi += 1;
            }
            (None, Some((dh, de))) => {
                f(dh, de)?;
                di += 1;
            }
            (None, None) => return Ok(()),
        }
    }
}

/// Write adapter hashing every byte it forwards: the mem.idx trailer
/// covers the whole table without a second pass over the written bytes.
struct HashingWriter<'a> {
    f: &'a mut std::fs::File,
    h: blake3::Hasher,
}

impl std::io::Write for HashingWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.f.write(buf)?;
        self.h.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.f.flush()
    }
}

/// What a just-serialized .idx table claims: the computed fanout, total
/// count, and exact file length — everything the merge needs to map and
/// adopt the image it wrote (its own fsynced bytes are not re-verified;
/// the open path's read_pack_idx is the validator a later open runs).
struct PackIdxImage {
    fanout: [u32; 256],
    count: u32,
    file_len: u64,
    /// The written table's own fd, still open across the rename (see
    /// `write_pack_idx`).
    file: std::fs::File,
}

/// Per-process sequence for `.idx` merge tmp names: two writers in one
/// process share a pid, so the pid tag alone collided (see
/// `write_pack_idx`).
static IDX_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The tmp path one `.idx` table write uses: `{kind}.tmp.{pid}.{seq}`,
/// unique per call within a process, and still attributable to a dead
/// writer by pid (see `sweep_idx_tmps`).
fn idx_tmp_path(root: &Path, kind: IdxKind) -> PathBuf {
    root.join(format!(
        "{}.tmp.{}.{}",
        kind.file_name(),
        std::process::id(),
        IDX_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

/// Serialize base ∪ delta as a NEW .idx table: tmp file, fsync, atomic
/// rename over the kind's table file, dir fsync (compact's rename
/// discipline). A crash before the rename leaves the old table (or none)
/// plus the orphaned tmp — swept at the next open — and the envelopes
/// still cover everything.
fn write_pack_idx(
    root: &Path,
    kind: IdxKind,
    ids: (u64, u64, u64, u64),
    a_len: u64,
    b_len: u64,
    base: &PackIdx,
    delta_sorted: &[(Hash, IndexEntry)],
) -> Result<PackIdxImage> {
    for (_, e) in delta_sorted {
        if e.record_len > u32::MAX as u64 {
            return Err(CasError::InvalidInput(format!(
                "{}: record length exceeds the u32 table field",
                kind.file_name()
            )));
        }
    }
    // The merged fanout: the base's cumulative counts plus one per delta
    // hash the base does not already name (ties merge to the delta copy).
    let mut adds = [0u32; 256];
    let mut new_count = u64::from(base.count);
    for (h, _) in delta_sorted {
        if base.probe(h).is_none() {
            adds[h.0[0] as usize] += 1;
            new_count += 1;
        }
    }
    if new_count > u32::MAX as u64 {
        return Err(CasError::InvalidInput(format!(
            "{}: index too large",
            kind.file_name()
        )));
    }
    let count = new_count as u32;
    let mut fanout = [0u32; 256];
    let mut run = 0u32;
    for ((fo, &add), &bf) in fanout.iter_mut().zip(adds.iter()).zip(base.fanout.iter()) {
        run += add;
        *fo = bf + run;
    }
    let file_len = PACK_IDX_HASHES_OFF as u64 + 44 * u64::from(count) + PACK_IDX_TRAILER_LEN as u64;

    // p71: the tmp is tagged with the writer's pid so the open-time sweeps
    // (sweep_idx_tmps) can tell a crash orphan from a LIVE sibling's
    // in-flight merge — the pre-p71 fixed name let one process's open
    // erase another's merge tmp mid-write. The rename target is the bare
    // table name either way.
    //
    // Two writers in ONE process share a pid — two MemStore instances on
    // one root (the merge-commit, runtime-checkpoint and merge-back legs
    // each open their own) — so the pid alone still collided: the loser's
    // O_TRUNC emptied the winner's in-flight tmp. A per-process sequence
    // number makes every tmp name unique.
    let tmp = idx_tmp_path(root, kind);
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    let digest = {
        let mut w = std::io::BufWriter::with_capacity(
            1 << 20,
            HashingWriter {
                f: &mut f,
                h: blake3::Hasher::new(),
            },
        );
        w.write_all(kind.magic())?;
        w.write_all(&PACK_IDX_VERSION.to_le_bytes())?;
        for v in [ids.0, ids.1, ids.2, ids.3, a_len, b_len] {
            w.write_all(&v.to_le_bytes())?;
        }
        for b in fanout {
            w.write_all(&b.to_le_bytes())?;
        }
        for_each_merged(base, delta_sorted, &mut |h, _| w.write_all(&h.0))?;
        for_each_merged(base, delta_sorted, &mut |_, e| {
            w.write_all(&e.offset.to_le_bytes())
        })?;
        for_each_merged(base, delta_sorted, &mut |_, e| {
            w.write_all(&(e.record_len as u32).to_le_bytes())
        })?;
        w.into_inner()
            .map_err(|e| CasError::Io(e.into_error()))?
            .h
            .finalize()
    };
    f.write_all(digest.as_bytes())?;
    std::fs::rename(&tmp, root.join(kind.file_name()))?;
    // No fsync, like the heads snap: the table is a validated cache.
    // `load_pack_idx` rejects a torn table (trailer checksum), one naming
    // other pack files (dev+ino), and one whose recorded extents the packs no
    // longer reach — a lost or stale table only lengthens the next open's
    // tail replay, and `merge` is already best-effort at its call site.
    Ok(PackIdxImage {
        fanout,
        count,
        file_len,
        // The inode this call wrote, still open across the rename: the
        // caller maps THIS file, never one a sibling renamed over the
        // table name between the rename and a re-open by name.
        file: f,
    })
}

/// p71: sweep orphaned .idx merge tmps for `kind` in `root`: the legacy
/// untagged `{kind}.tmp` (pre-p71 crash orphans) plus every pid-tagged
/// `{kind}.tmp.<pid>` whose writer is DEAD (/proc/<pid> gone — the same
/// /proc liveness idiom the maps parse relies on). A live sibling's
/// in-flight merge tmp survives — the pre-p71 unconditional sweep could
/// erase it mid-merge (the recorded residual: best-effort, a missed sweep
/// costs a rescan, never correctness).
fn sweep_idx_tmps(root: &Path, kind: IdxKind) {
    let base = format!("{}.tmp", kind.file_name());
    let _ = std::fs::remove_file(root.join(&base));
    let prefix = format!("{base}.");
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let dead = name
            .to_str()
            .and_then(|n| n.strip_prefix(&prefix))
            .and_then(|rest| rest.split('.').next())
            .and_then(|pid| pid.parse::<u64>().ok())
            .is_some_and(|pid| !Path::new(&format!("/proc/{pid}")).exists());
        if dead {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// A pack half's live index: the p66 two-tier form of the p65 RwLock-
/// shared HashMap. The BASE is the mmap'd sorted table (.idx) probed in
/// place under a read guard — fanout bucket + binary search with no Arc
/// clone; the DELTA is the small in-memory map of entries appended since
/// the last merge, bounded by the merge lag. Lookup checks the delta
/// first, then the base; writer inserts go to the delta under its write
/// lock. Same-hash-in-both happens only across a merge swap (merge
/// snapshots the delta, swaps the base in, THEN clears the delta — a
/// probe in that window can see the entry in both; the copies are
/// content-identical by CAS construction, so either answer is correct —
/// the delta's is the one returned).
/// p108: the parallel land's lock-free probe view over the index state at
/// land start (see TieredIndex::land_probe). A miss here plus the writer's
/// this-land dedup set is the full append authority.
pub(crate) struct LandProbe {
    base: Arc<PackIdx>,
    delta: HashMap<Hash, IndexEntry>,
}

impl LandProbe {
    pub(crate) fn contains(&self, hash: &Hash) -> bool {
        self.delta.contains_key(hash) || self.base.probe(hash).is_some()
    }
}

pub(crate) struct TieredIndex {
    delta: RwLock<HashMap<Hash, IndexEntry>>,
    base: RwLock<Arc<PackIdx>>,
}

impl TieredIndex {
    fn new(base: PackIdx, delta: HashMap<Hash, IndexEntry>) -> TieredIndex {
        TieredIndex {
            delta: RwLock::new(delta),
            base: RwLock::new(Arc::new(base)),
        }
    }

    /// hash → (offset, record-len): delta first, then the base probe.
    pub(crate) fn get(&self, hash: &Hash) -> Option<IndexEntry> {
        if let Some(e) = self.delta.read().ok()?.get(hash) {
            return Some(*e);
        }
        let base = self.base.read().ok()?;
        base.probe(hash)
    }

    pub(crate) fn contains(&self, hash: &Hash) -> bool {
        self.get(hash).is_some()
    }

    /// Every (hash, offset, record-len) the index holds: the delta map plus
    /// a walk of the sorted base table. Offline inspection only (store_dump
    /// --list-objects); never on a hot path.
    fn collect_entries(&self) -> Vec<(Hash, u64, u64)> {
        let mut out: Vec<(Hash, u64, u64)> = Vec::new();
        if let Ok(base) = self.base.read() {
            let mut i = 0;
            while let Some(h) = base.hash_at(i) {
                let e = base.entry_at(i);
                out.push((h, e.offset, e.record_len));
                i += 1;
            }
        }
        if let Ok(delta) = self.delta.read() {
            out.extend(delta.iter().map(|(h, e)| (*h, e.offset, e.record_len)));
        }
        out
    }

    /// The writer's append-side insert (delta only; the write lock wraps
    /// just the insert — hasher lookups block for nanoseconds, never for
    /// an append).
    fn insert(&self, hash: Hash, entry: IndexEntry) -> Result<()> {
        self.delta
            .write()
            .map_err(|_| lock_poisoned("pack idx delta"))?
            .insert(hash, entry);
        Ok(())
    }

    /// Base + delta entry count — the merge cadence's size term.
    fn total_len(&self) -> usize {
        let base = self.base.read().map(|b| b.count as usize).unwrap_or(0);
        let delta = self.delta.read().map(|d| d.len()).unwrap_or(0);
        base + delta
    }

    /// p108: clone the current index state into a lock-free probe view for
    /// the parallel land's workers — the base's Arc (the mmap'd table is
    /// probed in place) plus a plain clone of the small delta map. Exact
    /// under the p70 append epoch (no sibling inserts while a land holds
    /// it). Probing this instead of the live TieredIndex keeps the workers
    /// off the RwLock + per-probe Arc clone that the p88 probe-width bench
    /// showed not scaling (3.3 → 5.1 Mprobes/s from 1 → 16 threads).
    fn land_probe(&self) -> Result<LandProbe> {
        let base = self
            .base
            .read()
            .map_err(|_| lock_poisoned("pack idx base"))
            .map(|b| Arc::clone(&b))?;
        let delta = self
            .delta
            .read()
            .map_err(|_| lock_poisoned("pack idx delta"))?
            .clone();
        Ok(LandProbe { base, delta })
    }

    /// (delta, base) entry counts — the open-timing measurement hook.
    fn tier_sizes(&self) -> (usize, usize) {
        let delta = self.delta.read().map(|d| d.len()).unwrap_or(0);
        let base = self.base.read().map(|b| b.count as usize).unwrap_or(0);
        (delta, base)
    }

    /// A consistent (hash, entry) snapshot of base ∪ delta, the delta
    /// winning ties — for the diagnostics/compaction full walks only
    /// (O(n), exactly the cost class of the HashMap clones they replace).
    fn entries(&self) -> Vec<(Hash, IndexEntry)> {
        let base = self
            .base
            .read()
            .map(|b| b.clone())
            .unwrap_or_else(|_| Arc::new(PackIdx::empty()));
        let delta: HashMap<Hash, IndexEntry> =
            self.delta.read().map(|d| d.clone()).unwrap_or_default();
        let mut out: Vec<(Hash, IndexEntry)> =
            Vec::with_capacity(base.count as usize + delta.len());
        for i in 0..base.count {
            if let Some(h) = base.hash_at(i) {
                if !delta.contains_key(&h) {
                    out.push((h, base.entry_at(i)));
                }
            }
        }
        out.extend(delta);
        out
    }

    /// p69: a clone of the delta map alone — compact_meta carries it
    /// across the meta.log rebase unchanged (delta entries name pack
    /// offsets, which the log's shortening never touches).
    fn delta_snapshot(&self) -> HashMap<Hash, IndexEntry> {
        self.delta.read().map(|d| d.clone()).unwrap_or_default()
    }

    /// Fold the delta into a NEW .idx of `kind` (sorted-merge base ∪
    /// delta, delta winning ties): write tmp + fsync + rename, swap the
    /// base Arc, clear the delta. Ok(true) = a new table was written and
    /// swapped in; Ok(false) = the delta was empty (the on-disk table
    /// already covers everything — no store-sized rewrite for a no-op).
    /// Best-effort at the call site: a failed merge leaves the old table
    /// plus the delta and is retried at the next due commit. Readers
    /// mid-probe hold the old Arc, so the old mapping stays alive until
    /// they drop it. (a_len, b_len) are the coverage watermarks stamped
    /// into the table: the half's pack-file extent and the shared
    /// meta.log extent the delta's envelopes reached.
    fn merge(&self, root: &Path, kind: IdxKind, a_len: u64, b_len: u64) -> Result<bool> {
        let base = self
            .base
            .read()
            .map_err(|_| lock_poisoned("pack idx base"))?
            .clone();
        let mut delta_sorted: Vec<(Hash, IndexEntry)> = {
            let d = self
                .delta
                .read()
                .map_err(|_| lock_poisoned("pack idx delta"))?;
            if d.is_empty() {
                return Ok(false);
            }
            d.iter().map(|(h, e)| (*h, *e)).collect()
        };
        delta_sorted.sort_unstable_by_key(|(h, _)| *h);
        let (a_name, b_name) = kind.pack_files();
        let (a_dev, a_ino) = snap_dev_ino_path(root, a_name)?;
        let (b_dev, b_ino) = snap_dev_ino_path(root, b_name)?;
        let image = write_pack_idx(
            root,
            kind,
            (a_dev, a_ino, b_dev, b_ino),
            a_len,
            b_len,
            &base,
            &delta_sorted,
        )?;
        let map = IdxMapping::map(&image.file, image.file_len)?;
        let new_idx = PackIdx {
            map: Some(map),
            a_dev,
            a_ino,
            b_dev,
            b_ino,
            a_len,
            b_len,
            fanout: image.fanout,
            count: image.count,
        };
        // Swap the base BEFORE clearing the delta: a probe mid-swap then
        // sees a merged entry in both (delta wins; identical content),
        // never in neither.
        *self
            .base
            .write()
            .map_err(|_| lock_poisoned("pack idx base"))? = Arc::new(new_idx);
        self.delta
            .write()
            .map_err(|_| lock_poisoned("pack idx delta"))?
            .clear();
        Ok(true)
    }
}

/// p66: the merge cadence — when a commit folds the delta into the
/// on-disk sorted table. A merge rewrites the whole table ∝ STORE size
/// (the 29 GB gate store's mem table is ~300 MB), so a per-commit merge
/// would tax every checkpoint exactly as the p64 snap rewrite did; it is
/// amortized two ways. At or below PACK_IDX_MERGE_SMALL entries the table
/// is ~360 KB at most — cheaper to rewrite per commit than the open-time
/// tail rescan a skipped merge buys back, so small stores keep the
/// every-commit cadence. Past it, commit merges only once the meta.log
/// delta past the on-disk table's recorded coverage reaches
/// pack_idx_merge_lag(index_len).
///
/// The every-commit band is deliberately narrow. A 128-source fan-in store
/// sits at ~36k entries (~1.6 MB table) and measured 1.7 ms per merge — 11%
/// of the whole fan-in — while its meta.log grows only ~77 KB per operation,
/// so under the old 65_536-entry band it rewrote the table 128 times to save
/// an open-time replay it never reached. The lag floor bounds that replay at
/// 4 MiB regardless of where the band ends.
///
/// p67: the lag is size-proportional — max(4 MiB, table/16) — replacing
/// the p66 fixed 16 MiB. The 1/16 ratio bounds the worst-case open-time
/// tail replay to a fixed fraction of the merge rewrite it amortizes, and
/// it scales the window DOWN with the table: at the 29 GB gate store
/// (~6.2M entries ≈ 272 MB) the rule lands at ~16.5 MiB — the p66
/// constant's sizing, preserved by construction — while a mid-band store
/// bounds its replay to the 4 MiB floor instead of paying the fixed
/// window's full ~200 ms at the edge (the §4av residual). The floor keeps
/// the SMALL-clause handoff continuous: just past it the table is ~2.8 MB,
/// and a sub-floor window would merge near-per-commit against a table
/// still cheap to rewrite. The lag is measured from the table's own
/// recorded meta.log coverage, so it accumulates ACROSS processes (one
/// commit per memsnap invocation / one write_ref per FS checkpoint).
/// Durability is unchanged: every commit still fsyncs its envelopes, and
/// the open's tail harvest replays whatever the table does not cover — a
/// crash between commits recovers through that rescan, never through the
/// cache. (p65 used the same cadence for the serialized-HashMap snap
/// persist the merge replaces; p68 extends the cadence to the FS half.)
const PACK_IDX_MERGE_SMALL: usize = 8_192;
/// p67: the merge-lag floor (the cadence above).
const PACK_IDX_MERGE_LAG_FLOOR: u64 = 4 * 1024 * 1024;
/// The on-disk table's bytes per entry (32 B hash + 8 B offset + 4 B len;
/// the header/fanout/trailer are constant) — the lag's size proxy.
const PACK_IDX_ENTRY_BYTES: u64 = 44;

/// p67: the size-proportional merge lag — max(4 MiB, table_bytes/16).
/// Envelopes are 61 B each, so a 4 MiB lag ≈ 68k appended records and a
/// 16.5 MiB lag ≈ 276k — the in-memory delta's size bound.
fn pack_idx_merge_lag(index_len: usize) -> u64 {
    ((index_len as u64) * PACK_IDX_ENTRY_BYTES / 16).max(PACK_IDX_MERGE_LAG_FLOOR)
}

/// The commit-side merge decision (the cadence above). `idx_meta_end` is
/// the ON-DISK table's coverage — MAGIC_LEN when no table was adopted at
/// open, so a table-less store past the lag re-establishes the cache at
/// its first commit.
fn pack_idx_merge_due(index_len: usize, idx_meta_end: u64, meta_end: u64) -> bool {
    index_len <= PACK_IDX_MERGE_SMALL
        || meta_end.saturating_sub(idx_meta_end) >= pack_idx_merge_lag(index_len)
}

/// A table-less memory store otherwise rescans and validates the whole pack
/// on every open until the lag crosses 4 MiB. Establish its first table once
/// within the historical 65_536-entry band (at most ~2.75 MiB); an adopted
/// table always stays on the p67 lag above, and larger cold stores wait for
/// that lag rather than paying an unbounded store-sized rewrite. An adopted
/// base with a MAGIC_LEN sibling-coverage watermark is not table-less.
const MEM_IDX_INITIAL_TABLE_MAX: usize = 65_536;

fn mem_idx_initial_table_due(index_len: usize, idx_meta_end: u64, base_len: usize) -> bool {
    idx_meta_end == MAGIC_LEN
        && base_len == 0
        && index_len > PACK_IDX_MERGE_SMALL
        && index_len <= MEM_IDX_INITIAL_TABLE_MAX
}

/// Phase 9a: the mem.pack half of a store — writer/reader for CAS-shaped
/// memory snapshots. Opens the store WITHOUT truncating anything: the FS
/// daemon may be live and appending to data.pack/meta.log, so a torn tail
/// simply ends the scan prefix here (the same discipline `open_read_only`
/// applies to the FS half). mem.pack has a single writer (this tool);
/// meta.log is shared with the daemon, so buffered IndexMem envelopes are
/// flushed one envelope per write() on O_APPEND — the interleave discipline
/// the FS writer already relies on.
pub struct MemStore {
    root: PathBuf,
    mem: std::fs::File,
    mem_len: u64,
    meta: std::fs::File,
    data: Option<std::fs::File>,
    /// p66: the two-tier live index (TieredIndex) — the split's hasher threads
    /// probe it per dedup lookup (shared_index): the small delta map first,
    /// then a lock-free binary search over the mmap'd base table, while the
    /// writer thread's append path is the only writer (a delta write lock
    /// around the insert alone). Replaces the p65 RwLock-shared HashMap,
    /// whose per-open rebuild cost ~1 s and held ~300 MB of RAM at the
    /// 29 GB gate store.
    index: Arc<TieredIndex>,
    pending: Vec<Vec<u8>>,
    /// The ON-DISK mem.idx table's recorded meta.log coverage, as adopted
    /// at open (MAGIC_LEN when no table was adopted). The merge cadence's
    /// lag baseline; advanced only by a successful merge.
    idx_meta_end: u64,
    /// p70: the meta.log harvest watermark — the envelope position the delta
    /// is complete up to (open sets it; begin_append_epoch's resync advances
    /// it over foreign siblings' envelopes). Own buffered envelopes are
    /// tracked in `pending`, not here.
    meta_pos: u64,
    /// Phase 20: mirror of the store's version-file compression flag —
    /// page-chunk records encode compressed when set.
    compress: bool,
    /// Opened by `open_read_only`: read paths work against the frozen
    /// consistent prefix; every mutating call fails closed.
    read_only: bool,
}

impl MemStore {
    /// Open the mem half of an existing pack store. The version file must
    /// name the pack layout; mem.pack is created lazily; meta.log is opened
    /// (created with magic if the store was never initialized); data.pack is
    /// opened when present, only for the closing fsync. The index is the
    /// two-tier form: a verified mem.idx table is adopted as the mmap'd
    /// base (no load-first), and the IndexMem envelopes past its coverage —
    /// resolving within mem.pack's own scanned consistent prefix — replay
    /// into the delta. A missing/torn/mismatched mem.idx falls back to the
    /// pre-p66 index-mem.snap (migration; its whole map becomes the delta —
    /// the rare path) or a cold envelope rescan, and the next merge
    /// re-establishes the table.
    pub fn open(root: &Path) -> Result<MemStore> {
        Self::open_with_mode(root, false)
    }

    /// Open an EXISTING memory half read-only: the lower parent layer of a
    /// forked child's layered store. No directory or file creation, no
    /// truncate/sweep of index-cache tmp files, no index-cache writes and
    /// no writer/append-epoch lock: both `mem.pack` and `meta.log` must
    /// already exist with their pack magic. The index is built by the same
    /// scan as `open`, but reads stop at the open-time consistent prefix,
    /// so a live parent writer may keep appending without conflict. Every
    /// mutating call (`write_record*`, `commit`, `note_mem_anchor`,
    /// `begin_append_epoch`, batch append) fails closed.
    pub fn open_read_only(root: &Path) -> Result<MemStore> {
        Self::open_with_mode(root, true)
    }

    /// Whether this handle was opened by `open_read_only`.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn ensure_writable(&self, op: &str) -> Result<()> {
        if self.read_only {
            return Err(CasError::InvalidInput(format!(
                "mem store '{}' is read-only: {op} refused",
                self.root.display()
            )));
        }
        Ok(())
    }

    fn open_with_mode(root: &Path, read_only: bool) -> Result<MemStore> {
        let open_t0 = std::time::Instant::now();
        let content = std::fs::read(root.join("version"))?;
        // The mem half only consumes the compression axis — the v4 identity
        // is a tree-entry naming rule and mem records carry no tree entries.
        let compress = match version_mode(&content) {
            Some(mode) => mode.compress,
            None => {
                return Err(CasError::InvalidInput(format!(
                    "store root '{}' is not a pack-layout store (version: {})",
                    root.display(),
                    String::from_utf8_lossy(&content[..content.len().min(16)])
                )))
            }
        };
        let (mem, meta, data) = if read_only {
            (
                open_pack_existing(root, MEM_PACK_FILE, MEM_FILE_MAGIC)?,
                open_pack_existing(root, META_LOG_FILE, META_FILE_MAGIC)?,
                None,
            )
        } else {
            let mem = open_pack_append(root, MEM_PACK_FILE, MEM_FILE_MAGIC)?;
            let meta = open_pack_append(root, META_LOG_FILE, META_FILE_MAGIC)?;
            let data = std::fs::OpenOptions::new()
                .read(true)
                .open(root.join(DATA_PACK_FILE))
                .ok();

            // A crash mid-merge leaves the tmp orphaned (the rename never
            // happened, so the previous mem.idx — or none — is intact); sweep
            // the orphans like the image builder's .staging-*/.copy-* restart
            // sweeps (a live sibling's tagged tmp survives — p71). A read-only
            // open touches nothing.
            sweep_idx_tmps(root, IdxKind::Mem);
            (mem, meta, data)
        };

        // Adopt the sorted table as the base, or fall back: the pre-p66
        // snap (kept for migration) supplies the delta wholesale; nothing
        // adopts → the cold rescan builds the delta from envelopes alone.
        let (mut mem_len, mut pos, mut delta, base, idx_meta_end) =
            match load_pack_idx(root, IdxKind::Mem, &mem, &meta) {
                Some(idx) => {
                    let covered = idx.b_len;
                    (idx.a_len, covered, HashMap::new(), idx, covered)
                }
                None => {
                    let (l, e, delta) = match load_mem_snap(root, &mem, &meta) {
                        Some((l, e, map)) => (l, e, map),
                        None => (MAGIC_LEN, MAGIC_LEN, HashMap::new()),
                    };
                    (l, e, delta, PackIdx::empty(), MAGIC_LEN)
                }
            };

        let mut mem_reader = BufferedTail::new(mem.try_clone()?);
        let mut meta_reader = BufferedTail::new(meta.try_clone()?);

        // mem.pack's consistent prefix, from the trusted extent: first
        // invalid record ends it. There is no fsynced-anchor record for
        // mem.pack (Heads anchor data.pack only); IndexMem resolution below
        // is the cross-check.
        let mem_file_len = mem.metadata()?.len();
        while mem_len < mem_file_len {
            match scan_data_record_buffered(&mut mem_reader, mem_len, mem_file_len)? {
                Some(len) => mem_len += len,
                None => break,
            }
        }

        // Harvest IndexMem envelopes from meta.log's consistent prefix past
        // the trusted position, keeping only those resolving within mem_len.
        // A torn meta tail ends the scan (the daemon may be appending
        // concurrently). The harvest is the delta — bounded by the merge
        // lag when a table was adopted, the whole store in the fallback.
        let meta_file_len = meta.metadata()?.len();
        // The watermark a table written by this instance may claim: the
        // position its delta is COMPLETE up to. An envelope naming a
        // record past mem.pack's consistent prefix (a sibling's append in
        // flight) is dropped from the delta, so the watermark stops in
        // front of the first one — a later open must replay it, or the
        // record is unreachable once that append completes. Later
        // resolvable envelopes are still harvested.
        let mut first_unresolved = None;
        while let Some((rec, len)) = parse_meta_envelope_buffered(&mut meta_reader, pos, meta_file_len)? {
            if let MetaRecord::IndexMem {
                hash,
                offset,
                record_len,
            } = rec
            {
                let beyond = match offset.checked_add(record_len) {
                    Some(record_end) => record_end > mem_len,
                    None => true,
                };
                if !beyond {
                    delta.insert(hash, IndexEntry { offset, record_len });
                } else if first_unresolved.is_none() {
                    first_unresolved = Some(pos);
                }
            }
            pos += len;
        }

        let store = MemStore {
            root: root.to_path_buf(),
            mem,
            mem_len,
            meta,
            data,
            index: Arc::new(TieredIndex::new(base, delta)),
            pending: Vec::new(),
            idx_meta_end,
            meta_pos: first_unresolved.unwrap_or(pos),
            compress,
            read_only,
        };
        // p66 measurement hook (the spike A/B scripts): env-gated open-
        // phase timing + tier sizes on stderr, quiet by default.
        if std::env::var_os("AGENTVFS_MEM_OPEN_TIMING").is_some() {
            let (delta_len, base_len) = store.index.tier_sizes();
            eprintln!(
                "memstore open: {:.3} ms (base {base_len} entries, delta {delta_len} entries)",
                open_t0.elapsed().as_secs_f64() * 1e3,
            );
        }
        Ok(store)
    }

    /// p112: note a landed manifest's reachability edge (fs_root, mman) —
    /// the mem-GC's liveness input. Written BEFORE the commit it belongs
    /// to: an anchor without its manifest makes the sweep fail closed.
    pub fn note_mem_anchor(&self, fs_root: &Hash, mman: &Hash) -> Result<()> {
        self.ensure_writable("note_mem_anchor")?;
        append_mem_anchor(&self.root, fs_root, mman)
    }

    pub fn contains(&self, hash: &Hash) -> bool {
        self.index.contains(hash)
    }

    /// The live split's dedup read-side: a shared handle on the two-tier
    /// index. The pool's hasher threads probe it per lookup (delta map,
    /// then the mmap'd base) to classify hit/miss before copying a page; a
    /// slightly stale answer is harmless (the writer thread re-checks on
    /// every append and stays the authority). pub(crate): the hash pool's
    /// live feed is the only caller.
    pub(crate) fn shared_index(&self) -> Arc<TieredIndex> {
        Arc::clone(&self.index)
    }

    /// The current consistent-prefix length of mem.pack (gate accounting).
    pub fn mem_len(&self) -> u64 {
        self.mem_len
    }

    /// Append one record (tag, body) to mem.pack, deduplicated through the
    /// index; its IndexMem envelope is buffered for `commit`. Returns
    /// `object_hash(tag, body)` — the record's identity.
    pub fn write_record(&mut self, tag: &[u8], body: &[u8]) -> Result<Hash> {
        let hash = object_hash(tag, body);
        self.write_record_hashed(tag, body, hash)
    }

    /// `write_record` with the identity hash already computed by the caller
    /// (`hash == object_hash(tag, body)`; debug-asserted). Phase 11's
    /// parallel split moves blake3 to the hasher threads — re-hashing here
    /// would put the whole CPU cost back on the single writer thread.
    /// Identical on-disk effect to `write_record`.
    pub fn write_record_hashed(&mut self, tag: &[u8], body: &[u8], hash: Hash) -> Result<Hash> {
        self.ensure_writable("write_record")?;
        debug_assert_eq!(
            object_hash(tag, body),
            hash,
            "write_record_hashed: caller-supplied hash does not match the body"
        );
        if self.index.contains(&hash) {
            return Ok(hash);
        }
        // Phase 20: same encode point as the FS half — dedup first, then
        // the encoding choice; identity is the plaintext hash either way.
        // P20-F1: the mem policy codec is lz4 (baseline-dump latency pick).
        let record = if self.compress {
            match crate::compress::maybe_encode_with(tag, body, crate::compress::ALGO_LZ4) {
                Some((ctag, cbody)) => encode_data_record(&ctag, &cbody)?,
                None => encode_data_record(tag, body)?,
            }
        } else {
            encode_data_record(tag, body)?
        };
        self.append_record_bytes(hash, &record)
    }

    /// Phase 20 (P20-F1): append a record whose wire bytes were encoded by
    /// the caller — the hash pool's hasher threads compress off the writer
    /// thread. Same dedup + index-envelope discipline as
    /// `write_record_hashed`.
    pub fn write_record_pre_encoded(&mut self, hash: Hash, record: &[u8]) -> Result<Hash> {
        self.ensure_writable("write_record_pre_encoded")?;
        if self.index.contains(&hash) {
            return Ok(hash);
        }
        self.append_record_bytes(hash, record)
    }

    /// Whether this store encodes compressed records (the version-file
    /// property). The hash pool reads it once before spawning hashers.
    pub(crate) fn compressed(&self) -> bool {
        self.compress
    }

    fn append_record_bytes(&mut self, hash: Hash, record: &[u8]) -> Result<Hash> {
        self.ensure_writable("append_record")?;
        let record_len = record.len() as u64;
        let offset = self.mem_len;
        if let Err(e) = self.mem.write_all(record) {
            let _ = self.mem.set_len(offset); // roll back a partial append
            return Err(CasError::Io(e));
        }
        self.mem_len += record_len;
        self.pending
            .push(encode_index_mem_record(&hash, offset, record_len));
        // The shared two-tier index: the delta write lock wraps ONLY the
        // insert — hasher lookups block for nanoseconds, never for the
        // append above.
        self.index.insert(hash, IndexEntry { offset, record_len })?;
        Ok(hash)
    }

    /// Read and validate a record by hash; the tag must match. Same rigor as
    /// the FS read path (framing + tag checked; record checksums were
    /// verified at scan time).
    pub fn read_record(&self, tag: &[u8], hash: &Hash) -> Result<Vec<u8>> {
        let entry = match self.index.get(hash) {
            Some(e) => e,
            None => {
                return Err(CasError::Missing(format!(
                    "mem record missing: {}",
                    hash_to_hex(hash)
                )))
            }
        };
        read_object_from(&self.mem, &entry, tag, hash)
    }

    /// p114: read the page bytes of a chunk record straight into `buf`
    /// (4096 B), skipping the body-Vec alloc + copy the generic path pays
    /// (the serve loop's per-page chain). Plaintext record: one pread at
    /// the page offset (the 8 B length prefix is checked via the length
    /// fields, not re-read — record integrity was established at scan/
    /// adopt time). c-record: ranged-decode into `buf`, skipping the
    /// prefix in plaintext space.
    pub(crate) fn read_page_into(&self, tag: &[u8], hash: &Hash, buf: &mut [u8]) -> Result<()> {
        let entry = match self.index.get(hash) {
            Some(e) => e,
            None => {
                return Err(CasError::Missing(format!(
                    "mem record missing: {}",
                    hash_to_hex(hash)
                )))
            }
        };
        let (payload_len, stored_tag) = read_record_header(&self.mem, &entry)?;
        let body_off = entry.offset + 9 + stored_tag.len() as u64;
        let body_len = payload_len - 1 - stored_tag.len() as u64;
        if stored_tag == tag {
            if body_len != 8 + buf.len() as u64 {
                return Err(CasError::Corrupt(format!(
                    "chunk {}: stored length is not one page",
                    hash_to_hex(hash)
                )));
            }
            self.mem
                .read_exact_at(buf, body_off + 8)
                .map_err(CasError::Io)?;
            return Ok(());
        }
        if crate::compress::plain_tag(&stored_tag) == Some(tag) {
            let mut cbody = vec![0u8; body_len as usize];
            self.mem
                .read_exact_at(&mut cbody, body_off)
                .map_err(CasError::Io)?;
            let plain_len = crate::compress::decode_range(&cbody, 8, buf)?;
            if plain_len != 8 + buf.len() as u64 {
                return Err(CasError::Corrupt(format!(
                    "chunk {}: decoded length is not one page",
                    hash_to_hex(hash)
                )));
            }
            return Ok(());
        }
        Err(CasError::Corrupt(format!(
            "read object {}: invalid type tag",
            hash_to_hex(hash)
        )))
    }

    /// The record's VERBATIM stored bytes (mem.pack `[offset,
    /// offset+record_len)` — framing, tag, and encoding exactly as
    /// appended, a c-record included). Phase 20's artifact-v2 export ships
    /// stored records as-is; the fetch side re-verifies identity. Missing
    /// error matches `read_record`'s; checksums were verified at scan time.
    pub fn read_record_raw(&self, hash: &Hash) -> Result<Vec<u8>> {
        let entry = match self.index.get(hash) {
            Some(e) => e,
            None => {
                return Err(CasError::Missing(format!(
                    "mem record missing: {}",
                    hash_to_hex(hash)
                )))
            }
        };
        let mut buf = vec![0u8; entry.record_len as usize];
        self.mem
            .read_exact_at(&mut buf, entry.offset)
            .map_err(|e| {
                CasError::Corrupt(format!(
                    "read record {}: short record: {e}",
                    hash_to_hex(hash)
                ))
            })?;
        Ok(buf)
    }

    /// Durability: fsync mem.pack, flush buffered IndexMem envelopes
    /// (envelope-at-a-time), fsync data.pack, fsync meta.log. The data.pack
    /// fsync covers the daemon's in-flight FS Index records, so a later
    /// daemon crash cannot truncate the meta prefix short of these IndexMem
    /// envelopes behind an unresolvable FS record. An IndexMem envelope
    /// visible after recovery therefore always names fsynced mem bytes (the
    /// data-before-metadata rule, extended to the second data file).
    /// Also the merge point — on the p66 cadence (pack_idx_merge_due), with
    /// the bounded table-less exception (mem_idx_initial_table_due):
    /// commits that skip the merge leave the on-disk table stale BY DESIGN;
    /// its recorded watermarks bound the next open's re-harvest into the
    /// delta to exactly the envelopes they fsynced.
    pub fn commit(&mut self) -> Result<()> {
        self.ensure_writable("commit")?;
        #[cfg(test)]
        crate::sync_seam::note(crate::sync_seam::SyncKind::MemPack);
        self.mem.sync_data().map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                "failed to fsync mem pack file",
            ))
        })?;
        // The watermark a table written by this commit may claim: the
        // harvest position plus this instance's own envelopes, and only
        // when they landed contiguously behind it. A sibling that appended
        // in between — another MemStore on this root: the merge-commit,
        // runtime-checkpoint and merge-back legs each open their own —
        // leaves envelopes this delta does not cover, so the stamp stays
        // at the harvest position and the next open replays them. The
        // single-writer case is unchanged: pre == meta_pos and
        // post == pre + flushed, so the stamp is the meta.log length
        // exactly as before.
        let covered = self.meta_pos;
        let pre = self.meta.metadata().map(|m| m.len()).ok();
        let mut flushed = 0u64;
        for env in std::mem::take(&mut self.pending) {
            self.meta.write_all(&env).map_err(CasError::Io)?;
            flushed += env.len() as u64;
        }
        if let Some(d) = &self.data {
            #[cfg(test)]
            crate::sync_seam::note(crate::sync_seam::SyncKind::MemData);
            d.sync_data().map_err(|e| {
                CasError::Io(std::io::Error::new(
                    e.kind(),
                    "failed to fsync pack data file",
                ))
            })?;
        }
        #[cfg(test)]
        crate::sync_seam::note(crate::sync_seam::SyncKind::MemMeta);
        self.meta.sync_data().map_err(|e| {
            CasError::Io(std::io::Error::new(
                e.kind(),
                "failed to fsync pack metadata file",
            ))
        })?;
        let stamp = match (pre, self.meta.metadata().map(|m| m.len())) {
            (Some(pre), Ok(post)) if pre == covered && post == pre + flushed => post,
            _ => covered,
        };
        // Best-effort, after the fsyncs, on the cadence: a lost or skipped
        // merge costs one tail rescan at the next open, never correctness.
        // The bounded initial-table exception avoids repeating a full-pack
        // rescan on every open of a table-less medium-sized memory store.
        let index_len = self.index.total_len();
        let (_, base_len) = self.index.tier_sizes();
        if (pack_idx_merge_due(index_len, self.idx_meta_end, stamp)
            || mem_idx_initial_table_due(index_len, self.idx_meta_end, base_len))
            && self
                .index
                .merge(&self.root, IdxKind::Mem, self.mem_len, stamp)
                .unwrap_or(false)
        {
            self.idx_meta_end = stamp;
            // The table now covers everything a stale pre-p66 snap
            // could: remove it (migration complete).
            let _ = std::fs::remove_file(self.root.join(MEM_SNAP_FILE));
            let _ = std::fs::remove_file(self.root.join(format!("{MEM_SNAP_FILE}.tmp")));
        }
        Ok(())
    }

    /// p70: begin a serialized append epoch for the SIBLING-WRITER case (the
    /// fanout serve legs' exit thints — the recorded stale-cursor class;
    /// `memserve.rs`'s one-writer comment). mem.pack's O_APPEND fd lands at
    /// the true file end while `append_record_bytes` names the open-time
    /// cursor, so a sibling's intervening append makes our envelope misname
    /// its record (the mis-mapped entry then either corrupts a read or is
    /// silently dropped at recovery). The split path never calls this — it
    /// keeps the single-writer discipline, and a per-append fstat would tax
    /// every checkpoint. A writer that may share the store MUST wrap its
    /// write+commit in one epoch: the lock (std flock on `mem-append.lock`,
    /// per-fd, released on drop — no stale locks after a crash) serializes
    /// the siblings, and the resync repairs the cursor AND the delta before
    /// the first append, so the offset naming, dedup, and the commit-time
    /// merge coverage (whose b_len then covers only envelopes this process
    /// has harvested) are all sound under interleave.
    pub fn begin_append_epoch(&mut self) -> Result<AppendEpoch> {
        self.ensure_writable("begin_append_epoch")?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false) // a lock file's content is never meaningful
            .open(self.root.join(APPEND_LOCK_FILE))?;
        file.lock().map_err(CasError::Io)?;
        self.resync()?;
        Ok(AppendEpoch { _file: file })
    }

    /// The epoch resync: extend mem.pack's consistent prefix over foreign
    /// records (stopping at a torn tail — the open rule), then harvest their
    /// IndexMem envelopes into the delta past `meta_pos`. Same filtering as
    /// the open harvest: an envelope is kept only when it resolves within
    /// the (just-extended) prefix.
    fn resync(&mut self) -> Result<()> {
        self.ensure_writable("append_epoch_resync")?;
        let mut mem_reader = BufferedTail::new(self.mem.try_clone()?);
        let mut meta_reader = BufferedTail::new(self.meta.try_clone()?);
        let mem_file_len = self.mem.metadata()?.len();
        while self.mem_len < mem_file_len {
            match scan_data_record_buffered(&mut mem_reader, self.mem_len, mem_file_len)? {
                Some(len) => self.mem_len += len,
                None => break,
            }
        }
        let meta_file_len = self.meta.metadata()?.len();
        // Same watermark rule as the open harvest: an envelope this
        // instance cannot resolve yet keeps the watermark in front of it.
        let mut first_unresolved = None;
        while let Some((rec, len)) =
            parse_meta_envelope_buffered(&mut meta_reader, self.meta_pos, meta_file_len)?
        {
            let at = self.meta_pos;
            self.meta_pos += len;
            if let MetaRecord::IndexMem {
                hash,
                offset,
                record_len,
            } = rec
            {
                let beyond = match offset.checked_add(record_len) {
                    Some(record_end) => record_end > self.mem_len,
                    None => true,
                };
                if !beyond {
                    self.index.insert(hash, IndexEntry { offset, record_len })?;
                } else if first_unresolved.is_none() {
                    first_unresolved = Some(at);
                }
            }
        }
        if let Some(at) = first_unresolved {
            self.meta_pos = at;
        }
        Ok(())
    }
}

/// p70: RAII guard for `MemStore::begin_append_epoch` — dropping closes the
/// lock file, releasing the flock (std file lock: per-fd semantics).
pub struct AppendEpoch {
    _file: std::fs::File,
}

// ---------------------------------------------------------------------------
// Phase 9.5: byte-image parsers for the cross-host fetch
// ---------------------------------------------------------------------------

pub(crate) struct MemRecordRef<'a> {
    pub(crate) tag: &'a [u8],
    pub(crate) body: &'a [u8],
    pub(crate) tag_body: &'a [u8],
}

pub(crate) fn parse_mem_record_ref(bytes: &[u8]) -> Result<MemRecordRef<'_>> {
    if bytes.len() < DATA_RECORD_OVERHEAD as usize + 1 {
        return Err(CasError::Corrupt("mem record: short record".into()));
    }
    if bytes[..4] != RECORD_MAGIC[..] {
        return Err(CasError::Corrupt("mem record: invalid record magic".into()));
    }
    let payload_len = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if bytes.len() != DATA_RECORD_OVERHEAD as usize + payload_len {
        return Err(CasError::Corrupt(format!(
            "mem record: length mismatch (image {}, framing {payload_len})",
            bytes.len()
        )));
    }
    let (body_region, cksum) = bytes.split_at(bytes.len() - 8);
    if checksum8(body_region).to_le_bytes() != cksum[..] {
        return Err(CasError::Corrupt("mem record: checksum mismatch".into()));
    }
    let tag_len = bytes[8] as usize;
    if payload_len < 1 + tag_len {
        return Err(CasError::Corrupt("mem record: truncated tag".into()));
    }
    let tag_body = &bytes[9..bytes.len() - 8];
    Ok(MemRecordRef {
        tag: &tag_body[..tag_len],
        body: &tag_body[tag_len..],
        tag_body,
    })
}

/// Phase 9.5: validate one fetched mem.pack record — exact length, record
/// magic, and the blake3 checksum — returning (tag, body). Any mismatch is
/// `Corrupt`: a fetched record is adopted only after this and the
/// caller's content re-hash both pass.
pub fn parse_mem_record(bytes: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let record = parse_mem_record_ref(bytes)?;
    Ok((record.tag.to_vec(), record.body.to_vec()))
}

/// Phase 9.5: re-encode a record in its self-framing wire form (the
/// export artifact carries verbatim records; the framing is
/// deterministic, so this reproduces the stored bytes exactly).
pub fn encode_mem_record(tag: &[u8], body: &[u8]) -> Result<Vec<u8>> {
    encode_data_record(tag, body)
}

// -- p86: the batch append (the defer-land replay's write path) -----------

/// One batch's flush ceilings: ~1 MiB of record bytes or 256 records.
/// (The vectored-write variant priced itself out: 3 iovecs per record
/// made the kernel's writev walk the bottleneck, and an incremental
/// blake3 Hasher over header‖body measured 2.6× slower per record than
/// one-shot over the contiguous record — the gather buffer below is the
/// fast shape: frame into one reused buffer, checksum8 over the hot
/// bytes, one write(2) per batch.)
const MEM_BATCH_MAX_BYTES: usize = 1 << 20;
const MEM_BATCH_MAX_RECS: usize = 256;

impl MemStore {
    /// p86: begin a batch appender over mem.pack — the defer-land replay's
    /// write path. Pushes are bookkeeping only (dedup probe + the record
    /// list); framing rides the flush — magic ‖ le32 payload_len ‖ u8
    /// tag_len ‖ tag ‖ body ‖ le64 checksum8, assembled in one reused
    /// gather buffer and checksum8'd over the hot contiguous bytes (the
    /// incremental blake3 Hasher over header‖body measured 2.6× slower
    /// per record) — byte-identical to encode_data_record's output. The
    /// dedup probe rides each push (the same authority append_record_bytes
    /// applies — the index, plus the batch's own pending set for
    /// intra-batch duplicates), and the index envelopes + delta inserts
    /// follow each batch's write in record order. `finish` flushes the
    /// tail; dropping a non-empty batcher abandons the unflushed records
    /// (the land's error paths fail loudly upstream regardless).
    pub(crate) fn mem_batch_appender(&mut self) -> MemBatchAppender<'_, '_> {
        MemBatchAppender {
            store: self,
            buf: Vec::new(),
            recs: Vec::new(),
            pending: std::collections::HashSet::new(),
            bytes: 0,
        }
    }

    /// p108: the parallel land's probe view — the index state at call time
    /// as a lock-free snapshot (see TieredIndex::land_probe). Callers must
    /// hold the p70 append epoch for the snapshot to stay exact.
    pub(crate) fn land_probe(&self) -> Result<LandProbe> {
        self.index.land_probe()
    }

    /// A capture-side probe. It may lag the writer's newest appends; the
    /// writer re-checks every append, so a false MISS costs work, never
    /// correctness, while the hasher threads avoid the live index locks.
    pub(crate) fn capture_probe(&self) -> Result<LandProbe> {
        self.index.land_probe()
    }

    /// p108: append fully-framed records (magic..checksum8 complete) read
    /// straight from the caller's buffers — the parallel land's write path.
    /// CONTRACT: the caller has already dropped every record present in the
    /// index at land start (the workers' land_probe snapshot — exact under
    /// the append epoch); `seen` is the replay-WIDE dedup set (the caller
    /// threads it across the window calls) dropping duplicates within the
    /// replay (the cross-chunk duplicate case: two workers frame the same
    /// new hash, the first in arena order lands). Records surviving both
    /// filters are appended in the iteration order given.
    /// The batcher's gather-copy into one buffer becomes writev over the
    /// record slices in the same ≤1 MiB / ≤256-record groups; the
    /// per-group sync_file_range kick, the rollback-to-group-start on write
    /// error, and the per-record bookkeeping (offset from the running
    /// cursor, index envelope, delta insert) are all the batcher flush's,
    /// so the landed bytes and the envelope stream are identical by
    /// construction.
    pub(crate) fn mem_append_framed<'a, I>(
        &mut self,
        seen: &mut std::collections::HashSet<Hash>,
        records: I,
    ) -> Result<()>
    where
        I: IntoIterator<Item = (Hash, &'a [u8])>,
    {
        self.ensure_writable("mem_append_framed")?;
        let mut iov: Vec<std::io::IoSlice<'a>> = Vec::new();
        let mut hashes: Vec<Hash> = Vec::new();
        let mut bytes = 0usize;
        for (hash, rec) in records {
            if !seen.insert(hash) {
                continue;
            }
            bytes += rec.len();
            hashes.push(hash);
            iov.push(std::io::IoSlice::new(rec));
            if bytes >= MEM_BATCH_MAX_BYTES || iov.len() >= MEM_BATCH_MAX_RECS {
                self.mem_flush_framed(&mut iov, &mut hashes, &mut bytes)?;
            }
        }
        self.mem_flush_framed(&mut iov, &mut hashes, &mut bytes)
    }

    /// One framed group: writev, writeback kick, then the bookkeeping in
    /// record order (append_record_bytes' exact sequence, vectored).
    fn mem_flush_framed(
        &mut self,
        iov: &mut Vec<std::io::IoSlice<'_>>,
        hashes: &mut Vec<Hash>,
        bytes: &mut usize,
    ) -> Result<()> {
        if iov.is_empty() {
            return Ok(());
        }
        debug_assert_eq!(iov.len(), hashes.len());
        let group_start = self.mem_len;
        if let Err(e) = write_all_vectored(&mut self.mem, iov) {
            let _ = self.mem.set_len(group_start); // roll back a partial append
            return Err(CasError::Io(e));
        }
        // p87's advisory kick, per group as in the batcher's flush.
        let rc = unsafe {
            libc::sync_file_range(
                self.mem.as_raw_fd(),
                group_start as libc::off64_t,
                *bytes as libc::off64_t,
                libc::SYNC_FILE_RANGE_WRITE,
            )
        };
        if rc != 0 {
            log::debug!(
                "memsnap land: sync_file_range kick: {}",
                std::io::Error::last_os_error()
            );
        }
        for (h, s) in hashes.drain(..).zip(iov.drain(..)) {
            let record_len = s.len() as u64;
            let offset = self.mem_len;
            self.mem_len += record_len;
            self.pending
                .push(encode_index_mem_record(&h, offset, record_len));
            self.index.insert(h, IndexEntry { offset, record_len })?;
        }
        *bytes = 0;
        Ok(())
    }
}

/// One pending record in a MemBatchAppender; the tag and body borrow the
/// caller's arena.
enum MemBatchRec<'b> {
    /// A (tag, body) to frame at flush.
    Plain {
        hash: Hash,
        tag: &'b [u8],
        body: &'b [u8],
    },
    /// A fully-framed record (the capture's lz4-encoded spans) — one
    /// piece, nothing to compute.
    PreEncoded { hash: Hash, record: &'b [u8] },
}

pub(crate) struct MemBatchAppender<'s, 'b> {
    store: &'s mut MemStore,
    /// p86: the per-batch gather buffer — the framing pass's output, one
    /// write(2) per batch.
    buf: Vec<u8>,
    recs: Vec<MemBatchRec<'b>>,
    /// Hashes pending in the CURRENT unflushed batch: the per-record
    /// path's probe saw each earlier record's index insert before the next
    /// probe; the batcher's inserts land at flush, so without this set a
    /// duplicate inside one batch would double-append (the defer arena's
    /// intra-capture duplicates are the normal case, not an edge).
    pending: std::collections::HashSet<Hash>,
    bytes: usize,
}

impl<'b> MemBatchAppender<'_, 'b> {
    /// Buffer one plaintext (tag, body) record, dedup-probed. The hash is
    /// the caller's (debug-checked as in write_record_hashed). Framing is
    /// deferred to the flush.
    pub(crate) fn push_record(&mut self, tag: &'b [u8], body: &'b [u8], hash: Hash) -> Result<()> {
        self.store.ensure_writable("mem_batch_append")?;
        debug_assert_eq!(
            object_hash(tag, body),
            hash,
            "mem_batch: caller-supplied hash does not match the body"
        );
        if self.store.index.contains(&hash) || !self.pending.insert(hash) {
            return Ok(());
        }
        if tag.len() > u8::MAX as usize {
            return Err(CasError::InvalidInput(
                "object tag exceeds u8 length".into(),
            ));
        }
        let payload_len = 1 + tag.len() + body.len();
        if payload_len > u32::MAX as usize {
            return Err(CasError::InvalidInput(
                "object too large for a pack record".into(),
            ));
        }
        self.bytes += DATA_RECORD_OVERHEAD as usize + payload_len;
        self.recs.push(MemBatchRec::Plain { hash, tag, body });
        self.maybe_flush()
    }

    /// Buffer one fully-framed record (the capture's pre-encoded spans),
    /// dedup-probed.
    pub(crate) fn push_pre_encoded(&mut self, hash: Hash, record: &'b [u8]) -> Result<()> {
        self.store.ensure_writable("mem_batch_append")?;
        if self.store.index.contains(&hash) || !self.pending.insert(hash) {
            return Ok(());
        }
        self.bytes += record.len();
        self.recs.push(MemBatchRec::PreEncoded { hash, record });
        self.maybe_flush()
    }

    fn maybe_flush(&mut self) -> Result<()> {
        if self.bytes >= MEM_BATCH_MAX_BYTES || self.recs.len() >= MEM_BATCH_MAX_RECS {
            self.flush()?;
        }
        Ok(())
    }

    /// Flush the tail. Idempotent on an empty batch.
    pub(crate) fn finish(mut self) -> Result<()> {
        self.store.ensure_writable("mem_batch_append")?;
        self.flush()
    }

    /// Frame the batch into the gather buffer (one-shot checksum8 over the
    /// hot contiguous record — the incremental Hasher measured 2.6×
    /// slower per record), one write(2), then the per-record bookkeeping
    /// in record order (offset from the running cursor, the index
    /// envelope, the delta insert) — append_record_bytes' exact sequence,
    /// batched. A write error rolls the file back to the batch start (the
    /// per-record path's partial-append rule); nothing is indexed for
    /// unwritten bytes.
    fn flush(&mut self) -> Result<()> {
        self.store.ensure_writable("mem_batch_append")?;
        if self.recs.is_empty() {
            return Ok(());
        }
        let batch_start = self.store.mem_len;
        self.buf.clear();
        self.buf.reserve(self.bytes);
        for rec in &self.recs {
            match rec {
                MemBatchRec::Plain { tag, body, .. } => {
                    // Lengths were checked at push; the shared framer keeps
                    // the batch bytes byte-identical to encode_data_record.
                    frame_data_record_into(tag, body, &mut self.buf)?;
                }
                MemBatchRec::PreEncoded { record, .. } => {
                    self.buf.extend_from_slice(record);
                }
            }
        }
        if let Err(e) = self.store.mem.write_all(&self.buf) {
            let _ = self.store.mem.set_len(batch_start); // roll back a partial append
            return Err(CasError::Io(e));
        }
        // p87: kick writeback on the batch's range as it lands — the
        // land's commit fsync then waits on the tail, not the whole
        // replay's bytes (~2.3 GiB at c2 ≈ 0.5-0.55 s measured in the
        // p86 bench). Advisory only: pacing is a hint, not a durability
        // step — the commit's fsync remains the guarantee (the
        // image_builder pace_writeback convention); a failure is
        // debug-logged, never fatal.
        let rc = unsafe {
            libc::sync_file_range(
                self.store.mem.as_raw_fd(),
                batch_start as libc::off64_t,
                self.buf.len() as libc::off64_t,
                libc::SYNC_FILE_RANGE_WRITE,
            )
        };
        if rc != 0 {
            log::debug!(
                "memsnap land: sync_file_range kick: {}",
                std::io::Error::last_os_error()
            );
        }
        for rec in self.recs.drain(..) {
            let (hash, record_len) = match rec {
                MemBatchRec::Plain { hash, tag, body } => (
                    hash,
                    DATA_RECORD_OVERHEAD + (1 + tag.len() + body.len()) as u64,
                ),
                MemBatchRec::PreEncoded { hash, record } => (hash, record.len() as u64),
            };
            let offset = self.store.mem_len;
            self.store.mem_len += record_len;
            self.store
                .pending
                .push(encode_index_mem_record(&hash, offset, record_len));
            self.store
                .index
                .insert(hash, IndexEntry { offset, record_len })?;
        }
        self.pending.clear();
        self.bytes = 0;
        Ok(())
    }
}

/// Test-only seam: park one `write_object` call between its meta.log append
/// and its index insert, so a test can drive an index merge through that
/// window deterministically instead of waiting for a scheduler to land in it.
/// Compiled out of every non-test build.
#[cfg(test)]
pub(crate) mod seam {
    use std::sync::{Condvar, Mutex};

    struct State {
        /// The one object hash whose write parks; `None` = disarmed.
        armed: Option<crate::hash::Hash>,
        reached: bool,
        released: bool,
    }

    static STATE: Mutex<State> = Mutex::new(State {
        armed: None,
        reached: false,
        released: false,
    });
    static REACHED: Condvar = Condvar::new();
    static RELEASED: Condvar = Condvar::new();

    /// Arm the seam for one specific object: the write that appends `hash`
    /// parks after its append. Scoping by hash keeps the seam from catching
    /// another test's write in the parallel lib suite.
    pub(crate) fn arm_hash(hash: crate::hash::Hash) {
        let mut state = STATE.lock().expect("seam state");
        *state = State {
            armed: Some(hash),
            reached: false,
            released: false,
        };
    }

    /// Block until the armed writer has appended and parked.
    pub(crate) fn wait_reached() {
        let mut state = STATE.lock().expect("seam state");
        while !state.reached {
            state = REACHED.wait(state).expect("seam wait");
        }
    }

    /// Let the parked writer proceed.
    pub(crate) fn release() {
        let mut state = STATE.lock().expect("seam state");
        state.released = true;
        RELEASED.notify_all();
    }

    pub(crate) fn disarm() {
        let mut state = STATE.lock().expect("seam state");
        *state = State {
            armed: None,
            reached: false,
            released: false,
        };
    }

    #[derive(Default)]
    struct SyncGate {
        root: Option<std::path::PathBuf>,
        reached: bool,
        released: bool,
    }

    static SYNC_GATE: Mutex<SyncGate> = Mutex::new(SyncGate {
        root: None,
        reached: false,
        released: false,
    });
    static SYNC_REACHED: Condvar = Condvar::new();
    static SYNC_RELEASED: Condvar = Condvar::new();

    pub(crate) fn arm_sync(root: &std::path::Path) {
        let mut gate = SYNC_GATE.lock().expect("sync gate");
        *gate = SyncGate {
            root: Some(root.to_path_buf()),
            reached: false,
            released: false,
        };
    }

    pub(crate) fn wait_sync(root: &std::path::Path) {
        let mut gate = SYNC_GATE.lock().expect("sync gate");
        while gate.root.as_deref() != Some(root) || !gate.reached {
            gate = SYNC_REACHED.wait(gate).expect("sync gate wait");
        }
    }

    pub(crate) fn release_sync() {
        let mut gate = SYNC_GATE.lock().expect("sync gate");
        gate.released = true;
        SYNC_RELEASED.notify_all();
    }

    pub(crate) fn park_sync(root: &std::path::Path) {
        let mut gate = SYNC_GATE.lock().expect("sync gate");
        if gate.root.as_deref() != Some(root) || gate.reached {
            return;
        }
        gate.reached = true;
        SYNC_REACHED.notify_all();
        while !gate.released {
            gate = SYNC_RELEASED.wait(gate).expect("sync gate wait");
        }
        gate.root = None;
    }

    /// Called by write_object between its append and its index insert.
    pub(crate) fn park_if_armed(hash: &crate::hash::Hash) {
        let mut state = STATE.lock().expect("seam state");
        if state.armed.as_ref() != Some(hash) || state.reached {
            return;
        }
        state.reached = true;
        REACHED.notify_all();
        while !state.released {
            state = RELEASED.wait(state).expect("seam wait");
        }
        state.armed = None;
    }
}

#[cfg(test)]
mod tests {
    //! p66/p68: the .idx table (build/probe/round-trip, binary search vs a
    //! reference map, fanout edges, trailer strictness, merge union, the
    //! two-tier precedence) and the merge cadence. The integration side —
    //! stale-table reopen, tail replay, torn-table recovery, snap
    //! migration — lives in tests/pack_store.rs with the crash1-10 drills.
    use super::*;

    #[test]
    fn ref_only_group_commit_skips_already_synced_data_extent() {
        let tmp = tempfile::tempdir().unwrap();
        let store = crate::object_store::ObjectStore::new_pack(&tmp.path().join("store"));
        store.init_layout().unwrap();
        store.write_ref("main", &Hash([0x11; 32])).unwrap();

        crate::sync_seam::reset();
        store.write_ref("main", &Hash([0x22; 32])).unwrap();
        assert_eq!(crate::sync_seam::count(crate::sync_seam::SyncKind::PackData), 0);
        assert_eq!(crate::sync_seam::count(crate::sync_seam::SyncKind::PackMeta), 1);
    }

    #[test]
    fn pending_snapshot_does_not_wait_for_pack_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("store");
        let store = std::sync::Arc::new(crate::object_store::ObjectStore::new_pack(&root));
        store.init_layout().unwrap();
        let hash = store.write_blob(b"pending").unwrap();
        seam::arm_sync(&root);
        let syncing = {
            let store = std::sync::Arc::clone(&store);
            std::thread::spawn(move || store.fsync_pending(&[hash]))
        };
        seam::wait_sync(&root);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let snapshot = {
            let store = std::sync::Arc::clone(&store);
            std::thread::spawn(move || {
                done_tx.send(store.pending_snapshot()).unwrap();
            })
        };
        let early = done_rx.recv_timeout(std::time::Duration::from_millis(250));
        seam::release_sync();
        syncing.join().expect("sync thread").expect("sync");
        snapshot.join().expect("snapshot thread");
        assert!(
            early
                .expect("pending_snapshot must not share the sync wait")
                .contains(&hash)
        );
        assert!(store.pending_snapshot().is_empty());
    }

    /// p86: the batch append lands byte-identical mem.pack bytes and the
    /// same reads as the per-record write path — across the 256-record
    /// flush boundary and mixing plaintext + pre-encoded records (the
    /// replay's two arms).
    #[test]
    fn mem_batch_append_matches_per_record_writes() {
        let bodies: Vec<Vec<u8>> = (0..600u32)
            .map(|i| {
                let mut b = (i as u64).to_le_bytes().to_vec();
                b.resize(256, (i % 251) as u8);
                b
            })
            .collect();
        let hashes: Vec<Hash> = bodies.iter().map(|b| object_hash(b"tst", b)).collect();
        // The first 40 records ride the pre-encoded arm.
        let pre: Vec<Vec<u8>> = bodies[..40]
            .iter()
            .map(|b| encode_data_record(b"tst", b).unwrap())
            .collect();

        // Store A: the per-record path.
        let tmp_a = tempfile::tempdir().unwrap();
        std::fs::write(tmp_a.path().join("version"), b"2\n").unwrap();
        let mut a = MemStore::open(tmp_a.path()).unwrap();
        for (i, (h, b)) in hashes.iter().zip(&bodies).enumerate() {
            if i < 40 {
                a.write_record_pre_encoded(*h, &pre[i]).unwrap();
            } else {
                a.write_record_hashed(b"tst", b, *h).unwrap();
            }
        }
        drop(a);

        // Store B: the batcher (flushes at 256 records / ~1 MiB).
        let tmp_b = tempfile::tempdir().unwrap();
        std::fs::write(tmp_b.path().join("version"), b"2\n").unwrap();
        let mut b_store = MemStore::open(tmp_b.path()).unwrap();
        {
            let mut batch = b_store.mem_batch_appender();
            for (i, (h, body)) in hashes.iter().zip(&bodies).enumerate() {
                if i < 40 {
                    batch.push_pre_encoded(*h, &pre[i]).unwrap();
                } else {
                    batch.push_record(b"tst", body, *h).unwrap();
                }
            }
            batch.finish().unwrap();
        }

        let bytes_a = std::fs::read(tmp_a.path().join("mem.pack")).unwrap();
        let bytes_b = std::fs::read(tmp_b.path().join("mem.pack")).unwrap();
        assert_eq!(
            bytes_a, bytes_b,
            "batch append must land byte-identical mem.pack bytes"
        );
        for (h, body) in hashes.iter().zip(&bodies).step_by(37) {
            assert_eq!(b_store.read_record(b"tst", h).unwrap(), *body);
        }
    }

    /// A merge that snapshots the delta while a writer sits between its
    /// meta.log append and its index insert drops that entry: the table's
    /// watermark already covers the writer's envelope, so the next open's
    /// tail replay starts past it and the object is unreachable — CAS dedup
    /// misses on it forever after.
    #[test]
    fn merge_must_not_drop_an_entry_appended_before_its_watermark() {
        use crate::object_store::ObjectStore;
        use std::sync::Arc;

        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("store");
        let store = Arc::new(ObjectStore::new_pack(&root));
        store.init_layout().expect("init layout");

        let seed: Vec<Hash> = (0..4u32)
            .map(|i| store.write_blob(format!("seed-{i}").as_bytes()).expect("seed"))
            .collect();
        store
            .compare_and_swap_ref("main", None, &seed[0])
            .expect("create ref");
        // One more object so the delta is non-empty when the merge runs.
        store.write_blob(b"delta-occupant").expect("occupant");

        // The hash write_blob will key for this body (size prefix + content).
        let mut parked_body = (b"parked-body".len() as u64).to_le_bytes().to_vec();
        parked_body.extend_from_slice(b"parked-body");
        let parked_hash = object_hash(b"blob", &parked_body);
        seam::arm_hash(parked_hash);
        // Panic-safe: a failing assertion must never leave the seam armed.
        struct SeamGuard;
        impl Drop for SeamGuard {
            fn drop(&mut self) {
                seam::release();
                seam::disarm();
            }
        }
        let _seam_guard = SeamGuard;
        let writer = {
            let store = Arc::clone(&store);
            std::thread::spawn(move || store.write_blob(b"parked-body").expect("parked write"))
        };
        seam::wait_reached();

        // The merge runs while the writer is parked: its snapshot cannot see
        // the parked entry, yet the watermark it stamps covers it.
        let merger = {
            let store = Arc::clone(&store);
            let anchor = seed[0];
            std::thread::spawn(move || {
                store
                    .compare_and_swap_ref("branch", None, &anchor)
                    .expect("merge-triggering ref")
            })
        };
        // Give the merger a moment to take its snapshot before the writer
        // inserts; with the append lock held across the insert it cannot, and
        // this sleep is then harmless.
        std::thread::sleep(std::time::Duration::from_millis(200));
        seam::release();
        let parked = writer.join().expect("writer thread");
        merger.join().expect("merger thread");
        drop(store);

        let reopened = ObjectStore::new_pack(&root);
        reopened.init_layout().expect("reopen store");
        assert!(
            reopened.read_blob(&parked).is_ok(),
            "an object appended before the merge's watermark must survive it"
        );
    }

    #[test]
    fn pack_idx_merge_due_truth_table() {
        // Small index: every commit merges, lag or no lag.
        assert!(pack_idx_merge_due(0, MAGIC_LEN, MAGIC_LEN));
        assert!(pack_idx_merge_due(
            PACK_IDX_MERGE_SMALL,
            MAGIC_LEN,
            MAGIC_LEN + 1
        ));
        // Big index under the floor crossover: only a full floor lag past
        // the on-disk table's coverage merges.
        let big = PACK_IDX_MERGE_SMALL + 1;
        let lag = pack_idx_merge_lag(big);
        assert_eq!(lag, PACK_IDX_MERGE_LAG_FLOOR);
        assert!(!pack_idx_merge_due(big, MAGIC_LEN, MAGIC_LEN));
        assert!(!pack_idx_merge_due(big, 1_000_000, 1_000_000 + lag - 1));
        assert!(pack_idx_merge_due(big, 1_000_000, 1_000_000 + lag));
        // No table adopted (MAGIC_LEN baseline): a store whose whole log
        // crossed the lag re-establishes the cache at its first commit.
        assert!(!pack_idx_merge_due(big, MAGIC_LEN, MAGIC_LEN + lag - 1));
        assert!(pack_idx_merge_due(big, MAGIC_LEN, MAGIC_LEN + lag));
        // A shrunk log (recover-truncate under a stale baseline) never
        // underflows into a merge.
        assert!(!pack_idx_merge_due(big, 1_000_000, MAGIC_LEN));
        // Past the crossover the lag tracks the table: due only at the
        // proportional bound.
        let huge = 6_000_000; // ~264 MB table — the 29 GB gate store's scale
        let prop = pack_idx_merge_lag(huge);
        assert!(prop > PACK_IDX_MERGE_LAG_FLOOR);
        assert!(!pack_idx_merge_due(huge, 1_000_000, 1_000_000 + prop - 1));
        assert!(pack_idx_merge_due(huge, 1_000_000, 1_000_000 + prop));
    }

    #[test]
    fn pack_idx_merge_lag_sizing() {
        // The floor governs up to the crossover (floor×16/44 ≈ 1.53M
        // entries); past it the proportional term takes over, landing at
        // 16.5 MiB for a 6M-entry table — the p66 fixed constant's
        // 29 GB-store sizing, preserved by construction.
        assert_eq!(pack_idx_merge_lag(0), PACK_IDX_MERGE_LAG_FLOOR);
        let crossover = PACK_IDX_MERGE_LAG_FLOOR * 16 / PACK_IDX_ENTRY_BYTES;
        assert_eq!(
            pack_idx_merge_lag(crossover as usize),
            PACK_IDX_MERGE_LAG_FLOOR
        );
        assert!(pack_idx_merge_lag(crossover as usize + 1) > PACK_IDX_MERGE_LAG_FLOOR);
        assert_eq!(pack_idx_merge_lag(6_000_000), 16_500_000);
    }

    #[test]
    fn mem_idx_initial_table_due_truth_table() {
        assert!(!mem_idx_initial_table_due(PACK_IDX_MERGE_SMALL, MAGIC_LEN, 0));
        assert!(mem_idx_initial_table_due(
            PACK_IDX_MERGE_SMALL + 1,
            MAGIC_LEN,
            0
        ));
        assert!(mem_idx_initial_table_due(
            MEM_IDX_INITIAL_TABLE_MAX,
            MAGIC_LEN,
            0
        ));
        assert!(!mem_idx_initial_table_due(
            MEM_IDX_INITIAL_TABLE_MAX + 1,
            MAGIC_LEN,
            0
        ));
        for index_len in [PACK_IDX_MERGE_SMALL + 1, MEM_IDX_INITIAL_TABLE_MAX] {
            assert!(!mem_idx_initial_table_due(index_len, MAGIC_LEN + 1, 0));
            assert!(!mem_idx_initial_table_due(index_len, 1_000_000, 0));
            assert!(!mem_idx_initial_table_due(index_len, MAGIC_LEN, 17));
        }
    }

    fn write_small_records(store: &mut MemStore, range: std::ops::Range<usize>) -> Vec<Hash> {
        let bodies: Vec<[u8; 8]> = range.map(|i| (i as u64).to_le_bytes()).collect();
        let hashes: Vec<Hash> = bodies
            .iter()
            .map(|body| object_hash(b"chunk", body))
            .collect();
        let mut batch = store.mem_batch_appender();
        for (body, hash) in bodies.iter().zip(&hashes) {
            batch.push_record(b"chunk", body, *hash).unwrap();
        }
        batch.finish().unwrap();
        hashes
    }

    #[test]
    fn mem_commit_builds_initial_idx_once_and_preserves_tabled_lag() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("version"), b"2\n").unwrap();
        let count = PACK_IDX_MERGE_SMALL + 1_024;
        let mut writer = MemStore::open(dir.path()).unwrap();
        let hashes = write_small_records(&mut writer, 0..count);
        writer.commit().unwrap();
        assert_eq!(writer.index.tier_sizes(), (0, count));
        assert!(writer.idx_meta_end > MAGIC_LEN);
        let first_stamp = writer.idx_meta_end;
        let first_table = std::fs::read(dir.path().join(MEM_IDX_FILE)).unwrap();

        let added = write_small_records(&mut writer, count..count + 1)[0];
        writer.commit().unwrap();
        assert_eq!(writer.idx_meta_end, first_stamp);
        assert_eq!(writer.index.tier_sizes(), (1, count));
        assert_eq!(
            std::fs::read(dir.path().join(MEM_IDX_FILE)).unwrap(),
            first_table
        );
        drop(writer);

        let reopened = MemStore::open_read_only(dir.path()).unwrap();
        assert_eq!(reopened.index.tier_sizes(), (1, count));
        assert_eq!(
            reopened.read_record(b"chunk", &hashes[0]).unwrap(),
            0u64.to_le_bytes()
        );
        assert_eq!(
            reopened.read_record(b"chunk", &added).unwrap(),
            (count as u64).to_le_bytes()
        );
    }

    #[test]
    fn mem_commit_recovers_missing_or_torn_initial_idx() {
        for torn in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("version"), b"2\n").unwrap();
            let count = PACK_IDX_MERGE_SMALL + 16;
            let hashes = {
                let mut writer = MemStore::open(dir.path()).unwrap();
                let hashes = write_small_records(&mut writer, 0..count);
                writer.commit().unwrap();
                hashes
            };
            if torn {
                std::fs::write(dir.path().join(MEM_IDX_FILE), b"torn").unwrap();
            } else {
                std::fs::remove_file(dir.path().join(MEM_IDX_FILE)).unwrap();
            }

            let mut writer = MemStore::open(dir.path()).unwrap();
            assert_eq!(writer.index.tier_sizes(), (count, 0));
            assert_eq!(writer.idx_meta_end, MAGIC_LEN);
            let added = write_small_records(&mut writer, count..count + 1)[0];
            writer.commit().unwrap();
            assert_eq!(writer.index.tier_sizes(), (0, count + 1));
            assert!(writer.idx_meta_end > MAGIC_LEN);
            for (hash, body) in [
                (&hashes[0], 0u64.to_le_bytes()),
                (&added, (count as u64).to_le_bytes()),
            ] {
                assert_eq!(writer.read_record(b"chunk", hash).unwrap(), body);
            }
        }
    }

    #[test]
    fn mem_commit_above_initial_cap_still_waits_for_lag() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("version"), b"2\n").unwrap();
        let count = MEM_IDX_INITIAL_TABLE_MAX + 1;
        let mut writer = MemStore::open(dir.path()).unwrap();
        let mut hashes = write_small_records(&mut writer, 0..count);
        writer.commit().unwrap();
        assert!(!dir.path().join(MEM_IDX_FILE).exists());
        assert_eq!(writer.idx_meta_end, MAGIC_LEN);

        // The established lag cadence advances a table-less store's harvest
        // watermark at open (one commit per memsnap invocation).
        let mut writer = MemStore::open(dir.path()).unwrap();
        assert_eq!(writer.index.tier_sizes(), (count, 0));
        let target = MAGIC_LEN + pack_idx_merge_lag(count);
        let meta_len = writer.meta.metadata().unwrap().len();
        let envelope_len = encode_index_mem_record(&hashes[0], 0, 0).len() as u64;
        let additional = (target.saturating_sub(meta_len) / envelope_len + 1) as usize;
        hashes.extend(write_small_records(&mut writer, count..count + additional));
        writer.commit().unwrap();
        assert!(dir.path().join(MEM_IDX_FILE).exists());
        assert_eq!(writer.index.tier_sizes(), (0, hashes.len()));
        assert_eq!(
            writer.read_record(b"chunk", &hashes[0]).unwrap(),
            0u64.to_le_bytes()
        );
        assert_eq!(
            writer
                .read_record(b"chunk", hashes.last().unwrap())
                .unwrap(),
            ((hashes.len() - 1) as u64).to_le_bytes()
        );
    }

    /// p71: the open-time tmp sweep removes crash orphans — the legacy
    /// untagged form and dead writers' tagged forms — but a LIVE writer's
    /// in-flight merge tmp (this process's own pid stands in) survives.
    #[test]
    fn idx_tmp_sweep_keeps_a_live_writers_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join(format!("{MEM_IDX_FILE}.tmp"));
        std::fs::write(&legacy, b"x").unwrap();
        // 2^22: at/past the default pid_max ceiling — never a live pid.
        let dead = dir.path().join(format!("{MEM_IDX_FILE}.tmp.4194304"));
        std::fs::write(&dead, b"x").unwrap();
        let live = dir
            .path()
            .join(format!("{MEM_IDX_FILE}.tmp.{}", std::process::id()));
        std::fs::write(&live, b"x").unwrap();
        // non-numeric and unrelated names are not the sweep's business
        let junk = dir.path().join(format!("{MEM_IDX_FILE}.tmp.bak"));
        std::fs::write(&junk, b"x").unwrap();
        let table = dir.path().join(MEM_IDX_FILE);
        std::fs::write(&table, b"x").unwrap();

        sweep_idx_tmps(dir.path(), IdxKind::Mem);
        assert!(!legacy.exists(), "legacy untagged orphan swept");
        assert!(!dead.exists(), "dead writer's tagged orphan swept");
        assert!(live.exists(), "a live writer's merge tmp must survive");
        assert!(junk.exists());
        assert!(table.exists());

        // and the same holds for the data half's kind (the file-name arm)
        let legacy_d = dir.path().join(format!("{DATA_IDX_FILE}.tmp"));
        std::fs::write(&legacy_d, b"x").unwrap();
        sweep_idx_tmps(dir.path(), IdxKind::Data);
        assert!(!legacy_d.exists());
        assert!(live.exists(), "the other kind's tmps are untouched");
    }

    /// Two table writes in one process must never share a tmp: the loser's
    /// O_TRUNC would empty the winner's in-flight file.
    #[test]
    fn idx_tmp_paths_are_unique_within_a_process() {
        let a = idx_tmp_path(Path::new("/store"), IdxKind::Mem);
        let b = idx_tmp_path(Path::new("/store"), IdxKind::Mem);
        assert_ne!(a, b);
        let name = a.file_name().expect("tmp file name").to_string_lossy();
        assert!(
            name.starts_with(&format!("{MEM_IDX_FILE}.tmp.{}.", std::process::id())),
            "pid-tagged so the sweep can tell a live writer: {name}"
        );
    }

    /// A writer maps the inode it wrote. A sibling that renames its own
    /// table over the name in between must not change what this writer
    /// adopts: the old open-by-name leg adopted the sibling's bytes under
    /// this writer's fanout and count.
    #[test]
    fn a_table_is_mapped_from_the_inode_its_writer_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_pack_idx(
            dir.path(),
            IdxKind::Mem,
            (1, 2, 3, 4),
            10,
            20,
            &PackIdx::empty(),
            &[(test_hash(1), test_entry(1))],
        )
        .expect("first table");
        let _b = write_pack_idx(
            dir.path(),
            IdxKind::Mem,
            (1, 2, 3, 4),
            30,
            40,
            &PackIdx::empty(),
            &[(test_hash(2), test_entry(2))],
        )
        .expect("sibling table");
        let map = IdxMapping::map(&a.file, a.file_len).expect("map own inode");
        let idx = PackIdx {
            map: Some(map),
            a_dev: 1,
            a_ino: 2,
            b_dev: 3,
            b_ino: 4,
            a_len: 10,
            b_len: 20,
            fanout: a.fanout,
            count: a.count,
        };
        assert!(idx.probe(&test_hash(1)).is_some(), "its own entry");
        assert!(
            idx.probe(&test_hash(2)).is_none(),
            "not the sibling's bytes"
        );
    }

    /// Two MemStore instances on ONE root share a pid (the merge-commit,
    /// runtime-checkpoint and merge-back legs each open their own), so the
    /// pid tag alone collided: the loser's O_TRUNC emptied the winner's
    /// in-flight table. The seq-tagged tmps are distinct, a live pid's
    /// survive the sweep, and a dead pid's seq-tagged orphan does not.
    #[test]
    fn idx_tmp_sweep_keeps_seq_tagged_tmps_of_a_live_pid() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let live_a = dir.path().join(format!("{MEM_IDX_FILE}.tmp.{pid}.0"));
        let live_b = dir.path().join(format!("{MEM_IDX_FILE}.tmp.{pid}.1"));
        let dead = dir.path().join(format!("{MEM_IDX_FILE}.tmp.4194304.7"));
        for path in [&live_a, &live_b, &dead] {
            std::fs::write(path, b"x").unwrap();
        }
        sweep_idx_tmps(dir.path(), IdxKind::Mem);
        assert!(live_a.exists() && live_b.exists());
        assert!(!dead.exists());
    }

    /// A second instance that commits after a sibling appended must stamp
    /// its table with the watermark its delta actually covers (its own
    /// harvest), not the meta.log length: the sibling's envelope would sit
    /// behind the stamp, the next open would skip it, and the record would
    /// be unreachable for good.
    #[test]
    fn a_stale_second_instances_commit_keeps_the_siblings_record_reachable() {
        let dir = tempfile::tempdir().unwrap();
        let pack = PackStore::new(dir.path());
        pack.init_layout().unwrap();
        let mut seed = MemStore::open(dir.path()).unwrap();
        let r0 = seed.write_record(b"chunk", b"seed-page").unwrap();
        seed.commit().unwrap();
        drop(seed);
        // The table is a validated cache and a lost one is a documented
        // fallback; here it is also what makes B's delta non-empty.
        std::fs::remove_file(dir.path().join(MEM_IDX_FILE)).unwrap();

        let mut b = MemStore::open(dir.path()).unwrap();
        let mut a = MemStore::open(dir.path()).unwrap();
        let r1 = a.write_record(b"chunk", b"a-page").unwrap();
        a.commit().unwrap();
        drop(a);
        // B has nothing of its own to flush, a non-empty delta and a due
        // cadence, so it writes a table over A's.
        b.commit().unwrap();
        drop(b);

        let reopened = MemStore::open(dir.path()).unwrap();
        assert!(reopened.contains(&r0));
        assert!(
            reopened.contains(&r1),
            "A's record must survive B's stale merge"
        );
        assert_eq!(
            reopened.read_record(b"chunk", &r1).unwrap(),
            b"a-page".to_vec()
        );
    }

    /// The daemon's mem half and a second instance's commit-only leg
    /// (repository's merge-commit path) run concurrently. Each table is
    /// mapped from the inode its writer wrote, so neither adopts the
    /// other's bytes, and the conservative watermark keeps every record
    /// reachable after a reopen.
    #[test]
    fn concurrent_second_instance_commits_never_corrupt_the_table() {
        let dir = tempfile::tempdir().unwrap();
        let pack = PackStore::new(dir.path());
        pack.init_layout().unwrap();
        let mut seed = MemStore::open(dir.path()).unwrap();
        let r0 = seed.write_record(b"chunk", b"seed-page").unwrap();
        seed.commit().unwrap();
        drop(seed);
        std::fs::remove_file(dir.path().join(MEM_IDX_FILE)).unwrap();

        let root = dir.path().to_path_buf();
        let daemon = {
            let root = root.clone();
            std::thread::spawn(move || {
                let mut d = MemStore::open(&root).unwrap();
                let mut written = Vec::new();
                for i in 0..300u32 {
                    let body = format!("daemon-page-{i}").into_bytes();
                    written.push((d.write_record(b"chunk", &body).unwrap(), body));
                    d.commit().unwrap();
                }
                written
            })
        };
        let leg = {
            let root = root.clone();
            std::thread::spawn(move || {
                for _ in 0..60 {
                    let mut m = MemStore::open(&root).unwrap();
                    m.commit().unwrap();
                    assert_eq!(
                        m.read_record(b"chunk", &r0).unwrap(),
                        b"seed-page".to_vec(),
                        "the leg must read through the table it wrote itself"
                    );
                }
            })
        };
        let written = daemon.join().expect("daemon thread");
        leg.join().expect("leg thread");

        let table = dir.path().join(MEM_IDX_FILE);
        if table.exists() {
            let f = std::fs::File::open(&table).unwrap();
            read_pack_idx(&f, IdxKind::Mem).expect("the on-disk table verifies");
        }
        let reopened = MemStore::open(dir.path()).unwrap();
        assert_eq!(
            reopened.read_record(b"chunk", &r0).unwrap(),
            b"seed-page".to_vec()
        );
        for (hash, body) in &written {
            assert_eq!(&reopened.read_record(b"chunk", hash).unwrap(), body);
        }
    }

    /// p71 (§4ba): full compact rebases mem.idx onto the new pack files
    /// through the same write_pack_idx leg — the copied prefix preserves
    /// offsets, so the rebased table's entries equal the pre-compact
    /// table's and a fresh mem open adopts it instead of rescanning.
    #[test]
    fn compact_rebases_mem_idx() {
        let dir = tempfile::tempdir().unwrap();
        let pack = PackStore::new(dir.path());
        pack.init_layout().unwrap();
        // mem content: three records + commit (the small-index cadence
        // merges a mem.idx at the commit).
        let mut mem = MemStore::open(dir.path()).unwrap();
        let h1 = mem.write_record(b"chunk", b"page-1").unwrap();
        let h2 = mem.write_record(b"chunk", b"page-2").unwrap();
        let h3 = mem.write_record(b"mtail", b"tail").unwrap();
        mem.commit().unwrap();
        let idx_path = dir.path().join(MEM_IDX_FILE);
        assert!(idx_path.exists(), "small store: the commit merged mem.idx");
        let hashes = [h1, h2, h3];
        let (pre_entries, pre_a_len) = {
            let f = std::fs::File::open(&idx_path).unwrap();
            let pre = read_pack_idx(&f, IdxKind::Mem).expect("pre-compact table verifies");
            let entries: Vec<IndexEntry> = hashes
                .iter()
                .map(|h| pre.probe(h).expect("pre-compact table names every record"))
                .collect();
            (entries, pre.a_len)
        };
        drop(mem); // compact's quiesce contract

        pack.compact(&BTreeSet::new()).expect("compact");

        let f = std::fs::File::open(&idx_path).expect("compact wrote a rebased mem.idx");
        let post = read_pack_idx(&f, IdxKind::Mem).expect("rebased table verifies");
        let (a_dev, a_ino) = snap_dev_ino_path(dir.path(), MEM_PACK_FILE).unwrap();
        let (b_dev, b_ino) = snap_dev_ino_path(dir.path(), META_LOG_FILE).unwrap();
        assert_eq!(
            (post.a_dev, post.a_ino),
            (a_dev, a_ino),
            "the rebased table names the NEW mem.pack (the pre-fix table's identity dangled)"
        );
        assert_eq!(
            (post.b_dev, post.b_ino),
            (b_dev, b_ino),
            "new meta.log identity"
        );
        assert_eq!(
            post.a_len, pre_a_len,
            "the verbatim-copied prefix keeps its extent"
        );
        assert_eq!(post.count as usize, hashes.len());
        for (h, want) in hashes.iter().zip(pre_entries.iter()) {
            let got = post.probe(h).expect("rebased table names the record");
            assert_eq!(
                (got.offset, got.record_len),
                (want.offset, want.record_len),
                "entry preserved across the rebase"
            );
        }
        // and the store reads the mem objects back through a fresh open
        let mem = MemStore::open(dir.path()).unwrap();
        assert_eq!(mem.read_record(b"chunk", &h1).unwrap(), b"page-1");
        assert_eq!(mem.read_record(b"chunk", &h2).unwrap(), b"page-2");
        assert_eq!(mem.read_record(b"mtail", &h3).unwrap(), b"tail");
    }

    /// The no-mem-pack case: compact stays green and writes NO mem.idx.
    #[test]
    fn compact_without_mem_pack_writes_no_mem_idx() {
        let dir = tempfile::tempdir().unwrap();
        let pack = PackStore::new(dir.path());
        pack.init_layout().unwrap();
        pack.compact(&BTreeSet::new()).expect("compact");
        assert!(
            !dir.path().join(MEM_IDX_FILE).exists(),
            "no mem pack present → no mem.idx written"
        );
        assert!(
            !dir.path().join(MEM_PACK_FILE).exists(),
            "compact never creates mem.pack"
        );
    }

    #[test]
    fn version_mode_p69_compacted_forms_and_unknowns() {
        // 6-9 map to the SAME modes as 2-5 (byte-identical layouts; the
        // values exist so pre-p69 binaries fail closed on a compacted
        // store).
        assert_eq!(version_mode(b"6\n"), version_mode(b"2\n"));
        assert_eq!(version_mode(b"7\n"), version_mode(b"3\n"));
        assert_eq!(version_mode(b"8\n"), version_mode(b"4\n"));
        assert_eq!(version_mode(b"9\n"), version_mode(b"5\n"));
        assert_eq!(
            version_mode(b"6\n"),
            Some(PackMode {
                compress: false,
                identity_v4: false
            })
        );
        assert_eq!(
            version_mode(b"7\n"),
            Some(PackMode {
                compress: true,
                identity_v4: false
            })
        );
        assert_eq!(
            version_mode(b"8\n"),
            Some(PackMode {
                compress: false,
                identity_v4: true
            })
        );
        assert_eq!(
            version_mode(b"9\n"),
            Some(PackMode {
                compress: true,
                identity_v4: true
            })
        );
        // Unknown values still refuse — fail closed.
        for bad in [&b"1\n"[..], b"10\n", b"6", b"", b"6 \n", b"\xff\xff"] {
            assert_eq!(version_mode(bad), None, "{bad:?} must refuse");
            assert_eq!(compacted_version(bad), None, "{bad:?} must refuse");
        }
        // The compacted form: base+4; already-compacted values keep (a
        // re-compaction must not double-bump).
        assert_eq!(compacted_version(b"2\n"), Some(b"6\n"));
        assert_eq!(compacted_version(b"3\n"), Some(b"7\n"));
        assert_eq!(compacted_version(b"4\n"), Some(b"8\n"));
        assert_eq!(compacted_version(b"5\n"), Some(b"9\n"));
        assert_eq!(compacted_version(b"6\n"), Some(b"6\n"));
        assert_eq!(compacted_version(b"7\n"), Some(b"7\n"));
        assert_eq!(compacted_version(b"8\n"), Some(b"8\n"));
        assert_eq!(compacted_version(b"9\n"), Some(b"9\n"));
    }

    /// A deterministic hash stream (xorshift64 over the index, expanded
    /// into the 32 bytes) — no rand dependency, stable across runs.
    fn test_hash(i: u64) -> Hash {
        let mut x = i
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(0xD1B5_4A32_D192_ED03);
        let mut h = [0u8; 32];
        for b in h.chunks_exact_mut(8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            b.copy_from_slice(&x.to_le_bytes());
        }
        Hash(h)
    }

    fn test_entry(i: u64) -> IndexEntry {
        IndexEntry {
            offset: 8 + i * 4096,
            record_len: 4104 + (i % 7),
        }
    }

    /// Serialize a table from `entries` (any order) over an empty base and
    /// re-open it verified + mapped.
    fn build_table(root: &Path, entries: &[(Hash, IndexEntry)]) -> PackIdx {
        let mut sorted = entries.to_vec();
        sorted.sort_unstable_by_key(|(h, _)| *h);
        sorted.dedup_by_key(|(h, _)| *h);
        let image = write_pack_idx(
            root,
            IdxKind::Mem,
            (1, 2, 3, 4),
            1_000_000,
            2_000_000,
            &PackIdx::empty(),
            &sorted,
        )
        .expect("write_pack_idx");
        let f = std::fs::OpenOptions::new()
            .read(true)
            .open(root.join(MEM_IDX_FILE))
            .expect("open mem.idx");
        let idx = read_pack_idx(&f, IdxKind::Mem).expect("read_pack_idx verifies its own write");
        assert_eq!(idx.count as usize, sorted.len());
        assert_eq!(idx.a_len, 1_000_000);
        assert_eq!(idx.b_len, 2_000_000);
        assert_eq!(image.file_len, f.metadata().unwrap().len());
        idx
    }

    #[test]
    fn mem_idx_table_roundtrip_empty_one_and_multi_bucket() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Empty table: builds, verifies, and probes all-miss.
        let idx = build_table(dir.path(), &[]);
        assert_eq!(idx.count, 0);
        assert!(idx.probe(&test_hash(1)).is_none());

        // One entry.
        let one = [(test_hash(42), test_entry(42))];
        let idx = build_table(dir.path(), &one);
        assert_eq!(
            idx.probe(&one[0].0).map(|e| e.offset),
            Some(one[0].1.offset)
        );
        assert!(idx.probe(&test_hash(43)).is_none());

        // Multi-bucket: 1024 entries spread over the fanout space (blake3
        // inputs here are the deterministic test stream — coverage of both
        // edge buckets is asserted explicitly below), all resolvable.
        let entries: Vec<(Hash, IndexEntry)> =
            (0..1024).map(|i| (test_hash(i), test_entry(i))).collect();
        let idx = build_table(dir.path(), &entries);
        assert_eq!(idx.count, 1024);
        for (h, e) in &entries {
            let got = idx.probe(h).expect("every written entry resolves");
            assert_eq!(got.offset, e.offset);
            assert_eq!(got.record_len, e.record_len);
        }
    }

    #[test]
    fn mem_idx_probe_matches_a_reference_map() {
        let dir = tempfile::tempdir().expect("tempdir");
        let entries: Vec<(Hash, IndexEntry)> =
            (0..20_000).map(|i| (test_hash(i), test_entry(i))).collect();
        let reference: HashMap<Hash, IndexEntry> = entries.iter().copied().collect();
        let idx = build_table(dir.path(), &entries);
        // Present hashes: probe must equal the reference map exactly.
        for (h, e) in &reference {
            let got = idx.probe(h).expect("present");
            assert_eq!((got.offset, got.record_len), (e.offset, e.record_len));
        }
        // Absent hashes (a disjoint stream): probe must miss.
        for i in 20_000..30_000u64 {
            assert!(
                idx.probe(&test_hash(i)).is_none(),
                "absent hash {i} probed present"
            );
        }
    }

    #[test]
    fn mem_idx_fanout_bucket_edges() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Every entry in the two edge buckets: 0x00 and 0xff prefixes.
        let mut entries = Vec::new();
        for i in 0..64u64 {
            let mut lo = test_hash(i).0;
            lo[0] = 0x00;
            entries.push((Hash(lo), test_entry(i)));
            let mut hi = test_hash(i + 1000).0;
            hi[0] = 0xff;
            entries.push((Hash(hi), test_entry(i + 1000)));
        }
        entries.sort_unstable_by_key(|(h, _)| *h);
        entries.dedup_by_key(|(h, _)| *h);
        let idx = build_table(dir.path(), &entries);
        assert_eq!(
            idx.fanout[0] as usize,
            entries.iter().filter(|(h, _)| h.0[0] == 0x00).count()
        );
        assert_eq!(idx.fanout[255] as usize, entries.len());
        assert_eq!(
            idx.fanout[254],
            idx.fanout[255] - entries.iter().filter(|(h, _)| h.0[0] == 0xff).count() as u32
        );
        for (h, e) in &entries {
            assert_eq!(idx.probe(h).map(|g| g.offset), Some(e.offset));
        }
        // The untouched middle buckets are empty: their probes must miss.
        let mut mid = test_hash(999_999).0;
        mid[0] = 0x80;
        assert!(idx.probe(&Hash(mid)).is_none());
    }

    #[test]
    fn mem_idx_trailer_rejects_a_flipped_byte_and_torn_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let entries: Vec<(Hash, IndexEntry)> =
            (0..512).map(|i| (test_hash(i), test_entry(i))).collect();
        build_table(dir.path(), &entries);
        let path = dir.path().join(MEM_IDX_FILE);
        let good = std::fs::read(&path).unwrap();

        // A flipped byte anywhere before the trailer fails the verify.
        let mut bad = good.clone();
        bad[PACK_IDX_HASHES_OFF + 100] ^= 0x01;
        std::fs::write(&path, &bad).unwrap();
        let f = std::fs::File::open(&path).unwrap();
        assert!(
            read_pack_idx(&f, IdxKind::Mem).is_none(),
            "flipped byte must fail the trailer"
        );

        // A torn (truncated) table: length mismatch.
        truncate_to(&path, good.len() as u64 - 100);
        let f = std::fs::File::open(&path).unwrap();
        assert!(read_pack_idx(&f, IdxKind::Mem).is_none(), "truncated table");

        // Garbage appended: length mismatch again.
        std::fs::write(&path, &good).unwrap();
        append_to(&path, b"\x00");
        let f = std::fs::File::open(&path).unwrap();
        assert!(
            read_pack_idx(&f, IdxKind::Mem).is_none(),
            "appended garbage"
        );

        // Bad magic.
        let mut bad = good.clone();
        bad[0] = b'X';
        std::fs::write(&path, &bad).unwrap();
        let f = std::fs::File::open(&path).unwrap();
        assert!(read_pack_idx(&f, IdxKind::Mem).is_none(), "bad magic");

        // A non-monotone fanout (crafted, then the trailer re-forged so the
        // structural check — not the trailer — is what rejects it).
        let mut bad = good;
        let f0 = u32::from_le_bytes(
            bad[PACK_IDX_HEADER_LEN..PACK_IDX_HEADER_LEN + 4]
                .try_into()
                .unwrap(),
        );
        bad[PACK_IDX_HEADER_LEN..PACK_IDX_HEADER_LEN + 4].copy_from_slice(&(f0 + 2).to_le_bytes());
        let trailer = blake3::hash(&bad[..bad.len() - PACK_IDX_TRAILER_LEN]);
        let n = bad.len() - PACK_IDX_TRAILER_LEN;
        bad[n..].copy_from_slice(trailer.as_bytes());
        std::fs::write(&path, &bad).unwrap();
        let f = std::fs::File::open(&path).unwrap();
        assert!(
            read_pack_idx(&f, IdxKind::Mem).is_none(),
            "non-monotone fanout"
        );
    }

    fn truncate_to(path: &Path, len: u64) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_len(len).unwrap();
    }

    fn append_to(path: &Path, bytes: &[u8]) {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(bytes).unwrap();
    }

    #[test]
    fn pack_idx_merge_unions_base_and_delta() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Base: entries 0..500.
        let base_entries: Vec<(Hash, IndexEntry)> =
            (0..500).map(|i| (test_hash(i), test_entry(i))).collect();
        let base = build_table(dir.path(), &base_entries);
        // Delta: 400..1000 — 100 hashes overlap the base (with FRESH
        // offsets), 600 are new.
        let delta: Vec<(Hash, IndexEntry)> = (400..1000)
            .map(|i| {
                let mut e = test_entry(i);
                e.offset += 1_000_000_000; // distinct from the base copy
                (test_hash(i), e)
            })
            .collect();
        let mut delta_sorted = delta.clone();
        delta_sorted.sort_unstable_by_key(|(h, _)| *h);
        let image = write_pack_idx(
            dir.path(),
            IdxKind::Mem,
            (1, 2, 3, 4),
            3_000_000,
            4_000_000,
            &base,
            &delta_sorted,
        )
        .expect("merge write");
        drop(base);
        assert_eq!(image.count, 1000, "union: 500 base + 600 new (ties merge)");
        let f = std::fs::OpenOptions::new()
            .read(true)
            .open(dir.path().join(MEM_IDX_FILE))
            .unwrap();
        let merged = read_pack_idx(&f, IdxKind::Mem).expect("merged table verifies");
        assert_eq!(merged.a_len, 3_000_000);
        assert_eq!(merged.b_len, 4_000_000);
        for i in 0..1000u64 {
            let got = merged
                .probe(&test_hash(i))
                .expect("union covers base and delta");
            if (400..1000).contains(&i) {
                assert_eq!(
                    got.offset,
                    test_entry(i).offset + 1_000_000_000,
                    "delta wins ties"
                );
            } else {
                assert_eq!(got.offset, test_entry(i).offset, "base-only entry");
            }
        }
        assert!(merged.probe(&test_hash(1000)).is_none());
    }

    #[test]
    fn tiered_index_two_tier_lookup_and_precedence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_entries: Vec<(Hash, IndexEntry)> =
            (0..100).map(|i| (test_hash(i), test_entry(i))).collect();
        let base = build_table(dir.path(), &base_entries);
        let mut delta = HashMap::new();
        // A hash in both tiers with different offsets: the delta wins
        // (content-identical in practice; the precedence is documented).
        let dup = test_hash(50);
        let mut dup_delta = test_entry(50);
        dup_delta.offset = 9_999_999;
        delta.insert(dup, dup_delta);
        // A delta-only hash.
        let new_h = test_hash(10_000);
        delta.insert(new_h, test_entry(10_000));
        let index = TieredIndex::new(base, delta);
        assert_eq!(
            index.get(&dup).map(|e| e.offset),
            Some(9_999_999),
            "delta wins"
        );
        assert_eq!(
            index.get(&new_h).map(|e| e.offset),
            Some(test_entry(10_000).offset)
        );
        assert_eq!(
            index.get(&test_hash(60)).map(|e| e.offset),
            Some(test_entry(60).offset),
            "base-only entry"
        );
        assert!(index.get(&test_hash(20_000)).is_none());
        assert!(
            index.contains(&dup) && index.contains(&new_h) && !index.contains(&test_hash(20_000))
        );
        assert_eq!(index.total_len(), 102);
        // The writer's insert lands in the delta and is immediately visible.
        let w = test_hash(30_000);
        index.insert(w, test_entry(30_000)).unwrap();
        assert_eq!(
            index.get(&w).map(|e| e.offset),
            Some(test_entry(30_000).offset)
        );
        assert_eq!(index.total_len(), 103);
    }

    #[test]
    fn tiered_index_empty_base_and_empty_delta() {
        let index = TieredIndex::new(PackIdx::empty(), HashMap::new());
        assert!(index.get(&test_hash(1)).is_none());
        assert_eq!(index.total_len(), 0);
        // A merge with an empty delta is a no-op (no table written).
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::File::create(dir.path().join("mem.pack")).unwrap();
        std::fs::File::create(dir.path().join("meta.log")).unwrap();
        assert!(!index
            .merge(dir.path(), IdxKind::Mem, MAGIC_LEN, MAGIC_LEN)
            .unwrap());
        assert!(!dir.path().join(MEM_IDX_FILE).exists());
        // A merge with only a delta writes the first table; lookups then
        // hit the base (delta cleared) and the file verifies.
        index.insert(test_hash(1), test_entry(1)).unwrap();
        index.insert(test_hash(2), test_entry(2)).unwrap();
        assert!(index.merge(dir.path(), IdxKind::Mem, 100, 200).unwrap());
        assert_eq!(index.total_len(), 2);
        assert_eq!(
            index.get(&test_hash(1)).map(|e| e.offset),
            Some(test_entry(1).offset)
        );
        assert_eq!(
            index.get(&test_hash(2)).map(|e| e.offset),
            Some(test_entry(2).offset)
        );
        let f = std::fs::File::open(dir.path().join(MEM_IDX_FILE)).unwrap();
        let idx = read_pack_idx(&f, IdxKind::Mem).expect("the merge's table verifies");
        assert_eq!(idx.count, 2);
        assert_eq!(idx.a_len, 100);
        assert_eq!(idx.b_len, 200);
        // A second merge with new delta entries folds them in (union).
        index.insert(test_hash(3), test_entry(3)).unwrap();
        assert!(index.merge(dir.path(), IdxKind::Mem, 300, 400).unwrap());
        assert_eq!(index.total_len(), 3);
        for i in 1..=3u64 {
            assert_eq!(
                index.get(&test_hash(i)).map(|e| e.offset),
                Some(test_entry(i).offset)
            );
        }
    }

    /// p114: read_page_into lands exactly the page bytes (no length prefix)
    /// on both record encodings — plaintext and the compressed store's
    /// c-record — and rejects a wrong-sized buffer.
    #[test]
    fn read_page_into_plaintext_and_compressed() {
        // plaintext store ("2\n")
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("version"), b"2\n").unwrap();
        let mut mem = MemStore::open(dir.path()).unwrap();
        let page: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let mut body = 4096u64.to_le_bytes().to_vec();
        body.extend_from_slice(&page);
        let h = mem.write_record(b"chunk", &body).unwrap();
        mem.commit().unwrap();
        let mut buf = vec![0u8; 4096];
        mem.read_page_into(b"chunk", &h, &mut buf).unwrap();
        assert_eq!(buf, page, "plaintext page bytes land directly");
        let mut short = vec![0u8; 2048];
        assert!(
            mem.read_page_into(b"chunk", &h, &mut short).is_err(),
            "wrong-sized buffer rejected"
        );
        assert!(matches!(
            mem.read_page_into(b"chunk", &test_hash(999), &mut buf),
            Err(CasError::Missing(_))
        ));

        // compressed store ("3\n"): a compressible page rides a c-record.
        let dir2 = tempfile::tempdir().unwrap();
        std::fs::write(dir2.path().join("version"), b"3\n").unwrap();
        let mut mem2 = MemStore::open(dir2.path()).unwrap();
        let page2 = vec![7u8; 4096];
        let mut body2 = 4096u64.to_le_bytes().to_vec();
        body2.extend_from_slice(&page2);
        let h2 = mem2.write_record(b"chunk", &body2).unwrap();
        mem2.commit().unwrap();
        // (sanity: it really is a c-record on disk)
        let raw = mem2.read_record_raw(&h2).unwrap();
        let tag_len = raw[8] as usize;
        assert!(crate::compress::plain_tag(&raw[9..9 + tag_len]) == Some(b"chunk".as_slice()));
        let mut buf2 = vec![0u8; 4096];
        mem2.read_page_into(b"chunk", &h2, &mut buf2).unwrap();
        assert_eq!(buf2, page2, "c-record page decodes into the buffer");
    }

    /// Every lock event carries a monotonic timestamp, and ring order is
    /// timestamp order: the clock is read inside the ring's own critical
    /// section, so concurrent acquire/release churn from many threads can
    /// never record a later event with an earlier stamp.
    #[test]
    fn writer_lock_event_timestamps_are_monotonic() {
        use crate::object_store::ObjectStore;
        const ROUNDS: usize = 40;
        let handles: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..ROUNDS {
                        let dir = tempfile::tempdir().unwrap();
                        let store = ObjectStore::new_pack(dir.path());
                        store.init_layout().unwrap();
                        drop(store); // close fd -> deregister -> release event
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let events: Vec<String> = WRITER_LOCK_EVENTS
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect();
        assert!(
            events.len() >= 2,
            "expected the churn to record events, got {}",
            events.len()
        );
        let stamps: Vec<u128> = events
            .iter()
            .map(|event| {
                event
                    .split_whitespace()
                    .next()
                    .and_then(|field| field.strip_prefix('+'))
                    .and_then(|field| field.strip_suffix("us"))
                    .and_then(|field| field.parse().ok())
                    .unwrap_or_else(|| panic!("event without a monotonic timestamp: {event}"))
            })
            .collect();
        for pair in stamps.windows(2) {
            assert!(
                pair[0] <= pair[1],
                "event timestamps went backwards ({pair:?}) in {events:?}"
            );
        }
        assert!(
            events.iter().any(|event| event.contains(" acquire ")),
            "no acquire event in {events:?}"
        );
        assert!(
            events.iter().any(|event| event.contains(" release ")),
            "no release event in {events:?}"
        );
    }

    /// A release must never be observable while this handle still holds the
    /// flock: `Drop` closes the fd before it deregisters or records. Holding
    /// the ring's mutex here parks the dropping thread on the release event,
    /// so the deregistration it performs first is the marker that `Drop` is
    /// under way — and at that point the fd must already be gone. With the
    /// event pushed first (the old order) the dropper parks here with the fd
    /// still open.
    #[test]
    fn release_is_recorded_only_after_the_lock_fd_is_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(WRITER_LOCK_FILE);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        file.try_lock().unwrap();
        let lock = WriterLock::new(file, dir.path());
        let id = lock.id;

        let ring = WRITER_LOCK_EVENTS.lock().unwrap();
        let dropper = std::thread::spawn(move || drop(lock));

        // The registry has its own mutex, so Drop can deregister while this
        // thread holds the ring's.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let still_registered = WRITER_LOCK_HANDLES
                .lock()
                .unwrap()
                .iter()
                .any(|(registered, _, _)| *registered == id);
            if !still_registered {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Drop never deregistered handle {id}"
            );
            std::thread::sleep(std::time::Duration::from_micros(50));
        }

        let open: Vec<String> = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter_map(|entry| std::fs::read_link(entry.path()).ok())
            .map(|link| link.display().to_string())
            .filter(|link| *link == path.display().to_string())
            .collect();
        drop(ring);
        dropper.join().unwrap();
        assert!(
            open.is_empty(),
            "handle {id} was deregistered with its lock fd still open: {open:?}"
        );
    }

    /// An out-of-bounds mapping must be an error, not a SIGBUS: mmap accepts
    /// a length past the file's end and the first access past the file's
    /// last page faults (`a_mapping_past_the_file_end_faults_without_the_guard`
    /// pins that on the raw syscall). Both shapes that produced it are
    /// refused here — a table shorter than its recorded length, and the
    /// empty file a colliding writer's O_TRUNC left behind.
    #[test]
    fn idx_mapping_refuses_a_len_past_the_file_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DATA_IDX_FILE);
        let body = vec![0x5a; 4096];
        std::fs::write(&path, &body).unwrap();
        let f = std::fs::File::open(&path).unwrap();

        // One byte past the end is already out of bounds.
        let error = IdxMapping::map(&f, body.len() as u64 + 1)
            .err()
            .expect("a mapping one byte past the file end must be refused");
        assert!(
            matches!(error, CasError::Corrupt(_)),
            "expected a Corrupt error, got {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains(&(body.len() + 1).to_string())
                && message.contains(&body.len().to_string()),
            "the error must name both lengths: {message}"
        );

        // A whole page past the end, then the emptied table an O_TRUNC
        // leaves behind — its recorded length is the empty table's size.
        assert!(IdxMapping::map(&f, body.len() as u64 + 4096).is_err());
        let empty = dir.path().join(MEM_IDX_FILE);
        std::fs::write(&empty, b"").unwrap();
        let f = std::fs::File::open(&empty).unwrap();
        let empty_table_len = (PACK_IDX_HASHES_OFF + PACK_IDX_TRAILER_LEN) as u64;
        assert!(
            IdxMapping::map(&f, empty_table_len).is_err(),
            "an emptied table must be refused, not mapped"
        );
    }

    /// The guard bounds the mapping without over-rejecting: the file's exact
    /// length and a prefix of it both map, and the mapped bytes are the
    /// file's own.
    #[test]
    fn idx_mapping_maps_the_exact_length_and_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DATA_IDX_FILE);
        let body: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &body).unwrap();
        let f = std::fs::File::open(&path).unwrap();

        let exact = IdxMapping::map(&f, body.len() as u64).expect("the exact length maps");
        assert_eq!(exact.bytes(), &body[..]);
        let prefix = IdxMapping::map(&f, body.len() as u64 / 2).expect("a prefix maps");
        assert_eq!(prefix.bytes(), &body[..body.len() / 2]);
    }

    /// Why `IdxMapping::map` refuses an out-of-bounds length, demonstrated
    /// on the raw syscall: a MAP_PRIVATE file mapping that reaches past the
    /// file's last page resolves at mmap time and faults on first access.
    /// The child process takes the fault so the suite never does; the parent
    /// asserts the signal, bounded so a handler that loops fails instead of
    /// hanging. The marker the child writes after mmap separates "the filter
    /// ran nothing" from "the fault did not happen".
    #[test]
    fn a_mapping_past_the_file_end_faults_without_the_guard() {
        const CHILD_MARKER: &str = "AGENTVFS_TEST_IDX_SIGBUS_MARKER";

        if let Some(marker) = std::env::var_os(CHILD_MARKER) {
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("one-page.idx");
            std::fs::write(&path, vec![0x5a; page]).unwrap();
            let f = std::fs::File::open(&path).unwrap();
            let addr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    2 * page,
                    libc::PROT_READ,
                    libc::MAP_PRIVATE,
                    f.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(addr, libc::MAP_FAILED, "mmap itself accepts the length");
            std::fs::write(&marker, b"reached").unwrap();
            // The first byte of the second page: the file covers no part of
            // it, so this load faults. Volatile so nothing elides it.
            let beyond = unsafe { std::ptr::read_volatile((addr as *const u8).add(page)) };
            // Never reached.
            std::process::exit(if beyond == 0x5a { 0 } else { 3 });
        }

        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("a_mapping_past_the_file_end_faults_without_the_guard")
            .arg("--test-threads=1")
            .env(CHILD_MARKER, &marker)
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let status = loop {
            match child.try_wait().unwrap() {
                Some(status) => break status,
                None if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                None => {
                    let _ = child.kill();
                    panic!("the child never finished: an unguarded read past the file end must fault, not loop");
                }
            }
        };
        assert!(
            marker.exists(),
            "the child never reached the fault (did the test filter run it?)"
        );
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(libc::SIGBUS),
            "an unguarded mapping past the file end must fault, got {status:?}"
        );
    }

    fn open_fds_under(root: &std::path::Path) -> Vec<String> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
            return out;
        };
        for entry in entries.flatten() {
            if let Ok(target) = std::fs::read_link(entry.path()) {
                if target.starts_with(&root) {
                    out.push(target.display().to_string());
                }
            }
        }
        out.sort();
        out
    }

    fn dir_snapshot(root: &std::path::Path) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        files
            .into_iter()
            .map(|path| {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                let bytes = std::fs::read(&path).unwrap();
                (name, bytes)
            })
            .collect()
    }

    #[test]
    fn mem_read_only_open_touches_nothing_and_refuses_mutations() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("version"), b"2\n").unwrap();
        let body1 = b"first-mem-record".to_vec();
        let body2 = b"second-mem-record".to_vec();
        let (h1, h2) = {
            let mut writer = MemStore::open(dir.path()).unwrap();
            assert!(!writer.is_read_only());
            let h1 = writer.write_record(b"chunk", &body1).unwrap();
            let h2 = writer.write_record(b"mman", &body2).unwrap();
            writer.commit().unwrap();
            (h1, h2)
        };
        // No mem.idx after dropping the writer (a small commit still writes
        // one; remove it so the read-only open must not recreate it), plus
        // orphan tmp files the writer open would sweep but read-only must not.
        let _ = std::fs::remove_file(dir.path().join(MEM_IDX_FILE));
        let legacy_tmp = dir.path().join(format!("{MEM_IDX_FILE}.tmp"));
        let dead_tmp = dir.path().join(format!("{MEM_IDX_FILE}.tmp.4194304.7"));
        std::fs::write(&legacy_tmp, b"legacy-orphan").unwrap();
        std::fs::write(&dead_tmp, b"dead-orphan").unwrap();
        let before = dir_snapshot(dir.path());

        let ro = MemStore::open_read_only(dir.path()).unwrap();
        assert!(ro.is_read_only());
        assert_eq!(ro.read_record(b"chunk", &h1).unwrap(), body1);
        assert_eq!(ro.read_record(b"mman", &h2).unwrap(), body2);
        assert!(ro.contains(&h1));
        assert_eq!(dir_snapshot(dir.path()), before, "open_read_only/read must touch nothing");

        // Every mutating path fails closed, even for an already-present
        // record (which the writer path would dedup to Ok).
        let pre_encoded = encode_data_record(b"chunk", &body1).unwrap();
        let pre_hash = object_hash(b"chunk", &body1);
        let mut ro = ro;
        assert!(ro.write_record(b"chunk", b"new").is_err());
        assert!(ro.write_record(b"chunk", &body1).is_err());
        assert!(ro
            .write_record_hashed(b"chunk", &body1, pre_hash)
            .is_err());
        assert!(ro.write_record_pre_encoded(pre_hash, &pre_encoded).is_err());
        assert!(ro.commit().is_err());
        assert!(ro.note_mem_anchor(&ZERO_HASH, &h1).is_err());
        assert!(ro.begin_append_epoch().is_err());
        {
            let mut batch = ro.mem_batch_appender();
            assert!(batch.push_record(b"chunk", b"batch", object_hash(b"chunk", b"batch")).is_err());
            assert!(batch.push_pre_encoded(pre_hash, &pre_encoded).is_err());
            assert!(batch.finish().is_err());
        }
        let mut seen = std::collections::HashSet::new();
        assert!(ro
            .mem_append_framed(&mut seen, [(pre_hash, pre_encoded.as_slice())])
            .is_err());
        assert_eq!(
            dir_snapshot(dir.path()),
            before,
            "every refused mutation must leave parent files untouched"
        );
        assert!(!dir.path().join(MEM_IDX_FILE).exists());
        assert!(!dir.path().join(APPEND_LOCK_FILE).exists());
        assert!(!dir.path().join(MEM_ANCHORS_FILE).exists());
        drop(ro);

        // Writer semantics are unchanged and the writer still appends.
        let mut writer = MemStore::open(dir.path()).unwrap();
        assert!(!writer.is_read_only());
        let h3 = writer.write_record(b"chunk", b"third").unwrap();
        writer.commit().unwrap();
        assert!(writer.read_record(b"chunk", &h3).is_ok());
        drop(writer);
        // With a mem.idx cache present, a read-only open adopts/maps it
        // without rewriting or sweeping any cache file.
        let with_idx = dir_snapshot(dir.path());
        {
            let idx_open = MemStore::open_read_only(dir.path()).unwrap();
            assert_eq!(idx_open.read_record(b"chunk", &h3).unwrap(), b"third");
        }
        assert_eq!(
            dir_snapshot(dir.path()),
            with_idx,
            "read-only open must leave an existing index cache untouched"
        );
    }

    #[test]
    fn mem_read_only_open_requires_existing_files_and_leaves_no_fds() {
        let empty = tempfile::tempdir().unwrap();
        assert!(MemStore::open_read_only(empty.path()).is_err());
        assert!(dir_snapshot(empty.path()).is_empty(), "no files created");

        let version_only = tempfile::tempdir().unwrap();
        std::fs::write(version_only.path().join("version"), b"2\n").unwrap();
        assert!(MemStore::open_read_only(version_only.path()).is_err());
        assert_eq!(
            dir_snapshot(version_only.path())
                .into_iter()
                .map(|(n, _)| n)
                .collect::<Vec<_>>(),
            vec!["version".to_string()],
            "missing mem.pack/meta.log must not be created"
        );

        let bad_magic = tempfile::tempdir().unwrap();
        std::fs::write(bad_magic.path().join("version"), b"2\n").unwrap();
        std::fs::write(bad_magic.path().join(MEM_PACK_FILE), b"not-a-pack-file").unwrap();
        let err = match MemStore::open_read_only(bad_magic.path()) {
            Ok(_) => panic!("bad magic must fail"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("bad magic"), "got: {err}");

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("version"), b"2\n").unwrap();
        {
            let mut writer = MemStore::open(dir.path()).unwrap();
            writer.write_record(b"chunk", b"held-open").unwrap();
            writer.commit().unwrap();
        }
        assert!(open_fds_under(dir.path()).is_empty());
        let held = object_hash(b"chunk", b"held-open");
        {
            let ro = MemStore::open_read_only(dir.path()).unwrap();
            assert_eq!(ro.read_record(b"chunk", &held).unwrap(), b"held-open");
            // The read-only open holds only its own store fds; dropping it
            // closes every one (no fd leak).
            assert!(!open_fds_under(dir.path()).is_empty());
        }
        assert!(open_fds_under(dir.path()).is_empty(), "read-only open leaked fds");
    }

    #[test]
    fn mem_read_only_open_reads_frozen_prefix_beside_a_live_writer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("version"), b"2\n").unwrap();
        let mut writer = MemStore::open(dir.path()).unwrap();
        let h1 = writer.write_record(b"chunk", b"old-page").unwrap();
        writer.commit().unwrap();
        let ro = MemStore::open_read_only(dir.path()).unwrap();
        // The live writer keeps appending while the read-only layer stays a
        // frozen open-time snapshot; no lock file is involved.
        let h2 = writer.write_record(b"chunk", b"new-page").unwrap();
        writer.commit().unwrap();
        assert_eq!(ro.read_record(b"chunk", &h1).unwrap(), b"old-page");
        assert!(!ro.contains(&h2), "frozen prefix does not advance");
        assert!(!dir.path().join(APPEND_LOCK_FILE).exists());
        let fresh = MemStore::open_read_only(dir.path()).unwrap();
        assert_eq!(fresh.read_record(b"chunk", &h2).unwrap(), b"new-page");
        assert!(writer.read_record(b"chunk", &h2).is_ok());
    }
}
