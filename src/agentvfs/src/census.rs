//! Phase 16 attribution census — per-op timing + step-marker channel.
//!
//! The §4b fs+mm residual dig (spec:
//! docs/superpowers/specs/2026-08-14-agentvfs-phase16-residual-attribution-design.md)
//! needs a per-step budget: FUSE op count × in-daemon serve time on the fs
//! path, fault count × fill time on the uffd memserve path. This module is
//! the shared core: per-opcode counters, a sampler thread writing JSONL
//! snapshots, and the in-band step-marker log the offline join uses to cut
//! the counter stream into step windows (guest-clock timestamps are useless
//! for this — restored lineages lag the host by minutes, the §4d lesson).
//!
//! Armed by the `AGENTVFS_CENSUS_DIR` env var (presence = on; the value is
//! the output directory). Disarmed = no sampler, no marker interception,
//! one atomic load + branch on the op path. Output file:
//! `<dir>/census-<role>-<pid>.jsonl`, one JSON object per line, fsync-free
//! (a dig artifact, not part of the store's durability contract; ≤250 ms of
//! tail is lost on a hard kill — accepted).
//!
//! Line shapes:
//!   {"type":"hello","role":"fs","pid":N,"wall_ms":W}
//!   {"type":"snap","mono_ms":M,"wall_ms":W,"fs":{"lookup":[n,ns,max],...},
//!    "mm":{"faults":N,"fills":N,"pages":N,"bytes":N,"fill_ns":N,"fill_max_ns":N}}
//!   {"type":"marker","mono_ms":M,"wall_ms":W,"seq":N,"payload":"begin 17"}
//!
//! `mono_ms` is CLOCK_MONOTONIC — system-wide, so the fs stream (nydusd) and
//! the mm stream (memsnap serve) correlate directly. Marker payloads escape
//! JSON minimally and are capped at 256 bytes.
//!
//! Ops the crate serves by default impl (access/ioctl/poll/lseek — ENOSYS)
//! never reach AgentVfs and are invisible here; every op AgentVfs implements
//! is counted.

use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Presence of this env var arms the census; the value is the output dir.
pub const ENV_DIR: &str = "AGENTVFS_CENSUS_DIR";
/// The step-marker channel: a setxattr on the mount root with this name
/// (guest: `os.setxattr("/", "user.agentvfs.census", b"begin 17")`). Armed
/// mode logs the payload as a marker event and replies success without the
/// xattr entering the tree; disarmed falls through to a plain (harmless)
/// xattr set.
pub const MARKER_XATTR: &[u8] = b"user.agentvfs.census";

const SAMPLE_PERIOD: std::time::Duration = std::time::Duration::from_millis(250);
const MAX_PAYLOAD: usize = 256;

/// FUSE ops AgentVfs implements (vfs.rs `impl FileSystem`). Lifecycle
/// methods (init/destroy/map_alignment) and the attr_reply_flags helper are
/// not ops and are not counted.
#[derive(Clone, Copy, Debug)]
#[repr(usize)]
pub enum Op {
    Lookup = 0,
    Forget,
    BatchForget,
    Getattr,
    Setattr,
    Readlink,
    Symlink,
    Mknod,
    Mkdir,
    Unlink,
    Rmdir,
    Rename,
    Link,
    Open,
    Create,
    Read,
    Write,
    Flush,
    Fsync,
    Release,
    Statfs,
    Setxattr,
    Getxattr,
    Listxattr,
    Removexattr,
    Opendir,
    Readdir,
    Readdirplus,
    Fsyncdir,
    Releasedir,
    Setupmapping,
    Removemapping,
    /// p73 B1: the compound read-only open vendor opcode.
    CompoundRo,
}

const OP_NAMES: [&str; 33] = [
    "lookup", "forget", "batch_forget", "getattr", "setattr", "readlink", "symlink", "mknod",
    "mkdir", "unlink", "rmdir", "rename", "link", "open", "create", "read", "write", "flush",
    "fsync", "release", "statfs", "setxattr", "getxattr", "listxattr", "removexattr", "opendir",
    "readdir", "readdirplus", "fsyncdir", "releasedir", "setupmapping", "removemapping",
    "compound_ro",
];

/// Phase 17 stage timers (spec:
/// docs/superpowers/specs/2026-08-15-agentvfs-phase17-fsync-opendir-reducers-design.md):
/// mechanism-named sub-timers nested under the op timers, sharpening the two
/// §4i targets. `store.*` stages time the persist/tier2 mechanics inside
/// `persist_stage`/`tier2_fsync` (every caller covered uniformly — flush,
/// fsync, fsyncdir, O_SYNC write); `opendir.*` stages split the dir_snapshot
/// build and count the Phase 17 cache's hits/misses.
#[derive(Clone, Copy, Debug)]
#[repr(usize)]
pub enum Stage {
    /// `persist_stage` — bytes = staged length persisted (the payload gauge).
    StorePersist = 0,
    /// `tier2_fsync` total (the two pack `sync_data` calls when non-empty).
    StoreTier2,
    /// Gauge: pending-set size observed at `tier2_fsync` entry (count =
    /// observations, bytes = set length; ns unused).
    Tier2PendingObjs,
    /// `dir_snapshot`: merged_children (wt range seek + RAFS walk).
    OpendirMerged,
    /// `dir_snapshot`: per-child probe (read_attrs_opt + child_identity).
    OpendirProbe,
    /// `dir_snapshot`: identity-lock revalidation + get_or_alloc pass.
    OpendirAlloc,
    /// `opendir`: per-entry open_handle pin loop.
    OpendirPin,
    /// Phase 17 opendir cache: count-only hit/miss markers (ns unused).
    OpendirCacheHit,
    OpendirCacheMiss,
    /// Phase 17-A attrs memo: count-only hit/miss markers (ns unused).
    AttrsMemoHit,
    AttrsMemoMiss,
    /// Negative-dentry A/B prep: count-only lookup/getattr ENOENT markers
    /// (ns unused). `enoent_miss` counts the genuine missing-path lookup
    /// exits (folded at the `lookup` main path); `_probe` marks internal or
    /// defensive ENOENTs (rollback pack, dot entries) that negative caching
    /// must not claim.
    LookupEnoentMiss,
    LookupEnoentProbe,
    GetattrEnoentProbe,
    /// p72 lever sizing: opens/flushes split by handle access mode.
    /// NOFLUSH's removable set is flush.ro (a RO handle can never be
    /// dirty, so its flush is a pure round trip). Count-only gauges.
    OpenRo,
    OpenRw,
    FlushRo,
    FlushRw,
    /// p72 A1 engagement proof: NOFLUSH replies actually issued at open.
    OpenNoflush,
    /// p72 A1 debug: flush arrivals on handles whose open DID carry
    /// NOFLUSH (kernel ignored) vs RO handles without the flag.
    FlushRoNoflush,
    /// p73 C: vring adaptive-poll spin iterations / spins that found work.
    /// Count-only gauges recorded from the nydusd serve loop.
    VringPollSpin,
    VringPollHit,
    /// p73 B1: compound-RO declines (per-file ineligibility) — the A/B's
    /// engagement cross-check against CompoundRo serves.
    CompoundRoDecline,
    /// p90 fork-path pricing: payload bytes served to the guest per content
    /// source — read_overlay (the CAS store: the sealed delta) vs
    /// read_base (the RAFS base image). All read arms (plain / fh0 /
    /// compound) funnel through these two fns, so the split is complete;
    /// staged (dirty-open) views bypass by design. Bytes gauges.
    ReadOverlayBytes,
    ReadBaseBytes,
    /// p92: a marked-prefix base file whose chunk layout the DAX map
    /// pipeline cannot express (dedup-fragmented across the blob) — counted
    /// at the mark predicate, which leaves it UNMARKED (plain FUSE path).
    DaxUnmappable,
    /// p118 notify channel: batches pushed by the swap paths (count) and
    /// the records they carried (bytes = record count). Recorded at the
    /// vfs push helper, so they count accepted pushes, not daemon drains.
    NotifyBatches,
    NotifyRecords,
    /// p118: pending-queue overflow coalesces to one INVALIDATE_ALL batch
    /// (daemon-side; count-only).
    NotifyOverflowCoalesced,
    /// p118: LISTEN requests parked by the daemon intercept (count-only).
    NotifyParked,
    /// p120 ATTR_UPDATE coalescer: offered updates ride the count slot
    /// (one per offer, pre-dedup), the flushed records ride the bytes
    /// slot (post-dedup — the deltas are the per-window collapse).
    NotifyAttrUpdates,
    /// p122: the p39 stale-view flush reconstruction fired (prefix match
    /// → resize + suffix re-land). The drained in-place rollback's leak
    /// gauge: a guest whose dirty pages all flushed at the pre-swap sync
    /// has no post-swap stale views — under a completed drain this stays
    /// at 0; a nonzero count means the drain leaked (or was opted out).
    /// Count-only (the ticker-append collapse is deliberately NOT counted:
    /// a legit continuation write shaped by the window, not a leak).
    SwapStaleViewReconstructed,
    /// p123-sig2: reads served from the ONE dirty staged sibling of the
    /// file (the cross-fd read-your-writes divert; zero-or-many dirty
    /// siblings fall through to the committed view and do NOT count).
    /// Count-only. The per-mount test hook is
    /// `AgentVfs::read_sibling_diverts_for_test`.
    ReadSiblingStageDivert,
    /// p124-ack: the swap path's apply-ack wait timed out (250 ms bound) —
    /// on coarse INVALIDATE_ALL batches the guest's shrink_dcache_sb
    /// outlives any reasonable bound on heavy cells, so a firing gauge is
    /// the EXPECTED steady-state marker there (the shrink still running) —
    /// the TTL backstop owns correctness on a timeout. Count-only.
    NotifyApplyAckTimeout,
    /// p124 sizing spike: the setupmapping serve path split into per-leg
    /// timers (base-path maps only — the scratch shortcut is gauge-only).
    /// Rows are [count, total_ns, max_ns, 0]; a leg's share of map serve =
    /// row total over the sum of the leg totals. Leg A = meta_inode +
    /// meta_chunks; the misc remainder prices offline as the op timer
    /// minus the leg sum.
    /// A: metadata walk — `rafs_ext_inode_by_path`.
    DaxMetaInode,
    /// A: metadata walk — `dax_chunks_for_range`.
    DaxMetaChunks,
    /// B: blobcache materialization (`fetch_range_synchronous`).
    DaxFetch,
    /// C: blobcache data-file open (the fd that rides the SHMEM_MAP).
    DaxFdOpen,
    /// D: the vhost-user SHMEM_MAP round trip to the Firecracker fork.
    DaxVuMap,
    /// E: post-map registry insert + writable-scratch bookkeeping.
    DaxReg,
    /// Count-only gauge: setupmappings served by the scratch shortcut
    /// (`dax_map_scratch_range`) — the leg timers do not cover these.
    DaxScratchMap,
    /// p124 T1: the first-touch whole-run blobcache prefetch
    /// (default OFF — the A/B PARK verdict; `AGENTVFS_DAX_RUN_PREFETCH=1`
    /// opts in). Count = files whose first map fired the whole-run fetch
    /// in this daemon lifetime; bytes = the run span. The per-mount twin
    /// is `dax_run_prefetches_for_test`.
    DaxPrefetchRun,
    /// p124 T3: reclaim-churn re-maps — a setupmapping whose (file, range
    /// start) was removed by removemapping earlier in this daemon
    /// lifetime (bounded best-effort memo, 64k clear-on-full). The
    /// guest-side LRU patch's sizing input. Count-only; per-mount twin
    /// `dax_churn_remaps_for_test`.
    DaxRemap,
    /// Rollback phase pricing: the delta rollback (`rollback_with_delta`)
    /// split into per-leg timers, same row shape as the dax.* legs —
    /// [count, total_ns, max_ns, bytes]. Top-level legs tile the verb's
    /// wall (a leg's share = its total over the sum of the SIBLING leg
    /// totals); rb.swap is the exception: it is the swap's TOTAL wall and
    /// the rb.pre_size/rebuild/dax/orphan rows nest INSIDE it — never sum
    /// those with rb.swap (the surgical-rebuild read is
    /// rb.rebuild/rb.swap). One row per phase; the name order below is the
    /// JSONL snap order (stable), not necessarily the execution order.
    /// This leg: the Phase 57 ordering guard — `force_land_locked` lands a
    /// pending block capture under the control hold before the before-map.
    RbForceLand,
    /// The pre-swap effective-tree snapshot: `overlay_map` of the
    /// WorkingTree (`delta_of`'s `before` operand).
    RbBeforeMap,
    /// The post-swap effective-tree snapshot: the twin `overlay_map` after
    /// the rebuild (`delta_of`'s `after` operand).
    RbAfterMap,
    /// The swap itself: `swap_rebuild`'s TOTAL wall — tree publish, ref
    /// advance, handle reset, the works (the precise generation bump is
    /// outside). TOTAL, not a sibling: the rb.pre_size / rb.rebuild /
    /// rb.dax / rb.orphan rows below nest INSIDE this wall and must never
    /// be summed with it; the surgical-rebuild read is rb.rebuild/rb.swap.
    RbSwap,
    /// The in-memory op list: `tree_delta::delta_of` between the two maps
    /// (base-path probes included).
    RbDeltaOf,
    /// The rollback pack side-channel: `assemble_rb_pack`. The pack leg's
    /// bytes slot carries the assembled length (recorded afterwards via
    /// `stage` + `stage_bytes`).
    RbPack,
    /// The p124-ack wait at the rollback site: the applied-ack bound on the
    /// post-swap INVALIDATE_ALL push (same 250 ms bound + TTL backstop as
    /// the swap path's `notify.apply_ack_timeout`).
    RbNotifyAck,
    /// Count-only gauge: rollbacks for which the caller explicitly disabled
    /// pack assembly (`include_rb_pack=false`).
    RbPackSkipped,
    /// Gauge pairing the verb count with its manifest size: count = delta
    /// rollbacks taken, bytes = the delta's op count (what the guest
    /// replays).
    RbOps,
    /// The rb.swap sub-legs (below): measured on the DELTA-ROLLBACK path
    /// only — the plain swap (`swap_tree`: plain rollback, branch_select)
    /// keeps these rows empty. They nest inside the rb.swap wall; never
    /// sum them with it. This leg: the pre-swap live-size snapshot (the
    /// Phase 39 shrink-window probe: `live_ids_matching` + per-node
    /// mode/size attr reads).
    RbPreSize,
    /// The WorkingTree rebuild itself (`rebuild_working_tree_locked` —
    /// the CAS tree → in-memory pass) and nothing around it: the root
    /// replant, handle reset, and `write_ref` price outside this row.
    RbRebuild,
    /// The Phase 21 DAX scratch re-materialization
    /// (`dax_rollback_scratches`).
    RbDax,
    /// The swap-orphan sweep (`drain_swap_orphans` — the
    /// deleted-and-draining transition).
    RbOrphan,
    /// The no-pack live-Merkle diff: `sparse_delta_live` between the
    /// pre-swap `merkle_snapshot` (base map + pending delta — the base CAS
    /// is never read) and the committed target root. Timer; ONLY the fast
    /// arm of the no-pack rollback records it — the legacy full-map arm and
    /// every pack_rb=true verb keep this row empty.
    RbMerkleDiff,
    /// Count-only gauge: no-pack delta rollbacks whose live-Merkle sparse
    /// diff SUCCEEDED — the ops came from the sparse maps, not the two
    /// full `overlay_map` passes. Engagement proof; the per-mount twin is
    /// `AgentVfs::rb_merkle_used_for_test`. pack_rb=true never attempts
    /// and never counts.
    RbMerkleUsed,
    /// Count-only gauge: no-pack delta rollbacks that FELL BACK to the
    /// legacy full-overlay arm — `merkle_snapshot` answered None (base not
    /// authoritative, or rebuilt without a root identity) or the walk
    /// errored (unsupported delta shape included). The verb result is
    /// byte-identical either way; this row prices how often the fast arm
    /// was unavailable. pack_rb=true and knob-opted-out verbs never count.
    RbMerkleFallback,
    /// DAX read-only release-less opens (engaged fh=0 replies) and the
    /// mappable-base candidates that had to take the stock handle path.
    OpenRelless,
    OpenRellessDecline,
}

const STAGE_NAMES: [&str; 61] = [
    "store.persist",
    "store.tier2_fsync",
    "store.tier2_pending_objs",
    "opendir.merged",
    "opendir.probe_attrs",
    "opendir.alloc",
    "opendir.pin",
    "opendir.cache_hit",
    "opendir.cache_miss",
    "attrs.memo_hit",
    "attrs.memo_miss",
    "lookup.enoent_miss",
    "lookup.enoent_probe",
    "getattr.enoent_probe",
    "open.ro",
    "open.rw",
    "flush.ro",
    "flush.rw",
    "open.noflush",
    "flush.ro_noflush",
    "vring.poll_spin",
    "vring.poll_hit",
    "compound_ro.decline",
    "read.overlay_bytes",
    "read.base_bytes",
    "dax.unmappable",
    "notify.batches",
    "notify.records",
    "notify.overflow_coalesced",
    "notify.parked",
    "notify.attr_updates",
    "swap.stale_view_reconstructed",
    "read.sibling_stage_divert",
    "notify.apply_ack_timeout",
    "dax.meta_inode",
    "dax.meta_chunks",
    "dax.fetch",
    "dax.fd_open",
    "dax.vu_map",
    "dax.reg",
    "dax.scratch_map",
    "dax.prefetch_run",
    "dax.remap",
    "rb.force_land",
    "rb.before_map",
    "rb.after_map",
    "rb.swap",
    "rb.delta_of",
    "rb.pack",
    "rb.notify_ack",
    "rb.pack_skipped",
    "rb.ops",
    "rb.pre_size",
    "rb.rebuild",
    "rb.dax",
    "rb.orphan",
    "rb.merkle_diff",
    "rb.merkle_used",
    "rb.merkle_fallback",
    "open.relless",
    "open.relless_decline",
];

#[derive(Default)]
struct OpEntry {
    count: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
    /// Requested bytes (read/write only; 0 elsewhere).
    bytes: AtomicU64,
}

#[derive(Default)]
struct MmEntry {
    faults: AtomicU64,
    fills: AtomicU64,
    pages: AtomicU64,
    bytes: AtomicU64,
    fill_ns: AtomicU64,
    fill_max_ns: AtomicU64,
}

fn wall_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The census state. Created by `create` (unit-testable) or `init` (the
/// process-global, env-armed path).
pub struct Census {
    ops: [OpEntry; 33],
    stages: [OpEntry; 61],
    mm: MmEntry,
    marker_seq: AtomicU64,
    out: Mutex<BufWriter<std::fs::File>>,
    t0: Instant,
}

impl Census {
    /// Create a census writing to `path`, emitting the hello line.
    pub fn create(path: &Path, role: &str) -> std::io::Result<Census> {
        let f = std::fs::File::create(path)?;
        let c = Census {
            // std's Default for arrays stops at 32 elements; Op has 33 and
            // Stage 61 (through the release-less open gauges), so both
            // arrays are constructed element-wise.
            ops: std::array::from_fn(|_| OpEntry::default()),
            stages: std::array::from_fn(|_| OpEntry::default()),
            mm: Default::default(),
            marker_seq: AtomicU64::new(0),
            out: Mutex::new(BufWriter::new(f)),
            t0: Instant::now(),
        };
        c.write_line(&format!(
            "{{\"type\":\"hello\",\"role\":\"{}\",\"pid\":{},\"wall_ms\":{}}}",
            json_escape(role),
            std::process::id(),
            wall_ms()
        ));
        Ok(c)
    }

    fn mono_ms(&self) -> u128 {
        self.t0.elapsed().as_millis()
    }

    /// Step-window correlation for spike events (census_detail chain
    /// records carry it so the offline join can cut them by markers).
    pub(crate) fn event_mono_ms(&self) -> u128 {
        self.mono_ms()
    }

    fn write_line(&self, line: &str) {
        let mut out = self.out.lock().unwrap();
        let _ = out.write_all(line.as_bytes());
        let _ = out.write_all(b"\n");
        // Per-line flush: the daemon dies by SIGTERM and there is no drop
        // path to rely on.
        let _ = out.flush();
    }

    /// Spike-event writer (census_detail chain records): same per-line
    /// flush discipline as markers — spike artifacts, never the store.
    pub(crate) fn write_event(&self, line: &str) {
        self.write_line(line);
    }

    fn record(&self, op: Op, ns: u64, bytes: u64) {
        let e = &self.ops[op as usize];
        e.count.fetch_add(1, Ordering::Relaxed);
        e.total_ns.fetch_add(ns, Ordering::Relaxed);
        e.max_ns.fetch_max(ns, Ordering::Relaxed);
        if bytes > 0 {
            e.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    fn record_stage(&self, stage: Stage, ns: u64, bytes: u64) {
        let e = &self.stages[stage as usize];
        e.count.fetch_add(1, Ordering::Relaxed);
        e.total_ns.fetch_add(ns, Ordering::Relaxed);
        e.max_ns.fetch_max(ns, Ordering::Relaxed);
        if bytes > 0 {
            e.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    /// Bytes-slot-only add (no count, no clock): the p120 attr-update
    /// row's flushed-records side — the offered side rides count via the
    /// normal gauge path, so count/bytes read as the pre/post-dedup pair.
    fn record_stage_bytes(&self, stage: Stage, bytes: u64) {
        if bytes > 0 {
            self.stages[stage as usize]
                .bytes
                .fetch_add(bytes, Ordering::Relaxed);
        }
    }

    fn mm_fault(&self) {
        self.mm.faults.fetch_add(1, Ordering::Relaxed);
    }

    fn mm_fill(&self, ns: u64, pages: u64, bytes: u64) {
        self.mm.fills.fetch_add(1, Ordering::Relaxed);
        self.mm.pages.fetch_add(pages, Ordering::Relaxed);
        self.mm.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.mm.fill_ns.fetch_add(ns, Ordering::Relaxed);
        self.mm.fill_max_ns.fetch_max(ns, Ordering::Relaxed);
    }

    fn log_marker(&self, payload: &[u8]) {
        let seq = self.marker_seq.fetch_add(1, Ordering::Relaxed);
        let text = String::from_utf8_lossy(payload);
        let text = &text[..text.len().min(MAX_PAYLOAD)];
        self.write_line(&format!(
            "{{\"type\":\"marker\",\"mono_ms\":{},\"wall_ms\":{},\"seq\":{},\"payload\":\"{}\"}}",
            self.mono_ms(),
            wall_ms(),
            seq,
            json_escape(text)
        ));
    }

    fn snapshot_line(&self) -> String {
        let mut fs = String::new();
        for (i, name) in OP_NAMES.iter().enumerate() {
            let e = &self.ops[i];
            let count = e.count.load(Ordering::Relaxed);
            if count == 0 {
                continue;
            }
            if !fs.is_empty() {
                fs.push(',');
            }
            fs.push_str(&format!(
                "\"{}\":[{},{},{},{}]",
                name,
                count,
                e.total_ns.load(Ordering::Relaxed),
                e.max_ns.load(Ordering::Relaxed),
                e.bytes.load(Ordering::Relaxed)
            ));
        }
        let mm = format!(
            "{{\"faults\":{},\"fills\":{},\"pages\":{},\"bytes\":{},\"fill_ns\":{},\"fill_max_ns\":{}}}",
            self.mm.faults.load(Ordering::Relaxed),
            self.mm.fills.load(Ordering::Relaxed),
            self.mm.pages.load(Ordering::Relaxed),
            self.mm.bytes.load(Ordering::Relaxed),
            self.mm.fill_ns.load(Ordering::Relaxed),
            self.mm.fill_max_ns.load(Ordering::Relaxed)
        );
        let mut stages = String::new();
        for (i, name) in STAGE_NAMES.iter().enumerate() {
            let e = &self.stages[i];
            let count = e.count.load(Ordering::Relaxed);
            if count == 0 {
                continue;
            }
            if !stages.is_empty() {
                stages.push(',');
            }
            stages.push_str(&format!(
                "\"{}\":[{},{},{},{}]",
                name,
                count,
                e.total_ns.load(Ordering::Relaxed),
                e.max_ns.load(Ordering::Relaxed),
                e.bytes.load(Ordering::Relaxed)
            ));
        }
        let detail = crate::census_detail::snap_fields()
            .map(|f| format!(",\"detail\":{{{f}}}"))
            .unwrap_or_default();
        format!(
            "{{\"type\":\"snap\",\"mono_ms\":{},\"wall_ms\":{},\"fs\":{{{}}},\"mm\":{},\"stages\":{{{}}}{}}}",
            self.mono_ms(),
            wall_ms(),
            fs,
            mm,
            stages,
            detail
        )
    }

    /// Spawn the sampler thread (detached; dies with the process).
    pub fn spawn_sampler(&'static self) {
        std::thread::spawn(move || loop {
            std::thread::sleep(SAMPLE_PERIOD);
            self.write_line(&self.snapshot_line());
        });
    }
}

static CENSUS: OnceLock<Option<Census>> = OnceLock::new();
static SAMPLED: OnceLock<()> = OnceLock::new();

/// Arm the process-global census from `AGENTVFS_CENSUS_DIR` (idempotent;
/// the first call's `role` names the output file). Called from
/// `AgentVfs::new` ("fs") and the memsnap serve entry points ("mm").
pub fn init(role: &str) {
    let armed = CENSUS
        .get_or_init(|| {
            let dir = std::env::var_os(ENV_DIR)?;
            let path = Path::new(&dir).join(format!("census-{role}-{}.jsonl", std::process::id()));
            match Census::create(&path, role) {
                Ok(c) => Some(c),
                Err(e) => {
                    eprintln!("agentvfs census: create {}: {e} (census off)", path.display());
                    None
                }
            }
        })
        .is_some();
    if armed {
        SAMPLED.get_or_init(|| {
            if let Some(c) = get() {
                c.spawn_sampler();
            }
        });
    }
}

/// The armed census, or None (disarmed fast path everywhere below).
pub fn get() -> Option<&'static Census> {
    CENSUS.get().and_then(|c| c.as_ref())
}

/// Op-scope timer: `let _op_t = census::time(Op::Lookup);` records
/// count+latency on drop. Disarmed = one load + branch, no clock read.
pub struct OpTimer(Option<(&'static Census, Op, u64, Instant)>);

pub fn time(op: Op) -> OpTimer {
    OpTimer(get().map(|c| (c, op, 0, Instant::now())))
}

/// Read/write variant that also records the requested byte count (the
/// /testbed small-file question is count × size as much as count).
pub fn time_sized(op: Op, bytes: u64) -> OpTimer {
    OpTimer(get().map(|c| (c, op, bytes, Instant::now())))
}

impl Drop for OpTimer {
    fn drop(&mut self) {
        if let Some((c, op, bytes, t0)) = self.0.take() {
            c.record(op, t0.elapsed().as_nanos() as u64, bytes);
        }
    }
}

/// Stage-scope timer (Phase 17): `let _st = census::stage(Stage::StoreTier2);`
/// records count+latency on drop. Disarmed = one load + branch, no clock read.
pub struct StageTimer(Option<(&'static Census, Stage, u64, Instant)>);

pub fn stage(stage: Stage) -> StageTimer {
    StageTimer(get().map(|c| (c, stage, 0, Instant::now())))
}

/// Stage variant that also records a payload size (persist staged length).
pub fn stage_sized(stage: Stage, bytes: u64) -> StageTimer {
    StageTimer(get().map(|c| (c, stage, bytes, Instant::now())))
}

/// Gauge record without a clock read (pending-set size, cache hit/miss):
/// count = observations, bytes = value.
pub fn stage_gauge(stage: Stage, value: u64) {
    if let Some(c) = get() {
        c.record_stage(stage, 0, value);
    }
}

/// Bytes-slot-only gauge add (no count): pairs with `stage_gauge` when
/// one row carries an event count AND a post-filter quantity — the p120
/// `notify.attr_updates` row (count = offers, bytes = flushed records).
pub fn stage_bytes(stage: Stage, value: u64) {
    if let Some(c) = get() {
        c.record_stage_bytes(stage, value);
    }
}

impl Drop for StageTimer {
    fn drop(&mut self) {
        if let Some((c, stage, bytes, t0)) = self.0.take() {
            c.record_stage(stage, t0.elapsed().as_nanos() as u64, bytes);
        }
    }
}

/// Step-marker channel (called from AgentVfs::setxattr on the root inode).
/// Returns true when the census is armed AND the name is the marker xattr —
/// the payload is logged and the caller replies success without touching
/// the tree. Disarmed or wrong name: false, the caller runs the plain
/// setxattr path.
pub fn marker(name: &[u8], value: &[u8]) -> bool {
    match get() {
        Some(c) if name == MARKER_XATTR => {
            c.log_marker(value);
            true
        }
        _ => false,
    }
}

/// uffd fill timer (memserve path): `let t = census::mm_timer();` around a
/// fill, then `t.done(pages, bytes)`.
pub struct FillTimer(Option<(&'static Census, Instant)>);

pub fn mm_timer() -> FillTimer {
    FillTimer(get().map(|c| (c, Instant::now())))
}

impl FillTimer {
    pub fn done(self, pages: u64, bytes: u64) {
        if let Some((c, t0)) = self.0 {
            c.mm_fill(t0.elapsed().as_nanos() as u64, pages, bytes);
        }
    }
}

/// One uffd page-fault event (regardless of fill outcome).
pub fn mm_fault() {
    if let Some(c) = get() {
        c.mm_fault();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disarmed_get_is_none() {
        // No test sets AGENTVFS_CENSUS_DIR, so the global never arms — the
        // disarmed fast path is the only one the timer constructors take.
        assert!(get().is_none());
    }

    #[test]
    fn record_and_snapshot() {
        let dir = std::env::temp_dir().join(format!("census-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t1.jsonl");
        let c = Census::create(&path, "fs").unwrap();
        c.record(Op::Lookup, 100, 0);
        c.record(Op::Lookup, 200, 0);
        c.record(Op::Read, 50, 4096);
        let line = c.snapshot_line();
        assert!(line.contains("\"lookup\":[2,300,200,0]"), "{line}");
        assert!(line.contains("\"read\":[1,50,50,4096]"), "{line}");
        assert!(!line.contains("write"), "{line}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn marker_line_round_trip() {
        let dir = std::env::temp_dir().join(format!("census-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t2.jsonl");
        let c = Census::create(&path, "fs").unwrap();
        c.log_marker(b"begin 17");
        c.log_marker(b"end 17");
        drop(c); // flush via per-line flush already; close the file
        let text = std::fs::read_to_string(&path).unwrap();
        let markers: Vec<&str> = text.lines().filter(|l| l.contains("\"marker\"")).collect();
        assert_eq!(markers.len(), 2, "{text}");
        assert!(markers[0].contains("\"seq\":0") && markers[0].contains("begin 17"));
        assert!(markers[1].contains("\"seq\":1") && markers[1].contains("end 17"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn swap_stale_view_reconstructed_stage_serializes() {
        // p122: the drained in-place rollback's leak gauge rides the census
        // stages map under its own name (the spike greps the snap lines).
        let dir = std::env::temp_dir().join(format!("census-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t4.jsonl");
        let c = Census::create(&path, "fs").unwrap();
        c.record_stage(Stage::SwapStaleViewReconstructed, 0, 2);
        let line = c.snapshot_line();
        assert!(
            line.contains("\"swap.stale_view_reconstructed\":[1,0,0,2]"),
            "{line}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn mm_counters_in_snapshot() {
        let dir = std::env::temp_dir().join(format!("census-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t3.jsonl");
        let c = Census::create(&path, "mm").unwrap();
        c.mm_fault();
        c.mm_fault();
        c.mm_fill(1000, 512, 512 * 4096);
        let line = c.snapshot_line();
        assert!(
            line.contains("\"faults\":2") && line.contains("\"fills\":1")
                && line.contains("\"pages\":512") && line.contains("\"bytes\":2097152")
                && line.contains("\"fill_ns\":1000"),
            "{line}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn marker_xattr_name_is_user_namespaced() {
        // The guest driver sets user.agentvfs.census; daemon xattr names
        // arrive with the user. prefix (reserved names are stored without
        // it only because the daemon sets them internally).
        assert!(MARKER_XATTR.starts_with(b"user."));
    }

    #[test]
    fn stage_counters_in_snapshot() {
        let dir = std::env::temp_dir().join(format!("census-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t4.jsonl");
        let c = Census::create(&path, "fs").unwrap();
        c.record_stage(Stage::StoreTier2, 5000, 0);
        c.record_stage(Stage::StoreTier2, 3000, 0);
        c.record_stage(Stage::StorePersist, 900, 4096);
        c.record_stage(Stage::Tier2PendingObjs, 0, 17);
        c.record_stage(Stage::OpendirCacheHit, 0, 0);
        c.record_stage(Stage::LookupEnoentMiss, 0, 0);
        c.record_stage(Stage::LookupEnoentProbe, 0, 0);
        c.record_stage(Stage::GetattrEnoentProbe, 0, 0);
        // p118 notify-channel gauges: batches/records count at the push
        // site (records ride the bytes slot), overflow + parked at the
        // daemon channel.
        c.record_stage(Stage::NotifyBatches, 0, 0);
        c.record_stage(Stage::NotifyRecords, 0, 5);
        c.record_stage(Stage::NotifyOverflowCoalesced, 0, 0);
        c.record_stage(Stage::NotifyParked, 0, 0);
        // p120 attr-update coalescer: offers ride count, flushed records
        // ride bytes.
        c.record_stage(Stage::NotifyAttrUpdates, 0, 0);
        c.record_stage_bytes(Stage::NotifyAttrUpdates, 3);
        // p124 dax leg rows: the setupmapping serve split (leg A = meta
        // pair, B–E fetch/fd_open/vu_map/reg) + the scratch-shortcut
        // count-only gauge.
        c.record_stage(Stage::DaxMetaInode, 100, 0);
        c.record_stage(Stage::DaxMetaChunks, 200, 0);
        c.record_stage(Stage::DaxFetch, 50000, 0);
        c.record_stage(Stage::DaxFdOpen, 30, 0);
        c.record_stage(Stage::DaxVuMap, 7000, 0);
        c.record_stage(Stage::DaxReg, 5, 0);
        c.record_stage(Stage::DaxScratchMap, 0, 0);
        c.record_stage(Stage::DaxPrefetchRun, 0, 0x300000);
        c.record_stage(Stage::DaxRemap, 0, 0);
        let line = c.snapshot_line();
        assert!(line.contains("\"store.tier2_fsync\":[2,8000,5000,0]"), "{line}");
        assert!(line.contains("\"store.persist\":[1,900,900,4096]"), "{line}");
        assert!(line.contains("\"store.tier2_pending_objs\":[1,0,0,17]"), "{line}");
        assert!(line.contains("\"opendir.cache_hit\":[1,0,0,0]"), "{line}");
        assert!(line.contains("\"lookup.enoent_miss\":[1,0,0,0]"), "{line}");
        assert!(line.contains("\"lookup.enoent_probe\":[1,0,0,0]"), "{line}");
        assert!(line.contains("\"getattr.enoent_probe\":[1,0,0,0]"), "{line}");
        assert!(line.contains("\"notify.batches\":[1,0,0,0]"), "{line}");
        assert!(line.contains("\"notify.records\":[1,0,0,5]"), "{line}");
        assert!(line.contains("\"notify.overflow_coalesced\":[1,0,0,0]"), "{line}");
        assert!(line.contains("\"notify.parked\":[1,0,0,0]"), "{line}");
        assert!(line.contains("\"notify.attr_updates\":[1,0,0,3]"), "{line}");
        assert!(line.contains("\"dax.meta_inode\":[1,100,100,0]"), "{line}");
        assert!(line.contains("\"dax.meta_chunks\":[1,200,200,0]"), "{line}");
        assert!(line.contains("\"dax.fetch\":[1,50000,50000,0]"), "{line}");
        assert!(line.contains("\"dax.fd_open\":[1,30,30,0]"), "{line}");
        assert!(line.contains("\"dax.vu_map\":[1,7000,7000,0]"), "{line}");
        assert!(line.contains("\"dax.reg\":[1,5,5,0]"), "{line}");
        assert!(line.contains("\"dax.scratch_map\":[1,0,0,0]"), "{line}");
        assert!(line.contains("\"dax.prefetch_run\":[1,0,0,3145728]"), "{line}");
        assert!(line.contains("\"dax.remap\":[1,0,0,0]"), "{line}");
        assert!(!line.contains("opendir.merged"), "{line}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rb_stage_names_align_with_variants() {
        // The capacity pattern: the enum cast and the name table are both
        // sized by hand (std's array Default stops at 32), so pin the rb
        // block — variant order == name order == JSONL snap order. The
        // first nine are the verb legs; the last four are the rb.swap
        // sub-legs and the last three the no-pack live-Merkle rows
        // (append-only — the older indices never move).
        assert_eq!(STAGE_NAMES.len(), 61);
        let rb = [
            (Stage::RbForceLand, "rb.force_land"),
            (Stage::RbBeforeMap, "rb.before_map"),
            (Stage::RbAfterMap, "rb.after_map"),
            (Stage::RbSwap, "rb.swap"),
            (Stage::RbDeltaOf, "rb.delta_of"),
            (Stage::RbPack, "rb.pack"),
            (Stage::RbNotifyAck, "rb.notify_ack"),
            (Stage::RbPackSkipped, "rb.pack_skipped"),
            (Stage::RbOps, "rb.ops"),
            (Stage::RbPreSize, "rb.pre_size"),
            (Stage::RbRebuild, "rb.rebuild"),
            (Stage::RbDax, "rb.dax"),
            (Stage::RbOrphan, "rb.orphan"),
            (Stage::RbMerkleDiff, "rb.merkle_diff"),
            (Stage::RbMerkleUsed, "rb.merkle_used"),
            (Stage::RbMerkleFallback, "rb.merkle_fallback"),
        ];
        for (stage, name) in rb {
            assert_eq!(STAGE_NAMES[stage as usize], name);
        }
        // The appended rows must sit exactly past the old 56-wide table —
        // the offline join reads the rb ladder positionally.
        assert_eq!(Stage::RbOrphan as usize, 55);
        assert_eq!(Stage::RbMerkleDiff as usize, 56);
        assert_eq!(Stage::RbMerkleUsed as usize, 57);
        assert_eq!(Stage::RbMerkleFallback as usize, 58);
    }

    #[test]
    fn rb_stages_serialize_in_stable_order() {
        // The rollback phase rows: the nine verb-leg rows plus the four
        // rb.swap sub-legs serialize under their own names, in STAGE_NAMES
        // order (the offline join reads the rb ladder positionally). ROW
        // SEMANTICS: rb.swap is the swap's TOTAL wall; rb.pre_size /
        // rb.rebuild / rb.dax / rb.orphan nest INSIDE it — the offline
        // analysis must NOT sum them with rb.swap, it reads the
        // surgical-rebuild share as rb.rebuild/rb.swap. The pack row's
        // bytes slot carries the assembled pack length; rb.ops pairs the
        // verb count with the delta's op count.
        let dir = std::env::temp_dir().join(format!("census-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t5.jsonl");
        let c = Census::create(&path, "fs").unwrap();
        c.record_stage(Stage::RbForceLand, 100, 0);
        c.record_stage(Stage::RbBeforeMap, 200, 0);
        c.record_stage(Stage::RbAfterMap, 300, 0);
        c.record_stage(Stage::RbSwap, 7000, 0);
        c.record_stage(Stage::RbDeltaOf, 400, 0);
        c.record_stage(Stage::RbPack, 500, 8192);
        c.record_stage(Stage::RbNotifyAck, 600, 0);
        c.record_stage(Stage::RbPackSkipped, 0, 0);
        c.record_stage(Stage::RbOps, 0, 17);
        // The rb.swap sub-legs (nested — 90+4500+800+50 < the 7000 wall,
        // the shape the offline sums must respect).
        c.record_stage(Stage::RbPreSize, 90, 0);
        c.record_stage(Stage::RbRebuild, 4500, 0);
        c.record_stage(Stage::RbDax, 800, 0);
        c.record_stage(Stage::RbOrphan, 50, 0);
        // The no-pack live-Merkle rows: the walk's timer + the used /
        // fallback count-only gauges.
        c.record_stage(Stage::RbMerkleDiff, 700, 0);
        c.record_stage(Stage::RbMerkleUsed, 0, 0);
        c.record_stage(Stage::RbMerkleFallback, 0, 0);
        let line = c.snapshot_line();
        assert!(line.contains("\"rb.force_land\":[1,100,100,0]"), "{line}");
        assert!(line.contains("\"rb.before_map\":[1,200,200,0]"), "{line}");
        assert!(line.contains("\"rb.after_map\":[1,300,300,0]"), "{line}");
        assert!(line.contains("\"rb.swap\":[1,7000,7000,0]"), "{line}");
        assert!(line.contains("\"rb.delta_of\":[1,400,400,0]"), "{line}");
        assert!(line.contains("\"rb.pack\":[1,500,500,8192]"), "{line}");
        assert!(line.contains("\"rb.notify_ack\":[1,600,600,0]"), "{line}");
        assert!(line.contains("\"rb.pack_skipped\":[1,0,0,0]"), "{line}");
        assert!(line.contains("\"rb.ops\":[1,0,0,17]"), "{line}");
        assert!(line.contains("\"rb.pre_size\":[1,90,90,0]"), "{line}");
        assert!(line.contains("\"rb.rebuild\":[1,4500,4500,0]"), "{line}");
        assert!(line.contains("\"rb.dax\":[1,800,800,0]"), "{line}");
        assert!(line.contains("\"rb.orphan\":[1,50,50,0]"), "{line}");
        assert!(line.contains("\"rb.merkle_diff\":[1,700,700,0]"), "{line}");
        assert!(line.contains("\"rb.merkle_used\":[1,0,0,0]"), "{line}");
        assert!(line.contains("\"rb.merkle_fallback\":[1,0,0,0]"), "{line}");
        // Stable order: the rb.* keys appear in STAGE_NAMES order inside
        // the snap line (the `":` suffix keeps "rb.pack" from matching
        // inside "rb.pack_skipped").
        let mut last = 0;
        for name in [
            "rb.force_land",
            "rb.before_map",
            "rb.after_map",
            "rb.swap",
            "rb.delta_of",
            "rb.pack",
            "rb.notify_ack",
            "rb.pack_skipped",
            "rb.ops",
            "rb.pre_size",
            "rb.rebuild",
            "rb.dax",
            "rb.orphan",
            "rb.merkle_diff",
            "rb.merkle_used",
            "rb.merkle_fallback",
        ] {
            let at = line.find(&format!("\"{name}\":")).unwrap();
            assert!(at > last, "{line}");
            last = at;
        }
        let _ = std::fs::remove_file(&path);
    }
}
