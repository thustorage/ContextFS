//! `AgentVfs`: a `fuse_backend_rs::api::filesystem::FileSystem` over
//! `RafsSuper` + `BlobDevice` + `ObjectStore` (pack) + `WorkingTree`.
//! Phase 3 of the AgentVFS design
//! (docs/superpowers/specs/2026-07-29-agentvfs-phase3-filesystem-design.md).
//!
//! Resolution order for every path: WorkingTree delta (tombstone -> ENOENT,
//! live entry -> overlay node) -> WorkingTree base map -> RafsSuper (base
//! node). All mutation goes through the WorkingTree; the RAFS base is
//! immutable.
//!
//! v2-format carriers for filesystem state the tree body has no room for —
//! kept in the attrs side-table as reserved xattr keys, hidden from the
//! guest's xattr verbs:
//!   - `agentvfs.mtime`       — overlay mtime (sec i64 LE || nsec u32 LE).
//!     Format v2 entries carry no time fields; every mutation stamps it.
//!   - `agentvfs.base_prefix` — dir-rename anchor: the renamed dir's
//!     pre-rename RAFS path. Resolution under the dir falls back to
//!     `RafsSuper` at `base_prefix + rest` before ENOENT, which keeps a
//!     base-populated directory's unshadowed children reachable after a
//!     rename (the spec's base-prefix rule) and survives inode eviction.
//!   - `agentvfs.opaque`      — set by mkdir over a base-visible path: the
//!     new dir must NOT merge the image's children.
//!   - `agentvfs.virtual`     — chain-completeness marker on synthesized
//!     ancestor dirs (`ensure_ancestors`): the tree serializer only links
//!     directory tree objects for paths present as WorkingTree entries, so
//!     a sparse delta under a base directory (copy-up of
//!     /usr/local/bin/probe, a whiteout at /etc/issue) would otherwise be
//!     written but unreachable from the root — silently lost at commit.
//!     Attribute and xattr reads on a virtual dir fall through to the RAFS
//!     base while the path exists there (live values — exactly the
//!     pre-commit behavior, when the path had no WorkingTree entry); the
//!     first metadata write against one materializes it like a base copy-up.
//!     An empty virtual dir left behind by a later unlink/rmdir lingers
//!     until the next commit (harmless by design).
//!
//! Documented v1 narrowings (per spec): copy-up is whole-file; concurrent
//! writers to one file are last-flush-wins; image hardlink identity ends at
//! copy-up (fresh lookups of an alias afterwards see base content); atime
//! and ctime report the overlay mtime; overlay directories report nlink 2.
//!
//! Lock order (never inverted): Control -> InodeTable -> WorkingTree ->
//! ObjectStore. The Control mutex (Phase 5) serializes commit/rollback/
//! branch operations — and the Phase 6 save_state/restore_state capture —
//! against each other, not against filesystem mutation;
//! the three filesystem locks are in practice held only sequentially, never
//! nested, except store reads under the WorkingTree lock during a locked
//! rebuild (the correct direction). The handle-table mutex nests inside
//! nothing and takes nothing that would invert the order either. The
//! rollback-pack mutex is a leaf (taken alone, or after control only).
//!
//! Rollback pack (the block arm's batched in-place rollback channel):
//! `rollback_with_delta` assembles the ordered op list (deletes included —
//! Phase 34's v2 op section) plus every content-carrying delta op's bytes
//! (CAS blob or RAFS base, read HOST-locally) plus its restore metadata
//! into ONE in-memory pack and serves it SYNTHETICALLY at the reserved
//! root-level name `RB_PACK_NAME` — small intercepts in lookup/getattr/
//! open/read/release/forget serve the side buffer under the reserved
//! inode/handle ids, bypassing the inode table and handle map entirely.
//! The pack is NEVER inserted into the WorkingTree (or anything the
//! commit/serialize path can see) — a transient pack must never pollute
//! the committed CAS tree. The guest reads it as one streamed read and
//! writes all files locally, collapsing the per-file control-plane
//! fetches AND the serial manifest (the v1 RBCHUNK channel) into one big
//! read. Wire format: see `RB_PACK_NAME`. The assembly is opt-out per verb
//! call (`rollback_with_delta_opts`, `pack_rb=false`) — a caller with no
//! pack consumer skips it; the skip still withdraws a stale pack. The
//! no-pack arm also carries the live-Merkle fast path
//! (`AGENTVFS_ROLLBACK_MERKLE`, default ON): the delta ops come from one
//! `merkle_snapshot` + `sparse_delta_live` walk instead of the two full
//! `overlay_map` passes, falling back to that legacy arm on any
//! unsupported shape.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use log::warn;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuse_backend_rs::abi::fuse_abi::{
    stat64, statvfs64, Attr, CompoundRoOut, CreateIn, FsOptions, OpenOptions, SetattrValid,
    FUSE_ATTR_DAX,
};
use fuse_backend_rs::abi::virtio_fs::{RemovemappingOne, SetupmappingFlags};
use fuse_backend_rs::api::filesystem::{
    Context, DirEntry, Entry, FileSystem, GetxattrReply, ListxattrReply, ZeroCopyReader,
    ZeroCopyWriter,
};
use nydus_api::ConfigV2;
use nydus_rafs::metadata::{RafsInode, RafsInodeExt, RafsInodeWalkAction, RafsSuper};
use nydus_storage::device::{BlobChunkInfo, BlobDevice, BlobPrefetchRequest};
use nydus_utils::{round_down, round_up};
use serde::{Deserialize, Serialize};

use crate::attrs::{attrs_shared, read_attrs_block, read_inode_id, write_attrs_block, AttrsBlock, XATTR_SHARED};
use crate::commit::COMMIT_TAG;
use crate::error::CasError;
use crate::hash::{hash_to_hex, hex_to_hash_strict, Hash, ZERO_HASH};
use crate::inode_table::{Backing, DirCacheDelta, DirSnapEntry, InodeTable, Node, NodeKey};
use crate::object_store::{ObjectStore, CHUNK_SIZE};
use crate::tree_serialize::{
    rebuild_working_tree, rebuild_working_tree_locked, rebuild_working_tree_locked_checked,
    serialize_working_tree_v2,
};
use crate::working_tree::{
    link_count, update_link_group, Entry as WtEntry, EntryKind, StorePageSource, WorkingTree,
};

// ---------------------------------------------------------------------------
// Mount configuration
// ---------------------------------------------------------------------------

fn default_branch() -> String {
    "main".to_string()
}

fn default_timeout_secs() -> f64 {
    1.0
}

/// Phase 39 stale-write shrink window: slack added on top of the guest's
/// revalidation envelope (`max(entry_timeout, attr_timeout)`) when arming
/// the post-swap gapped-write collapse (see `AgentVfs::shrink_window`).
/// Matches the p39 negative-dentry visibility envelope's +250 ms.
const SHRINK_WINDOW_SLACK: Duration = Duration::from_millis(250);

/// The `"agentvfs"` side key of the mount config JSON (same document as
/// nydus `ConfigV2`, which ignores this key). Both timeouts default to
/// 1.0 s and are set explicitly on every `Entry` reply — never inherited.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentVfsMountConfig {
    /// Path of the pack store directory (required).
    pub store: String,
    /// Phase 6 sandbox fork: path of the PARENT pack store, opened
    /// READ-ONLY and never written (no create, no append, no
    /// recovery-truncate), used as this store's lower read layer — reads
    /// fall through to it on a miss, writes append only to `store`, and the
    /// dedup check skips re-appending content the parent already holds.
    /// Refs stay strictly local to `store`. Absent = today's single-level
    /// behavior. Caveat: never `compact()` the parent while children live.
    #[serde(default)]
    pub parent_store: Option<String>,
    /// Phase 3 nested fork: nearest-first read-only parent pack store chain
    /// (`[direct_parent, grandparent, ...]`). When present it is the full
    /// lower read chain — every layer opened READ-ONLY and never written —
    /// so a grandchild resolves objects held in the grandparent (and deeper)
    /// layers. `parent_store`, when also present, names the direct parent
    /// and must equal the first entry here; a mismatch fails the mount.
    /// Absent/empty = the legacy single `parent_store` (or no parent) path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parent_stores: Vec<String>,
    /// Branch ref to mount (default "main"). A missing ref mounts an empty
    /// tree over the RAFS base (first boot).
    #[serde(default = "default_branch")]
    pub branch: String,
    /// Kernel entry-cache timeout in seconds (default 1.0). p120: on a
    /// LIVE notify channel every reply carries `max(this, 30)` — the
    /// config is the dark-channel value and the never-lowered floor.
    #[serde(default = "default_timeout_secs")]
    pub entry_timeout_secs: f64,
    /// Kernel attr-cache timeout in seconds (default 1.0). p120: on a
    /// LIVE notify channel every reply carries `max(this, 30)` — the
    /// config is the dark-channel value and the never-lowered floor.
    #[serde(default = "default_timeout_secs")]
    pub attr_timeout_secs: f64,
    /// Auto-checkpoint interval in seconds (default 0 = off). A tuning knob,
    /// not part of the durability contract (Phase 4): when >0, a background
    /// thread commits every N seconds until `destroy()`/drop.
    #[serde(default)]
    pub checkpoint_interval_secs: u64,
    /// Enable virtio-fs DAX for read-only mappings of RAFS base files.
    /// Default false: the non-DAX path is byte-identical to previous builds.
    #[serde(default)]
    pub dax: bool,
    /// Restrict the per-inode DAX mark to base files under these path
    /// prefixes (mount-root absolute, e.g. ["/opt/miniconda3", "/usr"]).
    /// Empty = mark every base regular file (gate default). Base files
    /// outside the mark set stay mutable: the guest never caches S_DAX for
    /// them, so the base→overlay copy-up flip is safe there. The copy_up
    /// mutation guard fires only for marked files.
    #[serde(default)]
    pub dax_prefixes: Vec<String>,
    /// Exclusions inside `dax_prefixes` trees (deny wins): directories the
    /// runtime itself mutates, e.g. ["/opt/miniconda3/conda-meta"] — conda
    /// appends to its history db on env operations, and an EACCES there is
    /// fatal to the install flow rather than a loud no-op.
    #[serde(default)]
    pub dax_exclude_prefixes: Vec<String>,
    /// Phase 22: Firecracker API socket path for the fork's
    /// `GET /vm/dax-window-dirty` verb (KVM dirty logging on the DAX window
    /// memslot). When set and reachable, commit-time scratch ingestion is
    /// exact — window-write dirt is attributed per node from the fetched
    /// bitmap, and scratches the bitmap clears are skipped. Absent or
    /// failing = Phase 21 conservative whole-file ingestion.
    #[serde(default)]
    pub fc_api_sock: Option<String>,
    /// Phase 25 block-hybrid serving option (spec:
    /// docs/superpowers/specs/2026-08-17-agentvfs-phase24-block-hybrid-design.md).
    /// Default OFF: absent = the fs arm, bit-for-bit. Present = the guest's
    /// root is overlayfs over block drives; this daemon's CAS layer is the
    /// control plane and the checkpoint verb harvests the paused VM's upper
    /// image into CAS before committing. Mutually exclusive with `dax`
    /// (rejected at mount) and with `checkpoint_interval_secs` (the upper
    /// must be VM-paused at harvest — only the adapter's verb flow pauses).
    #[serde(default)]
    pub block: Option<BlockConfig>,
}

/// Phase 25 block-hybrid config (the `agentvfs.block` key).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlockConfig {
    /// Directory of derived block artifacts: `base-<roothash>.img` images,
    /// `uppers/upper-<roothash>.img` per-checkpoint upper copies, and the
    /// adapter-owned live symlinks (`upper.img`, `base.ext4`).
    pub images_dir: String,
    /// Size in MiB for freshly minted upper images (the ensure-image verb's
    /// `fresh_upper`). The daemon never resizes a live upper.
    pub upper_mb: u64,
    /// p59c: opt-in relocation of the checkpoint harvest's staging copy
    /// (`.copy-*`) and scratch dir (`.harvest-work`) onto another
    /// filesystem — typically tmpfs `/dev/shm` — so the capture copy and
    /// the debugfs parse legs stop competing with the CAS store and the
    /// async builder's GiB-scale staging on the saturated images_dir
    /// device (measured 10–15× leg inflation under host writeback
    /// pressure, p59c). When set, the daemon uses a per-run
    /// `<capture_dir>/agentvfs-<pid>/` mirroring the `uppers/` +
    /// `.harvest-work` layout (pid-namespaced: a SHARED capture_dir must
    /// never have one daemon's restart sweep touching another's staging),
    /// and `finish_checkpoint`'s rename falls back to an on-device sparse
    /// copy-back on EXDEV so the state triple's upper leg still lands on
    /// images_dir, durable, before the land reports completion. CAPTURED's
    /// copy then carries the capture filesystem's lifetime (tmpfs:
    /// survives daemon restart — the restart sweep still applies; dies on
    /// host reboot — the same class as the paused VM whose upper it
    /// snapshots). Default absent = today's on-device layout,
    /// byte-identical — the harness adapter has sent it by DEFAULT since
    /// the p62 armed-bundle flip (§4ar); the daemon default stays off,
    /// and the p62 capacity guard (image_builder prepare_capture_root)
    /// falls back to the on-device layout, loudly, when the capture fs
    /// is unusable or holds < 2x the upper.
    #[serde(default)]
    pub capture_dir: Option<String>,
    /// p60a: opt-in writeback pacing for the per-commit async image
    /// builder — the gate's dominant dirty-page generator (2.6–3.2 GiB
    /// staging materialize + mke2fs -d per build). Its GiB-scale standing
    /// Dirty makes the verbs' fsync-class calls stall behind the writeback
    /// queue (measured law, p59c: build overlap ≥1.2 s or io.some ≥50 ⇒
    /// 5–15× tail inflation). When set, the builder issues
    /// `sync_file_range(WRITE)` per staged file and on the finished image
    /// (front-load writeback — never the blocking WAIT halves, never
    /// DONTNEED before mke2fs -d re-reads staging) and fadvise(DONTNEED)s
    /// the staging pages once mke2fs has consumed them. Purely a pacing
    /// hint: no fsync semantics change anywhere. Default off = today's
    /// exact behavior.
    #[serde(default)]
    pub build_pacer: bool,
    /// p60b: opt-in debounce (quiesce window, milliseconds) for the async
    /// image builder's speculative kicks — frequency reduction, not a
    /// contract change. Every commit (checkpoint land AND rollback tail
    /// land) kicks the builder; under a verb burst the worker runs at
    /// ~100% duty building roots the next kick supersedes anyway (the
    /// latest-wins slot drops the pending one — the work between kick and
    /// drop is pure storm; measured dig rhythm: a checkpoint verb and its
    /// following rollback land ~2 s apart, each kicking). When set, the
    /// worker holds the slot until the last kick's age reaches this
    /// window — a kick landing during the hold replaces the root AND
    /// resets the quiet clock — so only the last root of a burst builds,
    /// ~the window after the burst goes quiet. Correctness is untouched:
    /// builds are speculative, the slot's drop-on-overwrite semantics are
    /// unchanged, and the synchronous ensure-image path NEVER debounces
    /// (a consumer that names the root still gets an immediate build —
    /// the pre-builder status quo ante; the priced side effect is that
    /// fork-readiness inside a window pays that synchronous build).
    /// Default 0 = off = today's immediate-kick behavior, byte-identical.
    #[serde(default)]
    pub build_debounce_ms: u64,
    /// p61: opt-in lazy build — suppress the per-commit async image-builder
    /// kick entirely (the ONE kick site: `finish_checkpoint`, reached from
    /// every commit/land tail). The builds are speculative — only a
    /// fork/restore naming the root consumes their output, and the
    /// synchronous ensure-image path (`build_one`) is the standing
    /// correctness floor, untouched by this knob: a consumer naming the
    /// root pays the synchronous build (6.3–10.1 s measured) explicitly,
    /// CAS stays the sole source of truth, and gc_images/keep semantics
    /// are unchanged. Rationale: the builder's per-commit 2.6–3.2 GiB
    /// staging materialize + mke2fs is the gate's writeback storm (the
    /// p59/p60 arc), and pacing (§4an) and debounce (§4ao) both MEASURED
    /// OUT — a deployment that never forks gets a quiet images_dir instead.
    /// The builder worker stays alive and idle (a future kick path still
    /// works; drop semantics unchanged), and `build_debounce_ms` is moot
    /// under this knob (no kicks ⇒ nothing to hold). Each suppressed kick
    /// debug-logs. Default false = today's eager per-commit kick,
    /// byte-identical.
    #[serde(default)]
    pub lazy_build: bool,
}

/// Full-document wrapper: the mount config JSON carries `"agentvfs"` next to
/// the `ConfigV2` keys. Run B's factory parses the same string twice:
/// `serde_json::from_str::<ConfigV2>` and
/// `serde_json::from_str::<AgentVfsConfigDoc>`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentVfsConfigDoc {
    /// The `"agentvfs"` side key.
    pub agentvfs: AgentVfsMountConfig,
}

/// Phase 5 status-verb payload (`AgentVfs::status`). Hashes are hex;
/// `head == None` means the mounted branch was never committed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentVfsStatus {
    /// The mounted branch.
    pub branch: String,
    /// Hex tree root for the mounted branch, if committed. Kept for the
    /// existing root-based control surface.
    pub head: Option<String>,
    /// Hex commit target for the mounted branch; absent for a legacy tree ref.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Exact runtime snapshot paired with the head commit, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_snapshot_ref: Option<String>,
    /// VMM compatibility evidence required to reuse that snapshot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_compat: Option<crate::commit::RuntimeCompat>,
    /// Every ref as `(name, hex tree root)`, resolved through commit objects.
    pub refs: Vec<(String, String)>,
    /// Every ref that names a commit, as `(name, hex commit id)`.
    #[serde(default)]
    pub commit_refs: Vec<(String, String)>,
    /// Live inode-table nodes.
    pub live_nodes: usize,
    /// Nodeids ever allocated (monotone; `allocated - live` = retired).
    pub allocated_nodes: usize,
    /// Objects appended since the last pack fsync.
    pub pending_objects: usize,
    /// Kernel entry-cache timeout in seconds.
    pub entry_timeout_secs: f64,
    /// Kernel attr-cache timeout in seconds.
    pub attr_timeout_secs: f64,
    /// Phase 57: the block arm's pending (CAPTURED, not yet LANDED)
    /// capture sequence id, when an async-harvest capture is unlanded —
    /// the honest unlanded-state surface (crash-window detection: a
    /// non-None value at a boundary means the last checkpoint's root is
    /// durable-as-a-copy only — on the images_dir device, or tmpfs-class
    /// when the block capture_dir knob relocates it). None on the fs arm
    /// and after every land.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_capture: Option<u64>,
    /// Phase 57 round-3: the last async-harvest land this daemon completed
    /// (capture seq) — with `last_landed_root`, the disambiguator a
    /// transport-failed land's probe reads: `pending_capture: None` plus a
    /// seq match means the daemon finished the land the adapter's POST
    /// lost ("landed by the daemon", re-base), not discarded/restarted
    /// (the vanished case — both fields absent after a restart). Absent
    /// on the fs arm and until the first land; sync commits never set it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_landed_seq: Option<u64>,
    /// The root that land committed (hex), paired with `last_landed_seq`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_landed_root: Option<String>,
}

// ---------------------------------------------------------------------------
// Reserved attrs-block xattr keys (hidden from guest xattr verbs)
// ---------------------------------------------------------------------------

pub(crate) const XATTR_BASE_PREFIX: &[u8] = b"agentvfs.base_prefix";
const XATTR_MTIME: &[u8] = b"agentvfs.mtime";
/// Phase 25: the harvest's opaque-dir apply sets this (mkdir-over-base
/// template); pub(crate) for upper_harvest.
pub(crate) const XATTR_OPAQUE: &[u8] = b"agentvfs.opaque";
const XATTR_VIRTUAL: &[u8] = b"agentvfs.virtual";
const XATTR_SECURITY_CAPABILITY: &[u8] = b"security.capability";

/// Phase 17 opendir snapshot cache arming (opt-in): "1" enables the
/// per-dir snapshot cache (spec:
/// docs/superpowers/specs/2026-08-15-agentvfs-phase17-fsync-opendir-reducers-design.md).
/// Unset/anything else = bit-for-bit the uncached path.
const ENV_OPENDIR_CACHE: &str = "AGENTVFS_OPENDIR_CACHE";

/// Phase 17-F2 deferred Tier 2 group commit (**default 50 ms since the
/// §4bn flip, 2026-08-29**): fsync/fsyncdir/O_SYNC-write return after the
/// Tier-1 persist and a flusher thread fsyncs the pack every <=N ms.
/// `=0` opts out to synchronous bit-for-bit; a malformed value fails loudly
/// (never silently degrades). The crash window widens by <=N ms of
/// acknowledged appends (recovery-truncate bounds torn tails) — dominated
/// on the virtiofs shape by daemon-death = guest-death; Tier-3 checkpoints
/// are unaffected (`write_ref` self-syncs).
const ENV_DEFER_FSYNC_MS: &str = "AGENTVFS_DEFER_FSYNC_MS";

/// Phase 17-A attrs memo (**default ON since the §4bn flip, 2026-08-29**;
/// `=0` opts out): a bounded memo of attrs blocks keyed by content hash.
/// Attrs blocks are content-addressed and never mutated in place (every
/// mutation mints a new block), so the memo needs NO invalidation — it
/// only ever serves identical bytes for an identical hash.
const ENV_ATTRS_MEMO: &str = "AGENTVFS_ATTRS_MEMO";

/// Negative-dentry caching (default ON, opt-out): `lookup` answers GENUINE
/// misses with a zero-inode `Entry` the kernel caches for the configured
/// entry_timeout, instead of a bare ENOENT it re-asks on every lookup.
/// `"0"` opts out (bare ENOENT, bit-for-bit the pre-knob behavior);
/// unset or any other value = armed. Internal probes (the rollback pack,
/// defensive dot entries) stay bare ENOENT either way — a cached negative
/// for the pack name would hide a freshly-served pack mid-rollback.
const ENV_NEG_ENTRY_CACHE: &str = "AGENTVFS_NEG_ENTRY_CACHE";

/// p72 A1 (opt-in pending the A/B): read-only opens reply FOPEN_NOFLUSH —
/// a RO handle can never become dirty, so its close-time FLUSH is a pure
/// round trip (the daemon's flush on a clean handle is already a no-op;
/// p72 census: flush.ro = 5.2% of all ops on the record dig). The
/// staged-write drain rides flush/fsync on WRITABLE handles, which never
/// carry the flag. `=1` arms; unset/0 = the pre-knob behavior.
const ENV_NOFLUSH_RO: &str = "AGENTVFS_NOFLUSH_RO";

/// p76 no_writeback bundle (**default ON** since the §4bs re-flip,
/// 2026-08-31; `=0` opts out): two joined halves — nydusd's
/// `create_vfs_backend` sets `VfsOptions.no_writeback` (WRITEBACK_CACHE
/// stripped from the INIT reply, restoring the Phase-4 contract on the
/// wire), and AgentVfs replies FOPEN_NOFLUSH on EVERY open/create (the
/// kernel honors NOFLUSH only without writeback — the §4be finding). Flush
/// on a clean handle is already a daemon no-op; a dirty RW handle's staged
/// drain moves from FLUSH to RELEASE (both at close; release drains —
/// vfs.rs release), and fsync semantics are unchanged. Costs, recorded at
/// §4bk and corrected at §4bo: close-time error reporting moves to
/// write(2), the write shape is writethrough, mmap'd writes flush per-page
/// (MAP_SHARED|PROT_WRITE still works on 6.17 — the iomap writepages path).
/// Flip history: defaulted ON at §4bp (2026-08-29); reverted to opt-in at
/// §4bq (2026-08-30) after the v28 gate caught the staged-size getattr
/// regression (django orig74 / sphinx orig227); the p80 fix (the attr_for
/// staged-length overlay — vfs.rs) closed the mechanism daemon-side, and
/// the armed sweep + stacked A/B re-certified (§4br addendum) → §4bs
/// re-flip (owner call).
const ENV_NO_WRITEBACK: &str = "AGENTVFS_NO_WRITEBACK";

/// p73 B1 (**default ON** since the §4bf flip, 2026-08-29): advertise the
/// vendor INIT bit `AGENTVFS_COMPOUND_RO` (flags2 bit 40) and serve the
/// compound read-only open opcode — the patched guest kernel folds an RO
/// small-file open+read+flush+release chain into ONE request whose reply
/// fills the guest page cache directly (A/B: ops −19.5%, wall −8.5%
/// median). Inert against stock guests (they never offer bit 40). `=0`
/// opts out (the advertise is dropped; a patched guest gets ENOSYS once
/// and falls back to the stock open path).
const ENV_COMPOUND_RO: &str = "AGENTVFS_COMPOUND_RO";

/// DAX read-only release-less opens (INIT flags2 bit 43 + FOPEN bit 8).
/// Default ON: engagement also requires the patched guest's offer, DAX, and
/// an actually mappable sealed base file, so stock guests and non-DAX files
/// stay on the stock handle path. `=0` disables advertise and engagement.
const ENV_RELLESS_RO: &str = "AGENTVFS_RELLESS_RO";

/// p118 (**default ON since the p120 phase-2 flip, 2026-10-18** — the
/// spike + the three census A/Bs (class −62.6/−87.0/−92.6%, wall never
/// regressed) + the gate14 armed column 48/48; `=0` opts out):
/// advertise the vendor INIT bit `AGENTVFS_NOTIFY` (flags2 bit 41), arm
/// the daemon-side park/complete channel, and let the swap paths push
/// invalidation batches into the guest. The first consumer is the
/// rollback/branch-swap visibility envelope: post-swap reads observe new
/// content at the interrupt, not at the TTL; p120 phase 2 adds the
/// parent-dir ATTR_UPDATE refreshes + the live-conditioned 30 s reply
/// TTL. Inert against stock guests (they never offer bit 41, so no
/// LISTEN is ever posted); a notify-armed daemon against a stock guest
/// simply never parks anything. `=0` = stock.
const ENV_NOTIFY: &str = "AGENTVFS_NOTIFY";

/// p125: at the head of `rollback_with_delta` — BEFORE the control lock —
/// push one extra INVALIDATE_ALL batch so the guest's eager apply can
/// start during the verb interior instead of after it. **PARKED at
/// default-OFF by the p125 A/B** (pylint reset, 2+2 interleaved:
/// early 331.2 ms vs late 335.2 ms — a 4 ms wash): the apply-ack's
/// delivered==applied accounting covers ALL delivered batches, so on
/// pylint-class dcaches (shrink ~330 ms ≫ interior ~70 ms) the verb
/// still waits out the early batch's shrink, and on the p126 lazy
/// kernel the apply is an atomic increment (nothing to overlap). The
/// lever stays opt-in for the eager-fallback posture on small-dcache
/// shapes (shrink ≤ interior), where the overlap is real. `=1` opts in.
const ENV_NOTIFY_EARLY: &str = "AGENTVFS_NOTIFY_EARLY";

/// p126: advertise the vendor INIT flags2 bit 42 (`AGENTVFS_NOTIFY_LAZY`)
/// — the guest's lazy-invalidation capability negotiation. A patched
/// guest offers the bit; when it comes back, its INVALIDATE_ALL apply
/// becomes the stock `fc->epoch` bump (fuse_dentry_revalidate's epoch
/// gate lazily invalidates every pre-bump dentry on next use) instead of
/// the synchronous `shrink_dcache_sb` — the ~330 ms apply collapses to an
/// atomic increment and the apply-ack stops outliving its bound. Default
/// ON: engagement requires BOTH the guest's offer (only the
/// notify2lazy* kernels make it) and this advertise, so the default is
/// inert against every pre-p126 kernel. `=0` = decline the offer (the
/// eager fallback stays one env var away for A/Bs).
const ENV_NOTIFY_LAZY: &str = "AGENTVFS_NOTIFY_LAZY";

/// The fs-arm no-pack rollback's live-Merkle fast path (**default ON**;
/// `=0` / `=off` / `=false` opts out): when `rollback_with_delta_opts`
/// runs with `pack_rb=false`, the verb snapshots the live WorkingTree
/// (`WorkingTree::merkle_snapshot` — the rebuilt base's CAS root, the
/// shared base map, the pending delta) and diffs it against the target
/// root with `tree_delta::sparse_delta_live`, feeding `delta_of` the
/// sparse before/after maps instead of the two full `overlay_map` passes.
/// The swap itself is unchanged (the same full rebuild; the surgical
/// merge is a separate lever). A snapshot that cannot answer (base not
/// authoritative, or published without a root identity) or ANY walk error
/// (unsupported delta shape included) falls back to the legacy full-map
/// arm — the verb result is byte-identical either way, only the census
/// rows differ: the walk times `rb.merkle_diff`, successes count
/// `rb.merkle_used`, fallbacks count `rb.merkle_fallback` (per-mount
/// twins: `rb_merkle_used_for_test` / `rb_merkle_fallback_for_test`).
/// pack_rb=true never attempts the walk.
const ENV_ROLLBACK_MERKLE: &str = "AGENTVFS_ROLLBACK_MERKLE";

/// p120: the reply-TTL backstop the notify channel buys. When — and
/// only when — the channel is LIVE (the guest's first parked LISTEN:
/// negotiation + actual use, the late-but-safe arming signal), every
/// reply's entry/attr timeout rides `max(configured, NOTIFY_TTL_SECS)` —
/// the push carries freshness and the TTL degrades to the
/// never-infinity floor that bounds a broken channel to today's
/// behavior (p120 spec §2). A stock guest — or an armed daemon the
/// guest never parks against — keeps the configured timeouts exactly:
/// the lift is conditioned on the channel, never on the knob.
const NOTIFY_TTL_SECS: f64 = 30.0;

/// p124-ack: the swap path's apply-ack bound (ms) — how long
/// `rollback_with_delta` / `branch_select` wait for the guest's notify
/// worker to APPLY (re-post) the swap's INVAL batch before the verb
/// replies. A timeout is counted (`notify.apply_ack_timeout`) and the
/// verb proceeds: the TTL revalidation backstop owns correctness.
/// Final measured story (gate14 pylint reset, p124-wire/ack/ack500/
/// ackfix runs): the bound gives the guest's shrink_dcache_sb a 250 ms
/// head start before the verb returns — empirically sufficient at the
/// +6 ms probe margin (bad=0 at BOTH the 250 ms and 500 ms bounds). On
/// heavy cells (pylint-size dcache) the shrink outlives any reasonable
/// bound — the counter firing is the EXPECTED steady-state marker that
/// the shrink is still running, with the backstop armed. The invariant
/// "returns ⇒ applied" holds exactly for precise batches and softens
/// to "applied, or still shrinking with the backstop armed" for coarse
/// ones. The bound is a ceiling, not a sleep — the re-post wakes the
/// waiter early.
const NOTIFY_APPLY_ACK_MS: u64 = 250;


/// p120: the attr-update coalescer's flush cadence (ms). One
/// notification per window per parent, not one per mutation — a write
/// storm into one dir is one update per 2 ms tick (p120 spec §2
/// coalescing; the p118 pending-queue 64-cap overflow → INVALIDATE_ALL
/// remains the safety floor behind it).
const NOTIFY_FLUSH_MS: u64 = 2;

/// p120: the coalescer's lazy-flush bound — at this many distinct
/// pending parents the offering mutator flushes immediately instead of
/// waiting for the next tick (a bound, not a storm valve: the buffer
/// never grows past one record per live parent dir).
const NOTIFY_ATTR_CAP: usize = 64;

/// p98 hazard-injection debug knob (the reclaim-wedge spike): when
/// `AGENTVFS_DEBUG_RM_HOLD_FILE` names a path AND that path exists, the next
/// REMOVEMAPPING handler deletes the file, sleeps
/// `AGENTVFS_DEBUG_RM_HOLD_MS` (default 8000) BEFORE processing, and logs
/// `RM-HOLD engaged`/`RM-HOLD released` — so a harness can hold one reply
/// across an FC pause/restore boundary and reproduce the
/// consumed-not-replied loss deterministically. Debug only; unset file =
/// inert.
const ENV_DEBUG_RM_HOLD_FILE: &str = "AGENTVFS_DEBUG_RM_HOLD_FILE";
const ENV_DEBUG_RM_HOLD_MS: &str = "AGENTVFS_DEBUG_RM_HOLD_MS";

/// p124 T1: the first-touch whole-run blobcache prefetch. The p124 sizing
/// census put the cold first-touch map at 1–7 ms (77.7% of pylint's map
/// serve), serialized on the guest's fault, while the p92 mark⇒mappable
/// contract guarantees a DAX-marked file's chunks are ONE contiguous run in
/// one blob — the first map of a file (`=1` opts in) fetches the file's
/// whole run so later maps run warm. **Default OFF — the p124 A/B PARK
/// verdict**: engagement proven (1284 files, 118.7 MB of run spans) but
/// cold leg B ~2.5× WORSE from over-fetch (the whole-run spans vs the ~⅓
/// the guest actually faults) and 1.6 maps/file = nothing to amortize
/// onto; walls flat warm and cold. Revisit on a maps-per-file-heavy shape
/// or as a deferred-fetch variant.
const ENV_DAX_RUN_PREFETCH: &str = "AGENTVFS_DAX_RUN_PREFETCH";

/// p73 B1: whole-file content cap for a compound reply — mirrors the guest
/// patch's `FUSE_COMPOUND_RO_MAX` (its folio budget). Larger files decline
/// to the stock open path.
const COMPOUND_RO_CAP: u64 = 128 * 1024;

/// 17-A memo bound (blocks average ~150 B; 4096 entries ~= 600 KB).
/// Clear-on-full: blunt, but the memo is a pure read cache of immutable
/// records, so eviction policy carries no correctness weight.
const ATTRS_MEMO_CAP: usize = 4096;

fn is_reserved_xattr(name: &[u8]) -> bool {
    name == XATTR_BASE_PREFIX
        || name == XATTR_MTIME
        || name == XATTR_OPAQUE
        || name == XATTR_VIRTUAL
        || name == XATTR_SHARED
}

// ---------------------------------------------------------------------------
// Error helpers
// ---------------------------------------------------------------------------

fn io_err(errno: i32) -> io::Error {
    io::Error::from_raw_os_error(errno)
}

/// Spec errno mapping for CAS errors: Missing -> ENOENT; corrupt/unreadable
/// -> EIO with a log line; InvalidInput -> EINVAL; io passes through.
pub(crate) fn map_cas(e: CasError) -> io::Error {
    match e {
        CasError::Missing(_) => io_err(libc::ENOENT),
        CasError::InvalidInput(_) => io_err(libc::EINVAL),
        CasError::Corrupt(m) | CasError::Unreadable(m) => {
            eprintln!("agentvfs: CAS error: {m}");
            io_err(libc::EIO)
        }
        CasError::Io(e) => e,
    }
}

/// Effective nearest-first read-only parent chain for a mount config:
/// `parent_stores` when present, else the legacy single `parent_store`.
/// When both are configured the direct `parent_store` must equal the
/// nearest `parent_stores[0]`; disagreement or an empty chain entry fails
/// closed with `InvalidInput` before any store is opened.
fn mount_parent_stores(cfg: &AgentVfsMountConfig) -> io::Result<Vec<String>> {
    if cfg.parent_stores.is_empty() {
        return Ok(cfg.parent_store.iter().cloned().collect());
    }
    for (index, parent) in cfg.parent_stores.iter().enumerate() {
        if parent.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("agentvfs: parent_stores[{index}] is empty"),
            ));
        }
    }
    if let Some(parent) = &cfg.parent_store {
        let nearest = &cfg.parent_stores[0];
        if parent != nearest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "agentvfs: parent_store {:?} disagrees with the nearest parent_stores entry {:?}",
                    parent, nearest
                ),
            ));
        }
    }
    Ok(cfg.parent_stores.clone())
}

/// Strict hex decode (the tree_delta ops carry xattr values as hex; the
/// rollback-pack wire is raw bytes). None on odd length or a non-hex byte.
fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().chunks_exact(2) {
        let hi = (chunk[0] as char).to_digit(16)?;
        let lo = (chunk[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// The vendored RAFS API returns `std::io::Result` (metadata/mod.rs imports
/// `std::io::{Error, Result}`). Raw errnos pass through; nydus's
/// `enoent!()`/`einval!()` macros rebuild errors by *kind* and lose the raw
/// errno, so recover it from the kind; anything else is logged and reported
/// as EIO ("cross-namespace weirdness"). Pub(crate) so the Phase 25 harvest
/// module shares the one mapping table (the map_rafs! macro delegates).
pub(crate) fn map_rafs_err(e: io::Error) -> io::Error {
    match e.raw_os_error() {
        Some(errno) => io_err(errno),
        None => match e.kind() {
            io::ErrorKind::NotFound => io_err(libc::ENOENT),
            io::ErrorKind::InvalidInput => io_err(libc::EINVAL),
            io::ErrorKind::PermissionDenied => io_err(libc::EACCES),
            io::ErrorKind::AlreadyExists => io_err(libc::EEXIST),
            io::ErrorKind::NotADirectory => io_err(libc::ENOTDIR),
            io::ErrorKind::IsADirectory => io_err(libc::EISDIR),
            _ => {
                eprintln!("agentvfs: RAFS error: {e}");
                io_err(libc::EIO)
            }
        },
    }
}

/// The `let e: io::Error` binding makes the macro fail to compile if a call
/// site ever changes error type.
macro_rules! map_rafs {
    ($e:expr) => {
        ($e).map_err(|e| {
            let e: io::Error = e;
            map_rafs_err(e)
        })
    };
}

// ---------------------------------------------------------------------------
// Path helpers (WorkingTree convention: raw bytes, root `/`)
// ---------------------------------------------------------------------------

fn join_path(parent: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = parent.to_vec();
    if parent != b"/" {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

/// `Some(name)` when `path` is a direct child of `dir` (no deeper slash).
fn direct_child_name<'a>(dir: &[u8], path: &'a [u8]) -> Option<&'a [u8]> {
    let rest = if dir == b"/" {
        path.strip_prefix(b"/".as_slice())?
    } else {
        let mut prefix = dir.to_vec();
        prefix.push(b'/');
        path.strip_prefix(prefix.as_slice())?
    };
    if rest.is_empty() || rest.contains(&b'/') {
        return None;
    }
    Some(rest)
}

fn check_name(name: &[u8]) -> io::Result<()> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
        return Err(io_err(libc::ENOENT));
    }
    if name.len() > 255 {
        return Err(io_err(libc::ENAMETOOLONG));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Attrs-block helpers (mtime, base_prefix, opaque, xattrs, device)
// ---------------------------------------------------------------------------

pub(crate) fn empty_attrs() -> AttrsBlock {
    AttrsBlock {
        xattrs: vec![],
        device: None,
        inode_id: None,
    }
}

fn attrs_mtime(block: &AttrsBlock) -> Option<(i64, u32)> {
    block
        .xattrs
        .iter()
        .find(|(n, _)| n.as_slice() == XATTR_MTIME)
        .and_then(|(_, v)| {
            if v.len() != 12 {
                return None;
            }
            let sec = i64::from_le_bytes(v.get(0..8)?.try_into().ok()?);
            let nsec = u32::from_le_bytes(v.get(8..12)?.try_into().ok()?);
            Some((sec, nsec))
        })
}

pub(crate) fn set_reserved(block: &mut AttrsBlock, name: &[u8], value: &[u8]) {
    if let Some(slot) = block.xattrs.iter_mut().find(|(n, _)| n.as_slice() == name) {
        slot.1 = value.to_vec();
    } else {
        block.xattrs.push((name.to_vec(), value.to_vec()));
    }
}

pub(crate) fn set_attrs_mtime(block: &mut AttrsBlock, sec: i64, nsec: u32) {
    let mut v = sec.to_le_bytes().to_vec();
    v.extend_from_slice(&nsec.to_le_bytes());
    set_reserved(block, XATTR_MTIME, &v);
}

pub(crate) fn attrs_base_prefix(block: &AttrsBlock) -> Option<Vec<u8>> {
    block
        .xattrs
        .iter()
        .find(|(n, _)| n.as_slice() == XATTR_BASE_PREFIX)
        .map(|(_, v)| v.clone())
}

fn attrs_opaque(block: &AttrsBlock) -> bool {
    block
        .xattrs
        .iter()
        .any(|(n, _)| n.as_slice() == XATTR_OPAQUE)
}

fn attrs_virtual(block: &AttrsBlock) -> bool {
    block
        .xattrs
        .iter()
        .any(|(n, _)| n.as_slice() == XATTR_VIRTUAL)
}

/// `HANDLE_KILLPRIV`: clear suid/sgid bits and any `security.capability`
/// xattr (on write/truncate of a file that carries them, and on owner or
/// size change). Returns `(mode, changed)`.
fn killpriv(mut mode: u32, block: &mut AttrsBlock) -> (u32, bool) {
    let mut changed = false;
    if mode & 0o6000 != 0 {
        mode &= !0o6000;
        changed = true;
    }
    let before = block.xattrs.len();
    block
        .xattrs
        .retain(|(n, _)| n.as_slice() != XATTR_SECURITY_CAPABILITY);
    if block.xattrs.len() != before {
        changed = true;
    }
    (mode, changed)
}

fn now_secs() -> (i64, u32) {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs() as i64, d.subsec_nanos())
}

/// Linux `makedev(3)` encoding (12-bit major / 20-bit minor), computed
/// manually so no libc-private helper is needed.
fn gnu_makedev(major: u32, minor: u32) -> u64 {
    ((major as u64 & 0xfff) << 8)
        | (minor as u64 & 0xff)
        | ((minor as u64 & !0xff) << 12)
        | ((major as u64 & !0xfff) << 32)
}

fn gnu_dev_major(dev: u64) -> u32 {
    (((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff)) as u32
}

fn gnu_dev_minor(dev: u64) -> u32 {
    ((dev & 0xff) | ((dev >> 12) & !0xff)) as u32
}

fn dt_from_mode(mode: u32) -> u32 {
    match mode & libc::S_IFMT {
        libc::S_IFREG => libc::DT_REG as u32,
        libc::S_IFDIR => libc::DT_DIR as u32,
        libc::S_IFLNK => libc::DT_LNK as u32,
        libc::S_IFCHR => libc::DT_CHR as u32,
        libc::S_IFBLK => libc::DT_BLK as u32,
        libc::S_IFIFO => libc::DT_FIFO as u32,
        libc::S_IFSOCK => libc::DT_SOCK as u32,
        _ => libc::DT_UNKNOWN as u32,
    }
}

pub(crate) fn tombstone_entry() -> WtEntry {
    WtEntry {
        kind: EntryKind::Deleted,
        hash: ZERO_HASH,
        mode: 0,
        uid: 0,
        gid: 0,
        attrs: None,
    }
}

/// Sparse/large-file guard (Phase 8.5: total-length guard): the chunked
/// write path bounds memory per handle independently of file size, but the
/// format keeps a hard 1 GiB file cap — the manifest grows with the chunk
/// count, and Gate 4's sparse-rejection rung asserts this errno. Writes and
/// truncates past this size fail with EFBIG.
const MAX_FILE_SIZE: u64 = 1 << 30;

/// O_SYNC or O_DSYNC in open/create flags (Linux O_SYNC's mask already
/// includes O_DSYNC's bit; spelled out for readability).
fn flags_are_sync(flags: u32) -> bool {
    flags as i32 & (libc::O_SYNC | libc::O_DSYNC) != 0
}

// ---------------------------------------------------------------------------
// Handle table
// ---------------------------------------------------------------------------

/// Serde (Phase 6): a file handle rides the fork state blob verbatim EXCEPT
/// the staged buffer and dirty flag — the pre-capture quiesce
/// (`flush_all_dirty`) flushes every dirty buffer, so `staged`/`dirty`
/// serialize as absent and restore as `None`/`false` (a `Some(clean)` buffer
/// equals tree content anyway). `fallback_blob` is kept: it keeps a
/// deleted-but-open overlay file readable.
/// The test-only mid-swap racer hook (see `AgentVfs::final_probe_hook`).
#[doc(hidden)]
type FinalProbeHook = Box<dyn Fn(&AgentVfs) + Send>;

/// The test-only pre-rebuild barrier probe (see
/// `AgentVfs::pre_rebuild_hook`).
#[doc(hidden)]
type PreRebuildHook = Box<dyn Fn(&AgentVfs) + Send>;

#[doc(hidden)]
type MergePostPublishHook = Box<dyn Fn() -> io::Result<()> + Send>;

#[derive(Serialize, Deserialize)]
struct FileHandle {
    node: u64,
    writable: bool,
    append: bool,
    /// O_SYNC/O_DSYNC open: every write persists and Tier-2-fsyncs inline
    /// (slow, correct — the strongest per-file guarantee short of a
    /// checkpoint).
    sync: bool,
    /// Staged chunked write state; `Some` once the handle has seen a write
    /// (or an O_TRUNC open/create). `dirty` marks unflushed changes.
    #[serde(skip)]
    staged: Option<ChunkedStage>,
    #[serde(skip)]
    dirty: bool,
    /// p72 A1 debug (runtime-only): the open reply carried FOPEN_NOFLUSH —
    /// a flush arriving on such a handle means the guest ignored the flag.
    #[serde(skip)]
    noflush: bool,
    /// Overlay blob hash captured at open: keeps a deleted-but-open overlay
    /// file readable after its WorkingTree entry is tombstoned.
    fallback_blob: Option<Hash>,
}

/// One open-fd witness entry (Phase 40): a file with at least one WRITABLE
/// open handle when the last delta rollback landed — a kept-open fd whose
/// guest may hold dirty (or mmap-dirty) pages that flush AFTER the swap.
/// Those pages are fs-arm-invisible, so their content silently survives
/// (or overwrites) the rollback: the Phase 39 recorded residual's
/// wholesale-resurrection class. `rewound` marks the hot subset — the
/// file is itself in the delta, so the re-flush lands over REWOUND
/// content. A witness, not a fix: the fds that can resurrect are NAMED,
/// so the caller can restart the workload or pick the block arm for
/// stateful files. `fds` are daemon handle ids.
#[derive(Clone, Debug, Serialize)]
pub struct OpenRewound {
    pub path: String,
    pub fds: Vec<u64>,
    pub rewound: bool,
}

// ---------------------------------------------------------------------------
// Phase 8.5 sparse chunked write stage
// ---------------------------------------------------------------------------

/// A handle's staged write state: a sparse map of chunk states plus the
/// current file length. Chunks absent from the map are holes — they read as
/// zeros and persist as the (deduplicated) zero chunk. Resident bytes per
/// handle are bounded independently of file size: only touched chunks are
/// ever materialized, at most CHUNK_SIZE each, and completed chunks spill
/// to the store immediately.
#[derive(Clone)]
struct ChunkedStage {
    chunks: BTreeMap<u64, StageChunk>, // chunk_index -> state
    len: u64,
    /// Ranged content source for `Inherited` chunks (never a whole-file
    /// load). `None` once every chunk is Dirty/Clean (e.g. after persist).
    source: Option<StageSource>,
    /// Content length available from `source` (the file length at stage
    /// derivation). An `Inherited` chunk's bytes past this are zeros — the
    /// file may have grown since derivation, and the source never grows.
    source_len: u64,
}

#[derive(Clone)]
enum StageChunk {
    /// ≤ CHUNK_SIZE resident bytes holding the chunk's complete current
    /// content up to `buf.len()`; logically zero-padded to the derived
    /// chunk length (a short buffer happens only at the file's tail).
    Dirty(Box<[u8]>),
    /// A chunk record already pack-resident (spilled, or inherited from a
    /// chunked source blob).
    Clean(Hash),
    /// Not yet touched: read ranged from `source` on first touch.
    Inherited,
}

#[derive(Clone)]
enum StageSource {
    /// A store blob. Only WHOLE blobs leave `Inherited` chunks behind —
    /// `stage_from_blob` hands a chunked blob's chunk hashes out directly
    /// as `Clean` — but the ranged read below still self-describes through
    /// `pread_blob`, so either record form is served correctly.
    Blob(Hash),
    /// A RAFS base inode (deleted-but-open base file; ranged `read_base`).
    Base(u64),
}

impl ChunkedStage {
    fn empty() -> Self {
        Self {
            chunks: BTreeMap::new(),
            len: 0,
            source: None,
            source_len: 0,
        }
    }

    fn chunk_count(&self) -> u64 {
        self.len.div_ceil(CHUNK_SIZE as u64)
    }

    /// The derived current length of chunk `i` (requires `i` in range).
    fn chunk_len(&self, i: u64) -> u64 {
        std::cmp::min(CHUNK_SIZE as u64, self.len - i * CHUNK_SIZE as u64)
    }

    /// Bytes readable from the source for chunk `i` (≤ CHUNK_SIZE); the
    /// rest of the chunk is logically zeros.
    fn inherited_avail(&self, i: u64) -> u64 {
        std::cmp::min(
            self.source_len.saturating_sub(i * CHUNK_SIZE as u64),
            CHUNK_SIZE as u64,
        )
    }

    fn dirty_count(&self) -> usize {
        self.chunks
            .values()
            .filter(|c| matches!(c, StageChunk::Dirty(_)))
            .count()
    }
}

/// Serde (Phase 6): dir handles serialize verbatim — the kernel holds
/// readdir cookies that index the snapshot.
#[derive(Serialize, Deserialize)]
struct DirHandle {
    node: u64,
    /// Merged child list built once at opendir; cookies are indices + 1.
    /// Every entry's nodeid carries one open-handle ref for the handle's
    /// lifetime (taken at opendir, dropped at releasedir), so paginated
    /// readdir/readdirplus can never resume into an evicted nodeid; the refs
    /// ride this serde state inside each node's `open_handles`.
    entries: Vec<DirSnapEntry>,
}

#[derive(Default)]
struct HandleTable {
    next: u64,
    files: HashMap<u64, FileHandle>,
    dirs: HashMap<u64, DirHandle>,
}

impl HandleTable {
    fn alloc(&mut self) -> u64 {
        let id = self.next;
        self.next += 1;
        id
    }
}

// ---------------------------------------------------------------------------
// Rollback pack (the in-place rollback's batched content side-channel)
// ---------------------------------------------------------------------------

/// Reserved root-level name of the rollback pack's synthetic file. Served
/// from the daemon's side buffer (never from the WorkingTree) while a pack
/// is present; ENOENT otherwise. Wire format (all integers little-endian):
///
///   v2 (Phase 34: the manifest rides the pack — the ordered op list
///   replaces the serial RBCHUNK manifest on the guest's apply path):
///   "RBPK" magic, u32 version (=2)
///   u32 op_count, per op IN APPLY ORDER:
///     u8  kind            (0 = file, 1 = symlink, 2 = mkdir, 3 = delete)
///     u16 path_len, path bytes (relative — no leading slash)
///   u32 entry_count
///   per entry (content-carrying ops only — file/symlink/mkdir):
///     u8  kind, u16 path_len, path bytes (same keying as the op section)
///     u32 mode            (permission bits only, chmod semantics;
///                          0 for symlinks)
///     u32 uid, u32 gid
///     i64 mtime_sec, u32 mtime_nsec
///     u16 xattr_count, per xattr:
///       u16 name_len, name bytes, u32 val_len, value bytes (RAW, not hex)
///     u64 content_len, content bytes (symlink: the target bytes;
///                          mkdir: always 0)
///
/// v1 (Phase 33, pre-magic): u32 entry_count + the entry layout above.
/// Delete ops carry no content — no entry; in v2 they ride the op section
/// (the pack exists for delete-only deltas: entry_count = 0).
pub const RB_PACK_NAME: &[u8] = b".agentvfs-rbpack";

/// Reserved inode id of the synthetic pack file. Bounds on THREE sides:
/// the inode table mints nodeids from a monotonic counter starting at 2
/// (never reaching 2^40 in any real workload), the value is not a
/// kernel-FUSE sentinel (`u64::MAX`/`u32::MAX` = FUSE_UNKNOWN_INO are
/// rejected by the guest's `fuse_iget`), AND — the constraint that actually
/// bit the first two choices (`u64::MAX`, then `1 << 62`) — the
/// fuse-backend-rs `Vfs` router's `convert_inode` REJECTS any backend inode
/// above `VFS_MAX_INO` (2^40-1) and replies EIO on the spot (the guest's
/// `fuse_lookup_name` fails before `fuse_iget`, so no OPEN ever arrives).
/// `(1 << 40) - 1` is exactly `VFS_MAX_INO`: the largest value the router
/// still bit-packs as `(fs_idx << 56) | ino`. The id never enters the table
/// (the serving intercepts bypass it; the router's stateless decode hands
/// the same value back to them).
pub const RB_PACK_INO: u64 = (1 << 40) - 1;

/// Reserved handle id handed out by the pack's `open` intercept. The handle
/// is opaque to the kernel (it is only ever passed back), but keep it clear
/// of the handle table's monotonic-from-1 minting and of any sentinel by the
/// same argument; the id never enters the handle map.
pub const RB_PACK_HANDLE: u64 = 1 << 62;

/// Pack entry kind tags (the wire format's `kind` byte).
const RB_PACK_KIND_FILE: u8 = 0;
const RB_PACK_KIND_SYMLINK: u8 = 1;
const RB_PACK_KIND_MKDIR: u8 = 2;
/// v2 op-section-only kind (a delete has no content entry).
const RB_PACK_KIND_DELETE: u8 = 3;
/// v2 wire magic + version (Phase 34: the op-order section).
const RB_PACK_MAGIC: &[u8; 4] = b"RBPK";
const RB_PACK_VERSION: u32 = 2;

/// One assembled rollback pack. NEVER rides the WorkingTree, the commit/
/// serialize path, or the fork state blob — it is a transient serving-side
/// buffer only (`rollback_with_delta` replaces it on every delta rollback).
struct RbPack {
    /// The serialized pack body (the `RB_PACK_NAME` wire format). Arc so
    /// the read path snapshots one cheap clone and serves outside the lock.
    data: Arc<Vec<u8>>,
    /// Monotonic pack generation, bumped per assembled pack. Rides the
    /// synthetic lookup's `generation` so a replaced/withdrawn pack
    /// invalidates any kernel-cached dentry/attr of the reserved inode.
    gen: u64,
}

// ---------------------------------------------------------------------------
// Phase 6 fork state blob ("AVFSST01" || one bincode document)
// ---------------------------------------------------------------------------

/// Magic prefix of the `AgentVfs::save_state` blob.
const STATE_BLOB_MAGIC: &[u8; 8] = b"AVFSST01";
/// Current blob layout version. v5 (P131): adds an optional commit id while
/// retaining `root` as the tree hash used by restore and memsnap. v4
/// (2026-09-05) switched the payload to bincode; v4 blobs remain accepted
/// and decode with `commit = None`. v3 and older blobs remain rejected.
const STATE_BLOB_VERSION: u32 = 5;
/// Oldest blob layout version `restore_state` accepts.
const STATE_BLOB_MIN_VERSION: u32 = 4;

/// The minimal faithful AgentVfs state (Phase 6 spec): the mounted branch
/// and its committed root, the inode table VERBATIM (generations restored
/// exactly — the tree is byte-identical at the fork boundary, so equal
/// generations keep the child's kernel caches valid), the handle table
/// (staged/dirty asserted clean by the pre-capture quiesce), and
/// `mount_time`. Explicitly not serialized: the WorkingTree (rebuilt from
/// the ref), the fuse-backend-rs Vfs superblock, the store pending set, and
/// the checkpoint thread.
///
/// The file/dir maps are keyed by handle id: the resumed kernel's held fds
/// and readdir cookies name those ids, so they must survive the fork
/// exactly (the spec sketch's arrays show the VALUE shape; the map
/// preserves the key). BTreeMaps keep the blob deterministic.
#[derive(Serialize, Deserialize)]
struct StateBlob {
    version: u32,
    branch: String,
    root: Hash,
    mount_time: u64,
    table: TableState,
    handles: HandlesState,
    /// Active DAX mappings at capture (Phase 13; empty when DAX is off).
    /// Serde-default keeps v1 blobs without the field loadable.
    #[serde(default)]
    dax_mappings: Vec<DaxMapRec>,
    /// Versioned commit target for the branch. `root` remains the tree hash;
    /// v4 blobs have no commit and restore by minting/mapping a commit later.
    #[serde(default)]
    commit: Option<Hash>,
}

#[derive(Serialize, Deserialize)]
struct StateBlobV4 {
    version: u32,
    branch: String,
    root: Hash,
    mount_time: u64,
    table: TableState,
    handles: HandlesState,
    #[serde(default)]
    dax_mappings: Vec<DaxMapRec>,
}

impl From<StateBlobV4> for StateBlob {
    fn from(state: StateBlobV4) -> Self {
        Self {
            version: state.version,
            branch: state.branch,
            root: state.root,
            mount_time: state.mount_time,
            table: state.table,
            handles: state.handles,
            dax_mappings: state.dax_mappings,
            commit: None,
        }
    }
}

fn decode_state_blob(payload: &[u8]) -> io::Result<StateBlob> {
    match bincode::deserialize::<StateBlob>(payload) {
        Ok(state) => Ok(state),
        Err(current) => match bincode::deserialize::<StateBlobV4>(payload) {
            Ok(state) => Ok(state.into()),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("agentvfs: state blob: {current}"),
            )),
        },
    }
}

/// One guest-window DAX mapping, keyed by the guest-chosen window offset
/// (`moffset`). Everything needed to re-establish the mapping after a
/// restore: re-resolve the node (the table is restored verbatim), recompute
/// the blob offsets, re-materialize, and re-map at the same `moffset` —
/// the restored guest's mapping table names exactly these window offsets.
#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
struct DaxMapRec {
    node: u64,
    foffset: u64,
    len: u64,
    moffset: u64,
    /// Phase 21: the guest-chosen WRITE flag bit — the mapping is RW
    /// against the node's scratch file. Serde-default keeps v2 blobs
    /// loadable (all-RO re-maps — accurate for a pre-Phase-21 capture).
    #[serde(default)]
    writable: bool,
}

/// Test/debug view of a state blob: the wire format is bincode since v4,
/// so tests assert on this JSON projection instead of parsing the payload
/// directly. Not a stable API.
#[doc(hidden)]
pub fn state_blob_to_json(blob: &[u8]) -> io::Result<serde_json::Value> {
    let payload = blob.strip_prefix(STATE_BLOB_MAGIC.as_slice()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "agentvfs: state blob: bad magic")
    })?;
    let state = decode_state_blob(payload)?;
    serde_json::to_value(&state).map_err(io::Error::other)
}

/// Inverse of `state_blob_to_json` for tests that doctor blob fields.
/// Not a stable API.
#[doc(hidden)]
pub fn state_blob_from_json(v: &serde_json::Value) -> io::Result<Vec<u8>> {
    let state: StateBlob = serde_json::from_value(v.clone()).map_err(|e| {
        io::Error::new(io::ErrorKind::InvalidData, format!("agentvfs: state blob: {e}"))
    })?;
    let mut out = STATE_BLOB_MAGIC.to_vec();
    bincode::serialize_into(&mut out, &state).map_err(io::Error::other)?;
    Ok(out)
}

/// Phase 21 writable DAX: one daemon-owned scratch file, keyed by node id.
/// The scratch is the mutable data plane behind a copied-up DAX-marked
/// file's guest window mappings (flat: file offset == guest foffset).
/// Runtime-only — never serialized: the scratch FILE is wiped at mount and
/// re-materialized from CAS content on demand; the `Node::scratch` flag
/// (which rides the blob verbatim) is what triggers re-materialization.
struct ScratchRec {
    /// Host path of the scratch file (`<store>/dax-scratch/<node-id>`).
    path: PathBuf,
    /// Potential-based dirty (Phase 21 §4): set from the moment any WRITE
    /// mapping is granted (and by FUSE-side mutations: truncate, utimens)
    /// until the next commit-time ingestion. No per-page tracking in v2.
    dirty: bool,
    /// Phase 22: FUSE-side-dirty — set only by mutations the daemon itself
    /// performs on the scratch (truncate, utimens), never by mapping grants
    /// or rollback. Window-write dirt is the Firecracker dirty bitmap's
    /// domain (fetch-and-clear at commit); this flag carries what the
    /// bitmap cannot see, so a tracked commit can skip a scratch whose
    /// potential `dirty` came from a grant alone.
    fuse_dirty: bool,
    /// A WRITE mapping is currently live for this node (set at grant,
    /// recomputed at REMOVEMAPPING; survives commit — mappings do).
    live_write: bool,
    /// Rollback-deferred truncate (§7): a shrink (or the absent-node zero
    /// rule) under a live mapping zero-fills the tail instead of
    /// truncating — a guest touch past EOF would SIGBUS the VMM — and the
    /// truncate to this length lands at the last REMOVEMAPPING/forget.
    /// While set, commit-time ingestion reads only this many bytes: the
    /// tree entry's content length is authoritative, the zeroed tail is
    /// not. A guest truncate (setattr SIZE / O_TRUNC / create-over)
    /// re-establishes file-length authority and clears it.
    defer_truncate_to: Option<u64>,
}

/// Content source for scratch (re)materialization (Phase 21 §7): the
/// WorkingTree overlay entry when it still names this file, else the
/// immutable RAFS base — a rollback can take the path back to a base-only
/// root, and base content is root-independent. `None` when the path is
/// absent from the resolved tree entirely (a whiteout or a non-reg base)
/// or an overlay entry names a DIFFERENT file (a recreated path): the
/// caller applies the zeroing rule (rollback) or fails EIO (on-demand
/// materialization).
enum ScratchSource {
    /// CAS blob content (the overlay entry's or deleted_entry's hash).
    Cas(Hash),
    /// RAFS base regular file (ino, size).
    Base(u64, u64),
}

/// Phase 21 scratch directory name under the store root.
const DAX_SCRATCH_DIR: &str = "dax-scratch";

#[derive(Serialize, Deserialize)]
struct TableState {
    next: u64,
    allocated: u64,
    nodes: Vec<Node>,
}

#[derive(Serialize, Deserialize)]
struct HandlesState {
    next: u64,
    files: BTreeMap<u64, FileHandle>,
    dirs: BTreeMap<u64, DirHandle>,
}

// ---------------------------------------------------------------------------
// VecWriter: ZeroCopyWriter over a Vec (copy-up and staging reads)
// ---------------------------------------------------------------------------

/// Minimal ZeroCopyWriter over a Vec (the `rafs_smoke.rs` pattern): base
/// content is read through `BlobDevice::read_to` for whole-file copy-up and
/// write staging.
#[derive(Default)]
struct VecWriter(Vec<u8>);

impl io::Write for VecWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ZeroCopyWriter for VecWriter {
    fn available_bytes(&self) -> usize {
        usize::MAX
    }

    fn write_from(
        &mut self,
        f: &mut dyn fuse_backend_rs::file_traits::FileReadWriteVolatile,
        count: usize,
        off: u64,
    ) -> io::Result<usize> {
        let start = self.0.len();
        self.0.resize(start + count, 0);
        // SAFETY: FileVolatileSlice::from_mut_slice borrows a &mut [u8] for
        // the duration of the read; read_exact_at_volatile fills exactly
        // `count` bytes (or errors) and does not retain the pointer.
        let slice = unsafe {
            fuse_backend_rs::file_buf::FileVolatileSlice::from_mut_slice(
                &mut self.0[start..start + count],
            )
        };
        f.read_exact_at_volatile(slice, off)?;
        Ok(count)
    }
}

/// Minimal ZeroCopyWriter over a fixed `&mut [u8]` (Phase 8.5: ranged base
/// reads for chunk materialization — the bounded mirror of VecWriter).
struct SliceWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> SliceWriter<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }
}

impl io::Write for SliceWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = std::cmp::min(buf.len(), self.buf.len() - self.pos);
        self.buf[self.pos..self.pos + n].copy_from_slice(&buf[..n]);
        self.pos += n;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ZeroCopyWriter for SliceWriter<'_> {
    fn available_bytes(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn write_from(
        &mut self,
        f: &mut dyn fuse_backend_rs::file_traits::FileReadWriteVolatile,
        count: usize,
        off: u64,
    ) -> io::Result<usize> {
        let n = std::cmp::min(count, self.buf.len() - self.pos);
        // SAFETY: the FileVolatileSlice borrows the tail of `buf` for the
        // duration of the read only; read_exact_at_volatile fills `n` bytes
        // (or errors) and does not retain the pointer.
        let slice = unsafe {
            fuse_backend_rs::file_buf::FileVolatileSlice::from_mut_slice(
                &mut self.buf[self.pos..self.pos + n],
            )
        };
        f.read_exact_at_volatile(slice, off)?;
        self.pos += n;
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// AgentVfs
// ---------------------------------------------------------------------------

/// Phase 5 control state, under the control mutex. `commit`, `rollback`,
/// `branch_create`, and `branch_select` all hold it, so a checkpoint can
/// never interleave with a branch-head move (which would otherwise let the
/// checkpoint's `write_ref` re-advance the ref past the move).
struct ControlState {
    branch: String,
}

/// A cloneable handle to everything a Tier 3 checkpoint needs: the
/// WorkingTree, the ObjectStore, and the shared control state. The
/// auto-checkpoint thread, the vendored nydusd signal hooks (SIGTERM
/// shutdown path, SIGUSR1), and the Phase 5 API-socket verbs checkpoint
/// through this handle. The branch name is read from the control state per
/// commit, so checkpoints follow a Phase 5 `branch_select` instead of
/// advancing a dead ref. Phase 21: the inode table, the DAX scratch
/// registry, and the base-image context ride along so commit can ingest
/// dirty scratches (window-write content) into CAS before serializing.
#[derive(Clone)]
pub struct CheckpointHandle {
    wt: Arc<WorkingTree>,
    store: Arc<ObjectStore>,
    control: Arc<Mutex<ControlState>>,
    table: Arc<InodeTable>,
    dax_scratch: Arc<Mutex<BTreeMap<u64, ScratchRec>>>,
    ingest_ctx: ScratchIngestCtx,
    /// Phase 22: live window mappings (bitmap attribution) and the
    /// Firecracker API socket for the dirty-window verb.
    dax_maps: Arc<Mutex<BTreeMap<u64, DaxMapRec>>>,
    fc_api_sock: Option<std::path::PathBuf>,
    /// Phase 25: block-mode harvest driver (None on the fs arm).
    block: Option<Arc<crate::image_builder::BlockShared>>,
}

/// Phase 22: what a Tier-3 commit did — the checkpoint verb's payload.
#[derive(Clone, Copy, Debug)]
pub struct CommitOutcome {
    /// The committed tree root. External checkpoint, block-image, rollback,
    /// and memsnap interfaces keep this tree-hash meaning.
    pub root: Hash,
    /// The versioned commit object whose body names `root` and its parents.
    pub commit: Hash,
    /// Tree objects written by the serialization.
    pub objects: usize,
    /// Scratch-ingestion stats of the pre-serialization pass.
    pub ingest: IngestStats,
    /// Phase 25 block mode: the pre-commit upper-harvest stats (None on the
    /// fs arm).
    pub harvest: Option<crate::upper_harvest::HarvestStats>,
}

#[derive(Clone, Debug)]
pub struct PreparedRuntimeCheckpoint {
    pub branch: String,
    pub tree: Hash,
    pub expected_old: Option<Hash>,
    pub objects: usize,
    pub ingest: IngestStats,
    pub harvest: Option<crate::upper_harvest::HarvestStats>,
}

#[derive(Clone, Debug)]
pub struct MergeBackOutcome {
    pub branch: String,
    pub root: Hash,
    pub commit: Hash,
    pub remote_ref: String,
    pub transfer: crate::transfer::TransferStats,
    pub already_applied: bool,
    pub runtime: RuntimeMergeBack,
}

#[derive(Clone, Debug)]
pub enum RuntimeMergeBack {
    None,
    Reused {
        manifest: Hash,
        compat: crate::commit::RuntimeCompat,
    },
    RecaptureRequired {
        reason: String,
    },
}

struct MergeBackBundle(PathBuf);

impl Drop for MergeBackBundle {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

type PublishedCommit = crate::repository::CommitPublication;

fn publish_tree_commit(
    store: &ObjectStore,
    branch: &str,
    root: Hash,
) -> io::Result<PublishedCommit> {
    crate::repository::publish_tree_commit(store, branch, root)
}

fn reset_ref_to_target(
    store: &ObjectStore,
    branch: &str,
    root: Hash,
    target: Option<Hash>,
) -> io::Result<Hash> {
    crate::repository::reset_ref_to_target(store, branch, root, target)
}

/// Base-image context the Phase 21 scratch machinery needs off-`AgentVfs`
/// (the auto-checkpoint thread's commits): superblock access for
/// copy_up-shaped base attrs, the mount's uid/gid/mtime defaults, and the
/// inputs of the chain-completeness ancestor synthesizer. Phase 25: the
/// block-mode harvest apply rides the same context (pub(crate)).
#[derive(Clone)]
pub(crate) struct ScratchIngestCtx {
    pub(crate) sb: Arc<RafsSuper>,
    pub(crate) i_uid: u32,
    pub(crate) i_gid: u32,
    pub(crate) mount_time: Arc<AtomicU64>,
}

/// `AgentVfs::rafs_ino_at` with the superblock threaded in.
pub(crate) fn rafs_ino_at_sb(sb: &RafsSuper, rafs_path: &[u8]) -> io::Result<u64> {
    let p = Path::new(std::ffi::OsStr::from_bytes(rafs_path));
    map_rafs!(sb.ino_from_path(p)).map_err(|e| {
        if e.raw_os_error() == Some(libc::EIO) {
            e
        } else {
            io_err(libc::ENOENT)
        }
    })
}

/// `AgentVfs::collision_free_id` with the table threaded in.
pub(crate) fn collision_free_id_in(
    table: &InodeTable,
    base: Hash,
    path: &[u8],
    salted: &dyn Fn(u64) -> Hash,
) -> Hash {
    let mut id = base;
    let mut salt = 0u64;
    loop {
        let live = table
            .get_by_key(&NodeKey::Overlay(id))
            .or_else(|| table.get_by_key(&NodeKey::OverlayShared(id)));
        match live {
            Some(n) if n.path != path => {
                salt += 1;
                id = salted(salt);
            }
            _ => return id,
        }
    }
}

/// `AgentVfs::ensure_ancestors` with every dependency threaded in, so the
/// Phase 21 commit-time ingestion (which has no `AgentVfs`) keeps its
/// recreated entries chain-complete. Behavior is byte-identical to the
/// method, which delegates here.
pub(crate) fn ensure_ancestors_in(
    ctx: &ScratchIngestCtx,
    wt: &WorkingTree,
    store: &ObjectStore,
    table: &InodeTable,
    path: &[u8],
) -> io::Result<()> {
    let mut anc = path.to_vec();
    while let Some(pos) = anc.iter().rposition(|&b| b == b'/') {
        anc.truncate(pos);
        if anc.is_empty() {
            break; // the root is never synthesized
        }
        if wt.try_lookup_raw(&anc)?.is_some() {
            break; // chain complete from here up
        }
        let (mode, uid, gid) = match rafs_ino_at_sb(&ctx.sb, &anc) {
            Ok(ino) => {
                let inode = map_rafs!(ctx.sb.get_inode(ino, false))?;
                let mut attr = inode.get_attr();
                if !ctx.sb.meta.explicit_uidgid() {
                    attr.uid = ctx.i_uid;
                    attr.gid = ctx.i_gid;
                }
                (attr.mode, attr.uid, attr.gid)
            }
            Err(e) if e.raw_os_error() == Some(libc::EIO) => return Err(e),
            Err(_) => (libc::S_IFDIR | 0o755, 0, 0),
        };
        let mut block = empty_attrs();
        set_reserved(&mut block, XATTR_VIRTUAL, b"");
        // Phase 14: synthesized dirs carry a minted inode id too — a
        // genuine overlay ancestor (no base twin) resolves by it, and
        // re-synthesis after a rollback re-derives the SAME id (the
        // inputs are frozen: the dir-tagged derivation of the path), so
        // the surviving node is reused and st_ino stays stable across
        // the swap. Phase 14-followup: probed for a live collision — a
        // same-inputs id held at a DIFFERENT path (renamed away) mints
        // salted instead of aliasing that node.
        block.inode_id = Some(collision_free_id_in(
            table,
            crate::attrs::derive_dir_inode_id(&anc),
            &anc,
            &|s| crate::attrs::derive_dir_inode_id_salted(&anc, s),
        ));
        let attrs = if block.xattrs.is_empty() && block.device.is_none() && block.inode_id.is_none()
        {
            None
        } else {
            write_attrs_block(store, &block).map(Some).map_err(map_cas)?
        };
        wt.upsert(
            &anc,
            WtEntry {
                kind: EntryKind::Tree,
                hash: ZERO_HASH,
                mode,
                uid,
                gid,
                attrs,
            },
        );
    }
    Ok(())
}

/// `AgentVfs::write_attrs_opt` with the store threaded in: write an attrs
/// block, or return `None` when it carries nothing (the v1-compatible "no
/// side-table" state). The Phase 21/25 commit-time paths run off-`AgentVfs`.
pub(crate) fn write_attrs_opt_in(store: &ObjectStore, block: &AttrsBlock) -> io::Result<Option<Hash>> {
    if block.xattrs.is_empty() && block.device.is_none() && block.inode_id.is_none() {
        return Ok(None);
    }
    write_attrs_block(store, block).map(Some).map_err(map_cas)
}

/// The copy_up-shaped overlay entry for a scratch-backed node whose path
/// has no WorkingTree entry at ingestion time (rolled back to a base-only
/// root): content hash from the scratch, attrs from the base inode, the
/// inode id REUSED from the node's key (no mint — the id is already this
/// file's identity). Returns None when the path no longer resolves to a
/// base regular file (the content then has nowhere to go).
fn base_entry_for_scratch(
    ctx: &ScratchIngestCtx,
    store: &ObjectStore,
    node: &Node,
    new_hash: Hash,
) -> io::Result<Option<WtEntry>> {
    let id = match &node.key {
        NodeKey::Overlay(id) | NodeKey::OverlayShared(id) => *id,
        NodeKey::Base(_) => return Ok(None),
    };
    let ino = match rafs_ino_at_sb(&ctx.sb, &node.rafs_path) {
        Ok(ino) => ino,
        Err(e) if e.raw_os_error() == Some(libc::EIO) => return Err(e),
        Err(_) => return Ok(None),
    };
    let inode = map_rafs!(ctx.sb.get_inode(ino, false))?;
    if !inode.is_reg() {
        return Ok(None);
    }
    let mut attr = inode.get_attr();
    if !ctx.sb.meta.explicit_uidgid() {
        attr.uid = ctx.i_uid;
        attr.gid = ctx.i_gid;
    }
    if attr.mtime == 0 {
        attr.mtime = ctx.mount_time.load(Ordering::Relaxed);
    }
    let mut block = empty_attrs();
    for name in map_rafs!(inode.get_xattrs())? {
        if is_reserved_xattr(&name) {
            continue;
        }
        if let Some(value) = map_rafs!(inode.get_xattr(std::ffi::OsStr::from_bytes(&name)))? {
            block.xattrs.push((name, value));
        }
    }
    set_attrs_mtime(&mut block, attr.mtime as i64, attr.mtimensec);
    block.inode_id = Some(id);
    if matches!(node.key, NodeKey::OverlayShared(_)) {
        // The group marker rides the block so later group maintenance
        // treats the recreated entry as a member.
        set_reserved(&mut block, XATTR_SHARED, b"");
    }
    let attrs = write_attrs_block(store, &block).map(Some).map_err(map_cas)?;
    Ok(Some(WtEntry {
        kind: EntryKind::Blob,
        hash: new_hash,
        mode: attr.mode,
        uid: attr.uid,
        gid: attr.gid,
        attrs,
    }))
}

/// Phase 21 commit-time ingestion (the Tier-3 hook, spec §5): for every
/// scratch whose content may hold un-ingested guest window writes
/// (`dirty`), chunk the scratch file through the same funnel copy-up uses
/// (CHUNK_SIZE slices + manifest, whole-blob record at ≤ CHUNK_SIZE) and
/// give the node's WorkingTree entry the new content hash. CAS dedup makes
/// unchanged chunks free in bytes — the cost is one read+hash pass per
/// dirty file. Clears `dirty`; `live_write` is untouched (mappings survive
/// a commit). Mtime/attrs are NOT restamped (the guest's own
/// file_update_time writeback lands via the normal setattr path).
///
/// Tree-update shapes: an overlay entry still naming this file (inode-id
/// checked — a recycled path belongs to another file) is updated in place
/// (hardlink-group propagation included); NO overlay entry with the base
/// still resolving means a rollback took the path back to a base-only
/// root, and the entry is CREATED from the scratch content (copy_up attr
/// shape) so the window writes are not dropped; a tombstoned or fully
/// absent path has nowhere to ingest into — the content is discarded,
/// POSIX-unlinked style. A `defer_truncate_to` bound caps the read: the
/// zeroed tail kept for a live mapping is not content.
/// Callers hold the control mutex; the registry lock is held for the whole
/// pass so a concurrently granted WRITE mapping re-dirties only after its
/// bytes could not have been half-read.
///
/// Phase 22: when `fc_api_sock` names the Firecracker fork's API socket and
/// the fetch succeeds, the KVM window dirty bitmap makes the skip decision
/// exact — a scratch whose potential dirt came from a WRITE-mapping grant
/// alone (no bitmap pages, no FUSE-side mutation, no deferred truncate) is
/// skipped without a read, and a scratch written through a STILL-LIVE
/// mapping after its flag was cleared is ingested anyway (the Phase 21
/// re-dirty gap). Attribution is only consulted when airtight: a node with
/// no live writable mapping, or any unattributed page in the window (a
/// mapping removed after the write), falls back to the potential flag.
/// The fetch is fetch-and-clear, so on a mid-pass ingest error every
/// live-write scratch is re-armed `dirty` — the cleared evidence is
/// re-created conservatively rather than lost.
fn ingest_dirty_dax_scratches(
    wt: &WorkingTree,
    store: &ObjectStore,
    table: &InodeTable,
    scratch: &Mutex<BTreeMap<u64, ScratchRec>>,
    ctx: &ScratchIngestCtx,
    dax_maps: &Mutex<BTreeMap<u64, DaxMapRec>>,
    fc_api_sock: Option<&std::path::Path>,
) -> io::Result<IngestStats> {
    /// The fetched-and-attributed state of one tracked pass (Phase 22
    /// skip/ingest decisions; Phase 23 ranged-splice inputs).
    struct Tracked {
        /// node → attributed dirty page count.
        pages: std::collections::HashMap<u64, u64>,
        /// node → coalesced dirty spans in FILE-OFFSET space (dax_dirty::
        /// attribute shifts each page by its covering mapping's foffset) —
        /// the scratch is flat, so these index it directly regardless of
        /// how many live writable mappings the node holds.
        spans: crate::dax_dirty::NodeSpans,
        /// Window pages under no live writable mapping.
        unattributed: u64,
        /// Nodes with a live writable mapping (the airtightness half).
        live_nodes: Vec<u64>,
    }
    // Fetch-and-clear BEFORE taking the registry: a socket roundtrip with
    // no locks held. Only worth the trip when a WRITE mapping is live.
    let tracked: Option<Tracked> = {
        let any_live = scratch.lock().unwrap().values().any(|r| r.live_write);
        match (any_live, fc_api_sock) {
            (true, Some(sock)) => match crate::dax_dirty::fetch_window_dirty(sock) {
                Ok(wd) => {
                    let writable: Vec<(u64, u64, u64, u64)> = {
                        let maps = dax_maps.lock().unwrap();
                        maps.values()
                            .filter(|r| r.writable)
                            .map(|r| (r.moffset, r.len, r.foffset, r.node))
                            .collect()
                    };
                    let live_nodes: Vec<u64> = writable.iter().map(|(_, _, _, n)| *n).collect();
                    let (pages, spans, unattributed) =
                        crate::dax_dirty::attribute(&wd.bitmap, wd.window_size, &writable);
                    Some(Tracked {
                        pages,
                        spans,
                        unattributed,
                        live_nodes,
                    })
                }
                Err(e) => {
                    warn!("agentvfs: dax-window dirty fetch failed ({e}) — conservative ingest");
                    None
                }
            },
            _ => None,
        }
    };
    let mut stats = IngestStats {
        tracked: tracked.is_some(),
        ..Default::default()
    };
    let mut reg = scratch.lock().unwrap();
    let candidates: Vec<u64> = reg
        .iter()
        .filter(|(_, r)| match &tracked {
            Some(_) => r.dirty || r.live_write || r.defer_truncate_to.is_some(),
            None => r.dirty,
        })
        .map(|(id, _)| *id)
        .collect();
    for node_id in candidates {
        let (rec_path, defer) = {
            let r = reg.get(&node_id).ok_or_else(|| io_err(libc::EIO))?;
            (r.path.clone(), r.defer_truncate_to)
        };
        // Phase 23: the caller-side ranged-splice preconditions (spec §3) —
        // tracked ∧ v4 store ∧ airtight ∧ no fuse-side mutation ∧ no
        // deferred truncate. Any number of live writable mappings is fine:
        // window offsets are disjoint, so every dirty page resolves to
        // exactly one mapping and attribute has already shifted the spans
        // into file-offset space. Anything else stays on the whole-file
        // pass, so `ranged` is None unless ALL hold; the predecessor-
        // manifest/length checks live in ingest_scratch_node.
        let mut ranged: Option<Vec<(u64, u64)>> = None;
        if let Some(t) = &tracked {
            let pages = t.pages.get(&node_id).copied().unwrap_or(0);
            stats.dirty_pages += pages;
            let airtight = t.unattributed == 0 && t.live_nodes.contains(&node_id);
            let r = reg.get(&node_id).ok_or_else(|| io_err(libc::EIO))?;
            let should = r.fuse_dirty
                || r.defer_truncate_to.is_some()
                || pages > 0
                || (r.dirty && !airtight);
            if !should {
                // Grant-only dirt discharged by the bitmap.
                let r = reg.get_mut(&node_id).ok_or_else(|| io_err(libc::EIO))?;
                r.dirty = false;
                r.fuse_dirty = false;
                stats.skipped_clean += 1;
                continue;
            }
            if airtight
                && store.identity_v4()
                && !r.fuse_dirty
                && r.defer_truncate_to.is_none()
            {
                ranged = Some(t.spans.get(&node_id).cloned().unwrap_or_default());
            }
        }
        let outcome = ingest_scratch_node(
            wt,
            store,
            table,
            ctx,
            node_id,
            &rec_path,
            defer,
            ranged.as_deref(),
        );
        if let Err(e) = outcome {
            if tracked.is_some() {
                // The fetch cleared the window bitmap: re-arm every
                // live-write scratch so the next commit re-ingests
                // conservatively instead of trusting lost evidence.
                for r in reg.values_mut() {
                    if r.live_write {
                        r.dirty = true;
                    }
                }
            }
            return Err(e);
        }
        let (reused, rehashed) = outcome.expect("Err arm returned above");
        stats.ranged_chunks_reused += reused;
        stats.ranged_chunks_rehashed += rehashed;
        if let Some(rec) = reg.get_mut(&node_id) {
            rec.dirty = false;
            rec.fuse_dirty = false;
        }
        stats.ingested += 1;
    }
    Ok(stats)
}

/// Phase 22 stats of one scratch-ingestion pass (rides `CommitOutcome` to
/// the checkpoint verb's response).
#[derive(Clone, Copy, Debug, Default)]
pub struct IngestStats {
    /// Scratches ingested into CAS this pass.
    pub ingested: usize,
    /// Scratches the fetched window bitmap proved clean (grant-only dirt) —
    /// skipped without a read. Tracked mode only.
    pub skipped_clean: usize,
    /// The window dirty bitmap was fetched this pass (`fc_api_sock`
    /// configured and reachable). False = Phase 21 conservative mode.
    pub tracked: bool,
    /// Dirty window pages attributed to nodes (tracked mode).
    pub dirty_pages: u64,
    /// Phase 23: clean chunks whose stored hash was reused from the node's
    /// predecessor manifest by the ranged splice (no read, no hash).
    pub ranged_chunks_reused: u64,
    /// Phase 23: chunks intersecting bitmap-dirty spans, re-read and
    /// re-hashed by the ranged splice.
    pub ranged_chunks_rehashed: u64,
}
/// The Phase 21 per-node ingestion body, extracted verbatim for Phase 22:
/// hash the scratch (capped at a rollback-deferred truncate), CAS-ingest,
/// and reflect the new content into the WorkingTree entry — in place, via
/// link-group propagation, or by creating a base-only entry. A node gone
/// from the table, or a path with nowhere to ingest into, discards the
/// content POSIX-unlinked style.
///
/// Phase 23: `ranged_spans` is Some only when every caller-side ranged
/// precondition held (tracked ∧ v4 store ∧ airtight ∧ not fuse_dirty ∧ no
/// deferred truncate — see the funnel; the spans are file offsets, valid
/// for any number of live writable mappings of the node); the chunked arm
/// then tries the ranged splice before the whole-file pass and reports
/// `(chunks reused, chunks rehashed)` for the pass stats. Both arms share
/// the tree update below; its shapes are unchanged.
#[allow(clippy::too_many_arguments)] // the funnel threads every ingest input
fn ingest_scratch_node(
    wt: &WorkingTree,
    store: &ObjectStore,
    table: &InodeTable,
    ctx: &ScratchIngestCtx,
    node_id: u64,
    rec_path: &std::path::Path,
    defer: Option<u64>,
    ranged_spans: Option<&[(u64, u64)]>,
) -> io::Result<(u64, u64)> {
    let node = table.get(node_id).filter(|n| !n.deleted);
    let Some(node) = node else {
        return Ok((0, 0));
    };
    let file_len = std::fs::metadata(rec_path)?.len();
    let len = defer.unwrap_or(file_len).min(file_len);
    let file = std::fs::File::open(rec_path)?;
    // Same slicing + manifest shape as copy_up (vfs.rs copy_up).
    let (new_hash, reused, rehashed) = if len <= CHUNK_SIZE as u64 {
        let mut data = vec![0u8; len as usize];
        file.read_exact_at(&mut data, 0)?;
        (store.write_blob(&data).map_err(map_cas)?, 0, 0)
    } else if let Some(spans) = ranged_spans {
        match ranged_splice(wt, store, &file, &node.path, len, spans)? {
            Some(spliced) => spliced,
            // Shape the splice declines (no chunked predecessor, length
            // changed) — the whole-file pass below is the fallback.
            None => {
                let h = ingest_scratch_whole_file(store, &file, len)?;
                (h, 0, 0)
            }
        }
    } else {
        let h = ingest_scratch_whole_file(store, &file, len)?;
        (h, 0, 0)
    };
    match wt.try_lookup_raw(&node.path)? {
        Some(e) if e.kind == EntryKind::Blob => {
            // Identity check: the entry must still name THIS file —
            // a recycled path's entry belongs to another file.
            let matches = match &node.key {
                NodeKey::Overlay(id) | NodeKey::OverlayShared(id) => {
                    read_inode_id(store, &e).map_err(map_cas)?.as_ref() == Some(id)
                }
                NodeKey::Base(_) => false,
            };
            if matches && e.hash != new_hash {
                // Propagates to every hardlink-group member when the
                // entry carries the shared marker (the scratch is
                // shared per §10); a plain entry updates in place. A
                // path racing an unlink vanishes between lookup and
                // update — the content is discarded, as below.
                match update_link_group(wt, store, &node.path, new_hash) {
                    Ok(_) | Err(CasError::InvalidInput(_)) => {}
                    Err(e) => return Err(map_cas(e)),
                }
            }
        }
        // A whiteout (the target tree deletes the path), a
        // non-blob entry, or an entry whose id names another file:
        // nowhere to ingest into — the content is discarded,
        // POSIX-unlinked style.
        Some(_) => {}
        None => {
            // No overlay entry: a rollback took the path back to a
            // base-only root — CREATE the entry from the scratch
            // content (copy_up attr shape), or the write is
            // silently dropped at this commit. None when the base
            // no longer resolves to a regular file (discarded).
            if let Some(e) = base_entry_for_scratch(ctx, store, &node, new_hash)? {
                wt.upsert(&node.path, e);
                ensure_ancestors_in(ctx, wt, store, table, &node.path)?;
            }
        }
    }
    Ok((reused, rehashed))
}

/// The whole-file chunked pass of `ingest_scratch_node` (Phase 21 shape):
/// stream the scratch in CHUNK_SIZE slices, one `write_chunk` per slice,
/// manifest keyed by the store's mode (legacy stream hash on v3, the
/// manifest-body hash on v4 — `manifest_identity`). Phase 25: pub(crate)
/// for the block-mode harvest (upper files past CHUNK_SIZE chunk
/// identically — copy_up-slice parity).
pub(crate) fn ingest_scratch_whole_file(store: &ObjectStore, file: &std::fs::File, len: u64) -> io::Result<Hash> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"blob");
    hasher.update(&len.to_le_bytes());
    let mut chunk_hashes = Vec::with_capacity(len.div_ceil(CHUNK_SIZE as u64) as usize);
    let mut off = 0u64;
    while off < len {
        let n = std::cmp::min(CHUNK_SIZE as u64, len - off) as usize;
        let mut buf = vec![0u8; n];
        file.read_exact_at(&mut buf, off)?;
        hasher.update(&buf);
        chunk_hashes.push(store.write_chunk(&buf).map_err(map_cas)?);
        off += n as u64;
    }
    let legacy = Hash(*hasher.finalize().as_bytes());
    let identity = store.manifest_identity(len, &chunk_hashes, legacy);
    store
        .write_manifest(len, &chunk_hashes, &identity)
        .map_err(map_cas)?;
    Ok(identity)
}

/// Phase 23 ranged splice: reuse the clean chunks' hashes from the node's
/// predecessor manifest and re-read/re-hash only the chunks intersecting
/// the bitmap-dirty `spans` (scratch-file offsets). Returns None when the
/// shape is not splicable — no tree entry, entry not a chunked manifest
/// (miss on the `bman` record), or the length changed — and the caller
/// runs the whole-file pass. Reusing a predecessor hash without an
/// existence probe is the Phase 8.5 Inherited-chunk invariant minus its
/// cross-store probe: the manifest is reachable from this branch's own
/// committed tree, so its chunk records are in this store (or its parent
/// chain); a restore/adopt edge that resolves the manifest but lacks a
/// chunk is Corrupt at read time either way — the splice does not widen
/// that window (chunks precede their manifest in append order).
fn ranged_splice(
    wt: &WorkingTree,
    store: &ObjectStore,
    file: &std::fs::File,
    path: &[u8],
    len: u64,
    spans: &[(u64, u64)],
) -> io::Result<Option<(Hash, u64, u64)>> {
    let pred = match wt.try_lookup_raw(path)? {
        Some(e) if e.kind == EntryKind::Blob => e.hash,
        _ => return Ok(None),
    };
    let view = match store.open_blob(&pred) {
        Ok(v) => v,
        Err(CasError::Missing(_)) => return Ok(None),
        Err(e) => return Err(map_cas(e)),
    };
    let pred_chunks = match view.chunks {
        // Length unchanged is part of the splice contract: an append or a
        // (non-deferred) truncate re-hashes from the first changed chunk —
        // the whole-file pass, which is exactly the fallback here.
        Some(c) if view.payload_size == len => c,
        _ => return Ok(None),
    };
    let mut chunk_hashes = Vec::with_capacity(pred_chunks.len());
    let (mut reused, mut rehashed) = (0u64, 0u64);
    for (i, h) in pred_chunks.iter().enumerate() {
        let cstart = i as u64 * CHUNK_SIZE as u64;
        let clen = std::cmp::min(CHUNK_SIZE as u64, len - cstart);
        let dirty = spans
            .iter()
            .any(|(off, sl)| *off < cstart + clen && cstart < *off + *sl);
        let ch = if dirty {
            let mut buf = vec![0u8; clen as usize];
            file.read_exact_at(&mut buf, cstart)?;
            rehashed += 1;
            store.write_chunk(&buf).map_err(map_cas)?
        } else {
            reused += 1;
            *h
        };
        chunk_hashes.push(ch);
    }
    // v4-only arm (the caller checked): the spliced chunk list IS the
    // identity — no content pass.
    let identity = store.manifest_identity(len, &chunk_hashes, ZERO_HASH);
    store
        .write_manifest(len, &chunk_hashes, &identity)
        .map_err(map_cas)?;
    Ok(Some((identity, reused, rehashed)))
}

impl CheckpointHandle {
    /// Tier 3 — Committed: serialize the WorkingTree (v2) and advance the
    /// branch ref — one `write_ref` call, the pack engine's atomic durable
    /// boundary (data fsync → head record → meta fsync). Atomic with respect
    /// to filesystem mutation: the serialization reads a single locked
    /// snapshot of the tree, so a write lands entirely before or entirely
    /// after the checkpoint. Serialized with the Phase 5 control verbs by
    /// the control mutex. Returns the new root hash and the number of tree
    /// objects written (for the checkpoint log line). Phase 21: dirty DAX
    /// scratches are ingested into CAS first (same control-mutex hold), so
    /// guest window writes cross the Tier-3 boundary with everything else.
    /// Phase 22: with `fc_api_sock` configured the ingestion is exact
    /// (window-bitmap skip/ingest decisions, stats in the outcome).
    /// Phase 25: in block mode the paused VM's upper image is harvested
    /// into the working tree first (same control-mutex hold), so guest
    /// block writes cross the Tier-3 boundary with everything else; the
    /// outcome carries the harvest counters.
    pub fn commit(&self) -> io::Result<CommitOutcome> {
        let control = self.control.lock().expect("control mutex poisoned");
        // Phase 57 ordering guard (next-commit site): a pending capture
        // (the async-harvest knob's CAPTURED watermark) lands first,
        // synchronously — identical cost to today at this boundary, and
        // the tree-mutating verbs never interleave with an unlanded
        // capture.
        if let Some(b) = &self.block {
            if b.has_pending_capture() {
                self.land_locked(&control.branch)?;
            }
        }
        self.commit_locked(&control.branch)
    }

    /// Phase 57 capture half of the async-harvest checkpoint verb: metadata
    /// check + the freeze-point sparse copy of the live upper, NOTHING
    /// else. In-verb by design (the adapter holds the pause+freeze window);
    /// the outcome is a CAPTURED watermark — durable-as-a-copy (on the
    /// images_dir device; tmpfs-class when the p59c block `capture_dir`
    /// knob relocates it), CAS not advanced, no ref moved. Latest-only: a
    /// previous unlanded capture is force-landed here (capture k+1 must
    /// never overwrite an unlanded k). InvalidInput on the fs arm (async
    /// harvest is block-arm only).
    pub fn capture(&self) -> io::Result<crate::image_builder::CaptureReceipt> {
        let control = self.control.lock().expect("control mutex poisoned");
        let Some(b) = &self.block else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: capture on a non-block mount (async harvest is block-arm only)",
            ));
        };
        if b.has_pending_capture() {
            self.land_locked(&control.branch)?;
        }
        b.capture_upper()
    }

    /// Phase 57 land half: parse + apply + serialize + commit publication +
    /// `finish_checkpoint` for the pending capture — the post-verb
    /// completion while the guest runs (the adapter's post_verb land
    /// trigger, or any force-land site). Returns the checkpoint-shaped
    /// outcome; the harvest counters (copy_ms threaded from the capture)
    /// arrive HERE, not at capture time. NotFound with nothing pending —
    /// never fabricate a LANDED watermark.
    pub fn land(&self) -> io::Result<CommitOutcome> {
        let control = self.control.lock().expect("control mutex poisoned");
        let Some(b) = &self.block else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: land on a non-block mount (async harvest is block-arm only)",
            ));
        };
        if !b.has_pending_capture() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "agentvfs: no pending capture to land — it already landed, or the \
                 daemon restarted before land (crash-in-CAPTURED: the checkpoint \
                 never existed; see the .copy-* discard in the daemon log)",
            ));
        }
        self.land_locked(&control.branch)
    }

    /// `commit` minus the force-land guard: the sync harvest + tail, under
    /// an already-held control mutex.
    fn commit_locked(&self, branch: &str) -> io::Result<CommitOutcome> {
        // Phase 25 block mode: harvest the paused VM's upper image into the
        // working tree BEFORE serializing (the adapter pauses the VM around
        // the verb — an unpaused upper would be a torn copy). The harvest
        // mutates the working tree inside the same control-mutex hold as
        // the serialization, preserving the commit's atomicity contract.
        let harvest = match &self.block {
            Some(b) => Some(b.harvest_checkpoint(
                &self.wt,
                &self.store,
                &self.table,
                &self.ingest_ctx,
            )?),
            None => None,
        };
        self.commit_tail(branch, harvest, true)
    }

    /// Phase 57: the checkpoint pipeline's OWN internal commit — the
    /// vhost `SET_DEVICE_STATE_FD` save inside FC's synchronous
    /// `snapshot/create` (`agentvfs_device_state_save`), which runs in the
    /// adapter's pause window right after `/block/capture`. It is NOT a
    /// racing boundary; it is the event whose ref becomes the split's
    /// `--fs-root` pairing under the prior-root watermark scheme — so it
    /// COEXISTS with the pending capture instead of force-landing it:
    /// with a capture pending it harvests nothing (the capture owns the
    /// harvest; landing here would put the whole land back inside the
    /// pause — the p57-val deterministic failure), names nothing
    /// (`finish_checkpoint` would rename the pending `.copy-*` by a root
    /// that does not exist yet), and serializes the working tree AS IT
    /// STANDS — content-identical to the ref the last tree-mutating verb
    /// left (a land's root, OR a rollback swap's target root: across a
    /// rollback the tree is NOT unchanged since the last land — the
    /// p57-val2 lesson), so publishing the same tree reuses the standing commit and this
    /// standing ref is the fact the adapter's PRE-PAUSE pairing check
    /// reads against its re-based tracker. With nothing pending it is
    /// exactly `commit` (the knob-off block arm's second, idempotent
    /// in-create harvest — today's behavior — and the fs arm's only
    /// commit shape, byte-identical).
    pub fn commit_internal(&self) -> io::Result<CommitOutcome> {
        let control = self.control.lock().expect("control mutex poisoned");
        let pending = self
            .block
            .as_ref()
            .map(|b| b.has_pending_capture())
            .unwrap_or(false);
        if pending {
            return self.commit_tail(&control.branch, None, false);
        }
        self.commit_locked(&control.branch)
    }

    /// Serialize the filesystem half of a runtime checkpoint without moving
    /// the branch ref. The caller captures and lands memory against the
    /// returned tree, then calls `publish_runtime_checkpoint`.
    pub fn prepare_runtime_checkpoint(&self) -> io::Result<PreparedRuntimeCheckpoint> {
        let control = self.control.lock().expect("control mutex poisoned");
        if let Some(b) = &self.block {
            if b.has_pending_capture() {
                self.land_locked(&control.branch)?;
            }
        }
        let harvest = match &self.block {
            Some(b) => Some(b.harvest_checkpoint(
                &self.wt,
                &self.store,
                &self.table,
                &self.ingest_ctx,
            )?),
            None => None,
        };
        let ingest = ingest_dirty_dax_scratches(
            &self.wt,
            &self.store,
            &self.table,
            &self.dax_scratch,
            &self.ingest_ctx,
            &self.dax_maps,
            self.fc_api_sock.as_deref(),
        )?;
        let mut written = Vec::new();
        let tree = serialize_working_tree_v2(&self.wt, &self.store, &mut written, None)
            .map_err(map_cas)?;
        let expected_old = self.store.read_ref(&control.branch).map_err(map_cas)?;
        Ok(PreparedRuntimeCheckpoint {
            branch: control.branch.clone(),
            tree,
            expected_old,
            objects: written.len(),
            ingest,
            harvest,
        })
    }

    /// Publish a previously serialized tree with its exact landed manifest.
    /// The repository verifies the full memory closure and the fs_root
    /// pairing, fsyncs memory, then performs the expected-old CAS.
    pub fn publish_runtime_checkpoint(
        &self,
        prepared: &PreparedRuntimeCheckpoint,
        manifest: Hash,
        compat: &crate::commit::RuntimeCompat,
        provenance: &crate::repository::CommitProvenance,
    ) -> io::Result<CommitOutcome> {
        {
            let control = self.control.lock().expect("control mutex poisoned");
            if control.branch != prepared.branch {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!(
                        "agentvfs: runtime checkpoint prepared on '{}' but mounted branch is '{}'",
                        prepared.branch, control.branch
                    ),
                ));
            }
        }
        let published = crate::repository::Repository::from_arc(self.store.clone())
            .publish_runtime_checkpoint(
                &prepared.branch,
                prepared.tree,
                prepared.expected_old,
                manifest,
                compat,
                provenance,
            )?;
        if let Some(b) = &self.block {
            b.finish_checkpoint(&published.root)?;
        }
        Ok(CommitOutcome {
            root: published.root,
            commit: published.commit,
            objects: prepared.objects,
            ingest: prepared.ingest,
            harvest: prepared.harvest,
        })
    }

    /// The commit/land shared tail (the sync path and the async land reach
    /// it from the same inputs, so the roots are byte-identical by
    /// construction). `finish == false` skips the block-arm triple naming
    /// (`finish_checkpoint`) — the internal-commit-with-pending shape,
    /// where the pending copy belongs to the deferred land and its root
    /// does not exist yet.
    fn commit_tail(
        &self,
        branch: &str,
        harvest: Option<crate::upper_harvest::HarvestStats>,
        finish: bool,
    ) -> io::Result<CommitOutcome> {
        let ingest = ingest_dirty_dax_scratches(
            &self.wt,
            &self.store,
            &self.table,
            &self.dax_scratch,
            &self.ingest_ctx,
            &self.dax_maps,
            self.fc_api_sock.as_deref(),
        )?;
        let no_dax_scratch = self.dax_scratch.lock().unwrap().is_empty();
        if harvest.is_none() && no_dax_scratch && !self.wt.has_pending_delta() {
            if let Some(root) = self.wt.base_root() {
                let current = self.store.read_ref(branch).map_err(map_cas)?;
                let unchanged = match current {
                    Some(target) => {
                        self.store.tree_root_for_ref(&target).map_err(map_cas)? == root
                    }
                    None => false,
                };
                if unchanged {
                    let published = publish_tree_commit(&self.store, branch, root)?;
                    return Ok(CommitOutcome {
                        root: published.root,
                        commit: published.commit,
                        objects: 0,
                        ingest,
                        harvest,
                    });
                }
            }
        }
        let mut written = Vec::new();
        let root = serialize_working_tree_v2(&self.wt, &self.store, &mut written, None)
            .map_err(map_cas)?;
        let published = publish_tree_commit(&self.store, branch, root)?;
        if finish {
            if let Some(b) = &self.block {
                // Names the upper copy by the new root (the state triple's
                // third leg) and kicks the async image builder (the p61
                // `lazy_build` knob suppresses that kick; the synchronous
                // ensure-image path is the standing floor either way). A
                // failure here fails the verb loudly; the ref has advanced,
                // the tree is committed, and the next checkpoint re-harvests
                // idempotently.
                b.finish_checkpoint(&published.root)?;
            }
        }
        Ok(CommitOutcome {
            root: published.root,
            commit: published.commit,
            objects: written.len(),
            ingest,
            harvest,
        })
    }

    /// The land proper (pending capture -> parse/apply -> commit tail),
    /// under an already-held control mutex. Shared by the land verb, the
    /// capture verb's latest-only guard, and every force-land site.
    fn land_locked(&self, branch: &str) -> io::Result<CommitOutcome> {
        let Some(b) = &self.block else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: land on a non-block mount",
            ));
        };
        let harvest = b.land_harvest(&self.wt, &self.store, &self.table, &self.ingest_ctx)?;
        let seq = b.pending_capture_seq();
        let out = self.commit_tail(branch, Some(harvest), true);
        match &out {
            Ok(o) => {
                if let Some(seq) = seq {
                    log::info!(
                        "agentvfs block: landed capture #{} -> {}",
                        seq,
                        hash_to_hex(&o.root)
                    );
                    // Phase 57 round-3: the completed-land disambiguator a
                    // transport-failed land's probe reads (see
                    // `BlockShared::last_landed`).
                    b.record_landed(seq, &o.root);
                }
            }
            Err(_) => {
                if let Some(seq) = seq {
                    log::warn!("agentvfs block: capture #{} land failed", seq);
                }
            }
        }
        out
    }

    /// The branch ref this handle currently advances.
    pub fn branch(&self) -> String {
        self.control
            .lock()
            .expect("control mutex poisoned")
            .branch
            .clone()
    }

    // -- WorkspaceSession support (sandbox fs arm; see SandboxSession) ----

    /// The sandbox-arm prepare: under the control mutex, follow the
    /// existing checkpoint discipline (force-land a pending block capture,
    /// ingest dirty DAX scratches), serialize the working tree, and durably
    /// record the publication intent BEFORE any CAS. The intent's base is
    /// the ref read here, so publish later CASes from exactly this head.
    pub fn prepare_publication(
        &self,
        session_id: &str,
        provenance: &crate::repository::CommitProvenance,
        edit_ops: &[crate::commit::EditOp],
    ) -> io::Result<crate::session_state::PublishIntent> {
        let control = self.control.lock().expect("control mutex poisoned");
        if let Some(b) = &self.block {
            if b.has_pending_capture() {
                self.land_locked(&control.branch)?;
            }
        }
        ingest_dirty_dax_scratches(
            &self.wt,
            &self.store,
            &self.table,
            &self.dax_scratch,
            &self.ingest_ctx,
            &self.dax_maps,
            self.fc_api_sock.as_deref(),
        )?;
        let mut written = Vec::new();
        let tree = serialize_working_tree_v2(&self.wt, &self.store, &mut written, None)
            .map_err(map_cas)?;
        let expected = self
            .store
            .read_ref(&control.branch)
            .map_err(map_cas)?;
        crate::workspace_session::prepare_intent(
            &self.store,
            crate::workspace_session::PrepareInputs {
                session_id,
                branch: &control.branch,
                operation_id: format!(
                    "{session_id}:{}:{}",
                    control.branch,
                    hash_to_hex(&tree)
                ),
                base: expected,
                tree,
                provenance,
                edit_ops,
            },
        )
    }

    /// The sandbox-arm publish: the expected-old CAS under the control
    /// mutex, nothing else. The mounted view is never rebuilt here.
    pub fn publish_prepared(
        &self,
        intent: &crate::session_state::PublishIntent,
    ) -> io::Result<crate::workspace_session::PublishOutcome> {
        let _control = self.control.lock().expect("control mutex poisoned");
        crate::workspace_session::publish_intent_core(&self.store, intent)
    }

    /// The sandbox-arm adopt. The clean fs arm does NOT rebuild the view it
    /// just published — the view already serializes to exactly the prepared
    /// tree, so adoption is content verification plus record cleanup. A
    /// view at the interrupted-restart shape (nothing beyond {base,
    /// prepared tree} per path — e.g. the daemon restarted and remounted
    /// from the base before adopting) IS rebuilt from the published head:
    /// the rebuild provably restores exactly the prepared content. A view
    /// with newer guest writes is NEVER rebuilt (that would discard writes
    /// that exist nowhere else) and is reported NeedsRecovery; the owner
    /// re-prepares (the next round checkpoints the newer content) or
    /// aborts.
    pub fn adopt_prepared(
        &self,
        outcome: &crate::workspace_session::PublishOutcome,
    ) -> io::Result<crate::workspace_session::AdoptOutcome> {
        use crate::workspace_session::{settle_superseded_published_intents, AdoptOutcome};
        let (intent, commit) = crate::workspace_session::require_published(outcome)?;
        let control = self.control.lock().expect("control mutex poisoned");
        if self.store.read_ref(&control.branch).map_err(map_cas)? != Some(commit) {
            return Ok(AdoptOutcome::AlreadyAdopted { head: commit });
        }
        let mut written = Vec::new();
        let view_root = serialize_working_tree_v2(&self.wt, &self.store, &mut written, None)
            .map_err(map_cas)?;
        let mut lossless = view_root == intent.tree;
        if !lossless {
            let view = crate::tree_delta::try_overlay_map(&self.wt)?;
            lossless = crate::workspace_session::view_rebuild_is_lossless(
                &self.store,
                intent.base,
                intent.tree,
                &view,
            )?;
        }
        if !lossless {
            return Ok(AdoptOutcome::NeedsRecovery {
                reason: format!(
                    "agentvfs: mounted view moved past the prepared tree of intent {}; \
                     the newer guest writes are preserved in the view — prepare again \
                     to checkpoint them, or abort the intent",
                    hash_to_hex(&intent.id)
                ),
            });
        }
        if view_root != intent.tree {
            // Interrupted mount: rebuild the view to the published content
            // (proven lossless above).
            rebuild_working_tree(&intent.tree, &self.store, &self.wt).map_err(map_cas)?;
        }
        let deleted = match self.store.read_publish_intent(&intent.id) {
            Ok(_) => self
                .store
                .delete_publish_intent(&intent.id)
                .map_err(map_cas)?,
            Err(error) if crate::workspace_session::intent_record_missing(&error) => false,
            Err(error) => return Err(map_cas(error)),
        };
        settle_superseded_published_intents(
            &self.store,
            &intent.session_id,
            &intent.branch,
            &intent.id,
        )?;
        if deleted {
            Ok(AdoptOutcome::Adopted { head: commit })
        } else {
            Ok(AdoptOutcome::AlreadyAdopted { head: commit })
        }
    }

    /// Drift check for recover: the view must serialize to the prepared
    /// tree, or hold nothing beyond {base, prepared tree} (the lossless
    /// interrupted-restart shape). Control-mutex hold, no publication.
    pub fn prepared_content_matches(
        &self,
        intent: &crate::session_state::PublishIntent,
    ) -> io::Result<bool> {
        let _control = self.control.lock().expect("control mutex poisoned");
        let mut written = Vec::new();
        let view_root = serialize_working_tree_v2(&self.wt, &self.store, &mut written, None)
            .map_err(map_cas)?;
        if view_root == intent.tree {
            return Ok(true);
        }
        let view = crate::tree_delta::try_overlay_map(&self.wt)?;
        crate::workspace_session::view_rebuild_is_lossless(
            &self.store,
            intent.base,
            intent.tree,
            &view,
        )
    }

    /// Abort one durable intent (unpublished only — recover settles
    /// published ones). Any session on this store may settle a dangling
    /// foreign intent this way.
    pub fn abort_publication(&self, intent_id: &Hash) -> io::Result<bool> {
        let _control = self.control.lock().expect("control mutex poisoned");
        let intent = match self.store.read_publish_intent(intent_id) {
            Ok(intent) => intent,
            Err(error) if crate::workspace_session::intent_record_missing(&error) => {
                return Ok(false)
            }
            Err(error) => return Err(map_cas(error)),
        };
        if intent.published {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "agentvfs: intent {} is already published; recover() settles it",
                    hash_to_hex(intent_id)
                ),
            ));
        }
        self.store.delete_publish_intent(intent_id).map_err(map_cas)
    }

    /// Whether this handle carries a block-mode arm (capture/land).
    pub fn has_block_arm(&self) -> bool {
        self.block.is_some()
    }
}

/// [`crate::workspace_session::WorkspaceSession`] over a mounted
/// [`AgentVfs`] (the sandbox arm — fs arm here, block-capable when the
/// mount carries a block arm). Runs entirely without a VMM: the session
/// verbs drive the same control mutex and capture/land discipline the
/// in-guest daemon uses, so tests exercise them by constructing the mount
/// directly.
///
/// Publication discipline: `prepare` follows the checkpoint pipeline
/// (force-land pending captures, ingest dirty scratches, serialize) and
/// records the intent; `publish` is the expected-old CAS; `adopt` on the
/// clean fs arm does NOT rebuild the view it just published — a view that
/// moved past the prepared tree is reported NeedsRecovery instead, because
/// rebuilding it would discard guest writes that exist nowhere else.
pub struct SandboxSession {
    fs: Arc<AgentVfs>,
    handle: CheckpointHandle,
    session_id: String,
}

impl SandboxSession {
    pub fn new(fs: Arc<AgentVfs>, session_id: impl Into<String>) -> Self {
        let handle = fs.checkpoint_handle();
        Self {
            fs,
            handle,
            session_id: session_id.into(),
        }
    }

    /// The mounted view this session publishes through.
    pub fn mount(&self) -> &AgentVfs {
        &self.fs
    }

    /// The checkpoint handle the session verbs run through.
    pub fn handle(&self) -> &CheckpointHandle {
        &self.handle
    }
}

impl crate::workspace_session::WorkspaceSession for SandboxSession {
    fn identity(&self) -> crate::workspace_session::SessionIdentity {
        crate::workspace_session::SessionIdentity {
            session_id: self.session_id.clone(),
            branch: self.handle.branch(),
            deployment: crate::workspace_session::SessionDeployment::SandboxMount,
        }
    }

    fn capabilities(&self) -> crate::workspace_session::WorkspaceSessionCapabilities {
        crate::workspace_session::WorkspaceSessionCapabilities {
            directory_harvest: false,
            mounted_view: true,
            block_capture: self.handle.has_block_arm(),
            runtime_snapshot: true,
            dirty_scope: crate::workspace_session::DirtyScope::OverlayOnly,
        }
    }

    /// Overlay-only by contract: guest surface writes are invisible until a
    /// flush/checkpoint boundary, so `surface_dirty` is honestly `None`
    /// rather than a guess, and the mount is never "stale" (it publishes
    /// its view through the CAS; last-writer-wins is the checkpoint
    /// machine's own semantics).
    fn status(&self) -> io::Result<crate::workspace_session::SessionStatus> {
        use crate::workspace_session::{
            session_intents, DirtyScope, SessionDeployment, SessionIdentity, SessionStatus,
            WorkspaceSessionCapabilities,
        };
        let store = &self.handle.store;
        let branch = self.handle.branch();
        let head = store.read_ref(&branch).map_err(map_cas)?;
        Ok(SessionStatus {
            identity: SessionIdentity {
                session_id: self.session_id.clone(),
                branch: branch.clone(),
                deployment: SessionDeployment::SandboxMount,
            },
            head,
            overlay_dirty: self.fs.overlay_dirty(),
            surface_dirty: None,
            stale: false,
            active_intents: session_intents(store, &self.session_id, &branch)?,
            capabilities: WorkspaceSessionCapabilities {
                directory_harvest: false,
                mounted_view: true,
                block_capture: self.handle.has_block_arm(),
                runtime_snapshot: true,
                dirty_scope: DirtyScope::OverlayOnly,
            },
        })
    }

    fn live_diff(&self) -> io::Result<Vec<crate::tree_delta::DeltaOp>> {
        self.fs.live_diff()
    }

    fn committed_diff(
        &self,
        from: &Hash,
        to: &Hash,
    ) -> io::Result<Vec<crate::tree_delta::DeltaOp>> {
        self.fs.committed_diff(from, to)
    }

    /// Flush staged guest writes into the working-tree view (the quiesce
    /// half of the checkpoint boundary; ingestion happens in prepare).
    fn sync_surface(&self) -> io::Result<()> {
        self.fs.flush_all_dirty().map(|_| ())
    }

    fn prepare_with_edit_ops(
        &self,
        provenance: &crate::repository::CommitProvenance,
        edit_ops: &[crate::commit::EditOp],
    ) -> io::Result<crate::session_state::PublishIntent> {
        self.handle
            .prepare_publication(&self.session_id, provenance, edit_ops)
    }

    fn publish(
        &self,
        intent: &crate::session_state::PublishIntent,
    ) -> io::Result<crate::workspace_session::PublishOutcome> {
        self.handle.publish_prepared(intent)
    }

    fn adopt(
        &self,
        outcome: &crate::workspace_session::PublishOutcome,
    ) -> io::Result<crate::workspace_session::AdoptOutcome> {
        self.handle.adopt_prepared(outcome)
    }

    fn recover(&self) -> io::Result<crate::workspace_session::RecoveryReport> {
        crate::workspace_session::session_recover(self, &self.handle.store)
    }

    fn refresh_view(&self) -> io::Result<()> {
        // The mount is its own publication authority: it never sits behind
        // the ref, so there is nothing to resolve. An external ref move is
        // simply overwritten by the next checkpoint CAS (last-writer-wins).
        Ok(())
    }

    fn abort(&self, intent_id: &Hash) -> io::Result<bool> {
        self.handle.abort_publication(intent_id)
    }

    fn prepared_content_current(
        &self,
        intent: &crate::session_state::PublishIntent,
    ) -> io::Result<bool> {
        self.handle.prepared_content_matches(intent)
    }
}

/// The auto-checkpoint thread handle (checkpoint_interval_secs > 0 only).
/// Stopped — idempotently — by `destroy()` and by Drop. Also the 17-F2
/// flusher's handle shape (same stop/join pair).
struct CheckpointThread {    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

/// 17-F2 flusher loop: fsync the pack every `interval` while anything is
/// pending (the pending-empty fast path keeps an idle interval free). The
/// flusher appends no records — it cannot perturb the Phase 6 save drain —
/// and Tier-3 commits never wait on it (`write_ref` self-syncs). A failed
/// flush logs and retries next interval; the ops it covers already
/// returned (that is the deferred contract, not an error path).
fn defer_flush_loop(store: Arc<ObjectStore>, interval: Duration, stop: Arc<AtomicBool>) {
    loop {
        let mut waited = Duration::ZERO;
        while waited < interval {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let slice = (interval - waited).min(Duration::from_millis(20));
            std::thread::sleep(slice);
            waited += slice;
        }
        let pending: Vec<Hash> = store.pending_snapshot().into_iter().collect();
        if !pending.is_empty() {
            if let Err(e) = store.fsync_pending(&pending) {
                eprintln!("agentvfs: deferred tier-2 flush failed: {e}");
            }
        }
    }
}

/// Auto-checkpoint loop: commit once per `interval`, sleeping in ≤100 ms
/// slices so `stop` (destroy/drop) is honored promptly. The log line keeps
/// the exact contract shape the guest-log greps match:
/// `agentvfs checkpoint branch=<b> root=<hash> objects=<n>`.
fn checkpoint_loop(handle: CheckpointHandle, interval: Duration, stop: Arc<AtomicBool>) {
    loop {
        let mut waited = Duration::ZERO;
        while waited < interval {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let slice = (interval - waited).min(Duration::from_millis(100));
            std::thread::sleep(slice);
            waited += slice;
        }
        match handle.commit() {
            Ok(outcome) => eprintln!(
                "agentvfs checkpoint branch={} root={} objects={}",
                handle.branch(),
                hash_to_hex(&outcome.root),
                outcome.objects
            ),
            Err(e) => eprintln!("agentvfs: auto-checkpoint failed: {e}"),
        }
    }
}

/// p120: the ATTR_UPDATE coalescer. One buffer entry per parent dir —
/// the LATEST wire attr wins (a write storm into one dir is one update
/// per flush window, p120 spec §2 coalescing). Offers are one mutex
/// insert; the flusher (or the offering mutator at the cap) drains the
/// whole map into ONE batch through `notify_push`. The condvar is the
/// stop path's prompt wakeup and the test hook's deterministic flush
/// trigger — offers never notify it (that would collapse the coalescing
/// window to zero; the 2 ms tick IS the window).
struct AttrCoalescer {
    /// parent nodeid → (latest wire attr, the TTL seconds the refreshed
    /// cache entry should carry). The TTL rides along per entry (it is a
    /// per-mount constant in practice — offers are live-gated, so every
    /// offer carries the lifted backstop) so the batch build stays
    /// transport-free.
    buf: Mutex<BTreeMap<u64, (Attr, u64)>>,
    cv: std::sync::Condvar,
}

impl Default for AttrCoalescer {
    fn default() -> Self {
        AttrCoalescer {
            buf: Mutex::new(BTreeMap::new()),
            cv: std::sync::Condvar::new(),
        }
    }
}

impl AttrCoalescer {
    /// Insert/refresh one parent's attr (latest wins). Returns whether
    /// the buffer reached the distinct-parent bound (the caller's lazy
    /// flush trigger).
    fn offer(&self, parent: u64, attr: Attr, ttl_secs: u64) -> bool {
        let mut buf = self.buf.lock().expect("attr coalescer mutex poisoned");
        buf.insert(parent, (attr, ttl_secs));
        buf.len() >= NOTIFY_ATTR_CAP
    }

    /// Drain the buffer into one batch (latest attr per parent, in
    /// nodeid order). None when nothing is buffered. Records the
    /// flushed-records gauge, so every flush path counts identically.
    fn take_batch(&self) -> Option<crate::notify::NotifyBatch> {
        let mut buf = self.buf.lock().expect("attr coalescer mutex poisoned");
        if buf.is_empty() {
            return None;
        }
        let mut batch = crate::notify::NotifyBatch::new();
        for (nodeid, (attr, ttl_secs)) in std::mem::take(&mut *buf) {
            batch.push_attr_update(nodeid, attr, ttl_secs);
        }
        crate::census::stage_bytes(
            crate::census::Stage::NotifyAttrUpdates,
            batch.records().len() as u64,
        );
        Some(batch)
    }

    /// Wake the flusher immediately (stop path, test hook). Offers never
    /// call this — see the type doc.
    fn kick(&self) {
        self.cv.notify_all();
    }

    /// The flusher's wait: condvar sleep bounded by the flush cadence.
    fn wait(&self, cadence: Duration) {
        let buf = self.buf.lock().expect("attr coalescer mutex poisoned");
        let _ = self
            .cv
            .wait_timeout(buf, cadence)
            .expect("attr coalescer condvar poisoned");
    }
}

/// p120 coalescer flusher loop: every `cadence` (and on any kick), drain
/// the buffer into one ATTR_UPDATE batch and push it through the sink
/// captured at spawn (the sink is guaranteed installed while the live
/// flag arms offers — see `ensure_attr_flusher`). One batch per drain,
/// never one per offer; the p118 pending-queue machinery behind the sink
/// absorbs bursts (its 64-cap overflow coalesces to INVALIDATE_ALL — the
/// safety floor). A post-stop kick exits without flushing: the channel
/// is tearing down, no guest is left to deliver to.
fn attr_update_flush_loop(
    coalescer: Arc<AttrCoalescer>,
    sink: Arc<dyn crate::notify::NotifySink>,
    cadence: Duration,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        coalescer.wait(cadence);
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if let Some(batch) = coalescer.take_batch() {
            notify_push_to(Some(sink.clone()), batch);
        }
    }
}

/// The shared batch-push tail (census + sink delivery): `AgentVfs::
/// notify_push` looks the sink up fresh; the p120 attr flusher passes
/// the sink it captured at spawn. A None sink (channel never armed)
/// drops the batch — the TTL revalidation backstop covers it (spec §3).
/// p124 wire-debug gate (`AGENTVFS_P124DEBUG=1`): the tagged
/// `[P124DEBUG]` logging around the notify surface (batch build/push,
/// vendored-channel enqueue/delivery) and /tmp lookup replies. Read once;
/// a cached miss is free. Intentionally tiny and removable.
pub(crate) fn p124_debug() -> bool {
    static G: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *G.get_or_init(|| std::env::var("AGENTVFS_P124DEBUG").as_deref() == Ok("1"))
}

/// p128 wire-debug gate (`AGENTVFS_P128DEBUG=<needle>`): tagged
/// `[P128DEBUG]` logging of create/unlink outcomes for names containing
/// <needle> (empty string means the default needle "apitest"), for the
/// heredoc-visibility dig (scripts/spike/p128-heredoc-visibility.sh).
/// Off when unset; one OnceLock read per create/unlink.
pub(crate) fn p128_debug_needle() -> Option<&'static [u8]> {
    static G: std::sync::OnceLock<Option<Vec<u8>>> = std::sync::OnceLock::new();
    G.get_or_init(|| {
        std::env::var("AGENTVFS_P128DEBUG").ok().map(|v| {
            if v.is_empty() { b"apitest".to_vec() } else { v.into_bytes() }
        })
    })
    .as_deref()
}

/// The needle match helper for p128: substring test over a raw name.
pub(crate) fn p128_matches(name: &[u8]) -> bool {
    match p128_debug_needle() {
        Some(n) if !n.is_empty() => {
            name.windows(n.len()).any(|w| w == n)
        }
        _ => false,
    }
}

fn notify_push_to(
    sink: Option<Arc<dyn crate::notify::NotifySink>>,
    batch: crate::notify::NotifyBatch,
) {
    let records = batch.records().len() as u64;
    if p124_debug() {
        warn!(
            "[P124DEBUG] push batch records={} sink_installed={} records={:?}",
            records,
            sink.is_some(),
            batch.records()
        );
    }
    crate::census::stage_gauge(crate::census::Stage::NotifyBatches, 0);
    crate::census::stage_gauge(crate::census::Stage::NotifyRecords, records);
    if let Some(sink) = sink {
        sink.push(batch);
    } else if p124_debug() {
        warn!("[P124DEBUG] push batch DROPPED (no sink installed)");
    }
}

/// The Phase 3 filesystem: a writable, branchable CAS layer over an
/// immutable RAFS base. All `FileSystem` methods take `&self`; interior
/// mutability via `InodeTable` (one mutex), `WorkingTree` (its own mutex),
/// the handle table (one mutex), and the Phase 5 control mutex.
pub struct AgentVfs {
    store: Arc<ObjectStore>,
    store_root: std::path::PathBuf,
    wt: Arc<WorkingTree>,
    control: Arc<Mutex<ControlState>>,
    /// Arc-shared so `CheckpointHandle` (Phase 21) can resolve base inodes
    /// for the scratch-ingestion entry-creation path without an `AgentVfs`.
    sb: Arc<RafsSuper>,
    device: BlobDevice,
    root_rafs_ino: u64,
    /// Shared with `CheckpointHandle` (Phase 21 commit-time ingestion
    /// resolves scratch node ids to tree paths through it).
    table: Arc<InodeTable>,
    handles: Mutex<HandleTable>,
    entry_timeout: Duration,
    attr_timeout: Duration,
    /// Default atime/ctime/mtime base (RAFS inodes without timestamps,
    /// overlay entries without a stamped mtime). Atomic so Phase 6
    /// `restore_state` can install the parent's value through `&self`,
    /// keeping default times byte-identical across a fork. Arc-shared with
    /// `CheckpointHandle` (Phase 21 ingestion entry-creation).
    mount_time: Arc<AtomicU64>,
    i_uid: u32,
    i_gid: u32,
    checkpoint_thread: Mutex<Option<CheckpointThread>>,
    /// p112: the fork-child's GC-exclusion pin on the parent store. Held on
    /// the AgentVfs (not the Arc-shared store) so it releases exactly with
    /// the mount — the defer-fsync flusher's Arc<ObjectStore> must not
    /// outlive it (the p112 bring-up hang: a same-path remount blocked on
    /// the still-held pin).
    _store_pin: Option<std::fs::File>,
    /// True when virtio-fs DAX is enabled for this mount.
    dax_enabled: bool,
    /// Path prefixes that receive the per-inode DAX mark (empty = all base
    /// regular files). See `AgentVfsMountConfig::dax_prefixes`.
    dax_prefixes: Vec<String>,
    /// Exclusions inside the mark trees (deny wins). See
    /// `AgentVfsMountConfig::dax_exclude_prefixes`.
    dax_exclude_prefixes: Vec<String>,
    /// Filecache work_dir, used to open `<work_dir>/<blob_id>.blob.data` fds
    /// for DAX mappings.
    blobcache_work_dir: std::path::PathBuf,
    /// Active DAX mappings, keyed by guest window offset (one record per
    /// guest SETUPMAPPING; the 2 MiB unit split is internal). Serialized
    /// into the device-state blob so a restored daemon can re-establish the
    /// window content before the guest resumes — the DAX window is not part
    /// of the RAM image, and the guest's mapping table IS, so without the
    /// re-map a restored guest would read zeros from a fresh window.
    dax_maps: Arc<Mutex<BTreeMap<u64, DaxMapRec>>>,
    /// Serializes a clean merge-back against new DAX mappings. Read-only
    /// mappings may remain; writable mappings and dirty scratches reject the
    /// operation while this write guard prevents a new grant from racing the
    /// final clean check and tree rebuild.
    dax_merge_back: RwLock<()>,
    /// DAX mappings installed by `restore_state`, awaiting the vhost-user
    /// backend-req channel (whichever arrives last triggers the re-map —
    /// see `restore_dax_mappings`).
    pending_dax_restore: Mutex<Vec<DaxMapRec>>,
    /// Phase 21 writable DAX: per-node scratch files behind copied-up
    /// DAX-marked files, keyed by node id. Shared with `CheckpointHandle`
    /// (commit-time ingestion). Leaf lock: taken after control/identity,
    /// may nest table/WorkingTree/store reads underneath, never the
    /// reverse; `dax_maps` is never held while taking it. Empty when DAX
    /// is off.
    dax_scratch: Arc<Mutex<BTreeMap<u64, ScratchRec>>>,
    /// p124 T1: RAFS inos whose whole chunk run was already prefetched in
    /// this daemon lifetime — the once-per-file whole-run latch. Bounded by
    /// the marked-file count, never cleared (marked files are the image's
    /// read-hot set; a daemon generation sees a bounded number).
    dax_run_warmed: Mutex<HashSet<u64>>,
    /// p124 T1: whole-run prefetches fired so far (the per-mount twin of
    /// the `dax.prefetch_run` census gauge — the test hook).
    dax_run_prefetches: AtomicU64,
    /// p124 T1: `AGENTVFS_DAX_RUN_PREFETCH=1` enables the whole-run
    /// first-touch prefetch — default OFF (the p124 A/B PARK verdict).
    dax_run_prefetch_on: bool,
    /// p124 T3: (node, foffset) ranges removed by removemapping in this
    /// daemon lifetime — a setupmapping hit counts a reclaim-churn re-map
    /// (the `dax.remap` gauge; the guest-side LRU patch's sizing input).
    /// A gauge input, not state: bounded best-effort, 64k clear-on-full (a
    /// full clear only under-counts a storm).
    dax_churn: Mutex<HashSet<(u64, u64)>>,
    /// p124 T3: churn re-maps counted so far (the per-mount twin of the
    /// `dax.remap` census gauge — the test hook).
    dax_churn_remaps: AtomicU64,
    /// Phase 21: base-image context shared with `CheckpointHandle` (the
    /// ingestion entry-creation path). Holds Arc clones of `sb` and
    /// `mount_time`.
    ingest_ctx: ScratchIngestCtx,
    /// Phase 22: Firecracker API socket for the fork's
    /// `GET /vm/dax-window-dirty` verb (config `fc_api_sock`). Absent =
    /// Phase 21 conservative whole-file ingestion at commit.
    fc_api_sock: Option<std::path::PathBuf>,
    /// Phase 14 identity lock: serializes mutation critical sections
    /// (WorkingTree publish + identity-table transitions) against the
    /// revalidation pass of every resolve, so no interleaving mints a
    /// duplicate nodeid for one file (the multi-worker race; single-queue
    /// configs were serialized anyway). Lock order: identity → table →
    /// WorkingTree → ObjectStore. The control mutex (Phase 5/6) never nests
    /// with it: control-plane tree swaps are absorbed by the resolve
    /// revalidation like any other divergence.
    identity: Mutex<()>,
    /// Phase 17 opendir cache: tree epoch — bumped by `swap_tree` and
    /// `restore_state` (the wholesale tree/table swaps). A cached opendir
    /// snapshot is served only while its build-time epoch still matches.
    tree_epoch: AtomicU64,
    /// Phase 17 opendir cache: armed by `AGENTVFS_OPENDIR_CACHE=1` (opt-in;
    /// unset = bit-for-bit the uncached path, the spec's landing mode).
    opendir_cache: bool,
    /// p81: snapshot-cache hits served by the fh0/opendir read paths (the
    /// patch-instead-of-drop gauge). Runtime-only counter.
    dir_cache_hits: AtomicU64,
    /// Phase 17-F2 deferred Tier 2: 0 = synchronous (the Phase 4 contract,
    /// bit-for-bit); >0 = fsync-class ops return after the Tier-1 persist
    /// and the flusher thread covers them within <=N ms (see
    /// ENV_DEFER_FSYNC_MS).
    defer_fsync_ms: u64,
    /// The 17-F2 flusher thread (Some iff defer_fsync_ms > 0). Same
    /// stop/join shape as the checkpoint thread; stopped by destroy/drop.
    defer_flusher: Mutex<Option<CheckpointThread>>,
    /// Phase 17-A: armed by `AGENTVFS_ATTRS_MEMO` (default ON since §4bn;
    /// `=0` opts out).
    attrs_memo_on: bool,
    /// Phase 17-A: hash-keyed memo of attrs blocks (content-addressed,
    /// immutable — no invalidation). Bounded by ATTRS_MEMO_CAP,
    /// clear-on-full. Not serialized anywhere (runtime-only).
    attrs_memo: Mutex<std::collections::HashMap<Hash, std::sync::Arc<AttrsBlock>>>,
    /// Negative-dentry caching: armed by default; `AGENTVFS_NEG_ENTRY_CACHE=0`
    /// opts out (bare ENOENT on genuine misses, bit-for-bit the pre-knob
    /// behavior). Only the genuine-miss exit of `lookup` consults it — the
    /// internal probe sites ignore it and always reply bare ENOENT.
    neg_entry_cache: bool,
    /// p72 A1: armed by `AGENTVFS_NOFLUSH_RO=1` (opt-in; see
    /// ENV_NOFLUSH_RO). Consulted only at `open`'s reply.
    noflush_ro: bool,
    /// p76: armed by `AGENTVFS_NO_WRITEBACK=1` (opt-in; see
    /// ENV_NO_WRITEBACK). Consulted at `open`/`create` replies (NOFLUSH on
    /// every handle); the WRITEBACK_CACHE half sits in nydusd's
    /// `create_vfs_backend`.
    no_writeback: bool,
    /// p73 B1: armed by default; `AGENTVFS_COMPOUND_RO=0` opts out (see
    /// ENV_COMPOUND_RO). Gates the INIT advertise and the `compound_ro`
    /// serve.
    compound_ro_on: bool,
    /// DAX release-less open: knob and the guest's actual INIT offer.
    relless_ro_on: bool,
    relless_negotiated: AtomicBool,
    /// p118: armed unless `AGENTVFS_NOTIFY=0` (default ON since the p120
    /// phase-2 flip; see ENV_NOTIFY). Gates
    /// the INIT advertise and the swap paths' batch build+push.
    notify_on: bool,
    /// p125: the rollback verb's early coarse invalidation (see
    /// ENV_NOTIFY_EARLY). Gates only the verb-head push; the post-swap
    /// push + apply-ack are the unchanged p124 contract.
    notify_early_on: bool,
    /// p126: advertise the lazy-invalidation INIT bit (see
    /// ENV_NOTIFY_LAZY). Engagement needs the guest's offer too, so this
    /// is inert against every pre-p126 kernel.
    notify_lazy_on: bool,
    /// p118: the daemon-side channel endpoint (installed by the nydusd
    /// backend when its probe first sees an armed, notify-enabled mount —
    /// the DAX handler precedent for the vfs→backend direction). The
    /// swap paths push built batches through it; None = push disabled
    /// (nothing is built, nothing is sent — the TTL backstop is
    /// untouched). Leaf lock; never held across a blocking call.
    notify_sink: Mutex<Option<Arc<dyn crate::notify::NotifySink>>>,
    /// p120: the channel-liveness flag, shared with the daemon-side
    /// glue. The Arc is REPLACED at `install_notify_sink` with the
    /// flag the adapter's channel owns — it sets it TRUE at the guest's
    /// FIRST parked LISTEN (the late-but-safe arming signal:
    /// negotiation + actual use proven — a stock guest against a
    /// notify-armed daemon never parks, so never lifts) and FALSE when
    /// the channel tears down (DESTROY drain / daemon-shutdown drain) —
    /// the backstop that drops the TTL lift and the ATTR_UPDATE pushes
    /// the moment the delivery channel is gone. The reply-timeout lift
    /// is conditioned on THIS, never on the knob. Read through
    /// `notify_live()` (one short mutex hold; the flag object itself
    /// must be the caller's, hence the indirection).
    notify_live: Mutex<Arc<AtomicBool>>,
    /// p120: the ATTR_UPDATE coalescer — the parent-dir attr refreshes
    /// offered by the child-LIST mutators, deduped per parent until the
    /// flusher drains them into one batch.
    attr_updates: Arc<AttrCoalescer>,
    /// p120: the coalescer's flusher thread (Some iff spawned — lazily,
    /// on the first LIVE offer; see `ensure_attr_flusher` for why not
    /// at mount). Same stop/join shape as the defer flusher; stopped by
    /// destroy/drop.
    attr_flusher: Mutex<Option<CheckpointThread>>,
    /// p120: the flusher cadence in ms (NOTIFY_FLUSH_MS; test-only
    /// override via `set_notify_flush_ms_for_test`, same env-race
    /// rationale as every other `_for_test` setter).
    notify_flush_ms: u64,
    /// p120: LIVE attr-update offers so far (one per successful offer,
    /// pre-dedup; zero forever on a dark channel — the counting hook
    /// the dark-path test asserts through).
    attr_update_offers: AtomicU64,
    /// p123-sig2: reads served from a dirty staged sibling (the cross-fd
    /// read-your-writes divert). The census Stage gauge
    /// (`read.sibling_stage_divert`) is the process-global record; this
    /// per-mount counter is the test hook (`read_sibling_diverts_for_test`).
    read_sibling_diverts: AtomicU64,
    /// Phase 25 block-hybrid shared state (builder + harvest driver; the
    /// builder retains the mount/RAFS configs and bootstrap its views
    /// need). None on the fs arm (default).
    block: Option<Arc<crate::image_builder::BlockShared>>,
    /// The in-place rollback's batched content side-channel: assembled by
    /// `rollback_with_delta`, served synthetically at `RB_PACK_NAME` (the
    /// serving intercepts bypass the inode table and handle map — the pack
    /// is NEVER part of the WorkingTree or any commit/serialize path).
    /// None outside a delta rollback, when the delta carries no
    /// content-carrying ops, or when the verb skipped the assembly
    /// (`rollback_with_delta_opts`, `pack_rb=false` — a stale pack is
    /// withdrawn all the same). Leaf lock (see the module-docs lock order).
    rb_pack: Mutex<Option<RbPack>>,
    /// The last delta rollback's open-fd witness (see `OpenRewound`):
    /// every WRITABLE handle that rode the swap, flagged by whether its
    /// file was rewound — the kept-open-fd wholesale-resurrection risk
    /// set (the Phase 39 recorded residual). A witness, not a fix: the
    /// guest's dirty pages stay fs-arm-invisible, but the fds that can
    /// still flush them are named. Recomputed by every
    /// `rollback_with_delta`; cleared by the plain `rollback` /
    /// `branch_select`. Leaf lock.
    last_open_rewound: Mutex<Vec<OpenRewound>>,
    /// Phase 39 stale-write shrink window: node ids whose size DECREASED in
    /// the most recent tree swap (`swap_rebuild`), each with its REWOUND
    /// SIZE and backstop deadline — swap plus TWICE
    /// `max(entry_timeout, attr_timeout)` plus `SHRINK_WINDOW_SLACK`.
    /// Within the window a write offset past the staged end derives from
    /// PRE-SWAP guest state (cached i_size, a stale f_pos), never from
    /// sparse intent, and collapses to the staged end; a whole-file flush
    /// sharing the rewound prefix is reconstructed (see the write handler).
    /// The window closes ONLY on the deadline — never on evidence: the dig
    /// proved a GETATTR/LOOKUP reply does not always re-sync the guest's
    /// i_size (WEVICT via=getattr fired and the next write still arrived at
    /// the stale offset), so an evidence close can close the window while
    /// staleness is still live. The deadline is sized past the guest's
    /// worst-case revalidation (entry_timeout + one use interval of the
    /// measured writers, ~1.5 s on the 0.5 s dig ticker); writers slower
    /// than that are the recorded outer edge of the Gate-5 envelope.
    /// Cleared and re-armed by every swap; `shrink_window_active` lets the
    /// hot write path skip the map when no swap is in flight. Lock order:
    /// `control → handles → shrink_window` — the write path takes it while
    /// holding `handles` (`shrink_window_rewound`) and the swap leg takes it
    /// under `control` + `handles`; never take `handles` (or `control`)
    /// while holding it — that inversion deadlocked a rollback /
    /// branch_select swap against a concurrent write.
    shrink_window: Mutex<std::collections::HashMap<u64, (u64, std::time::Instant)>>,
    /// Cheap gate for `shrink_window_rewound` (every write): false ⟺ the
    /// map is empty, so the window check costs one relaxed atomic load per
    /// write outside swap windows.
    shrink_window_active: std::sync::atomic::AtomicBool,
    /// The no-pack rollback's live-Merkle fast path (see
    /// ENV_ROLLBACK_MERKLE — default ON, `=0`/`off`/`false` opts out;
    /// test-only override `set_rollback_merkle_for_test`). Consulted by
    /// `rollback_with_delta_opts` only when `pack_rb=false`.
    rollback_merkle_on: bool,
    /// Successful no-pack live-Merkle diffs so far — the per-mount twin of
    /// the `rb.merkle_used` census gauge, the test hook that proves the
    /// fast arm actually engaged (a census gauge is disarmed under
    /// `cargo test`).
    rb_merkle_used: AtomicU64,
    /// No-pack rollbacks that fell back to the legacy full-map arm (no
    /// snapshot, or any `sparse_delta_live` error) — the per-mount twin of
    /// the `rb.merkle_fallback` census gauge. Every fallback runs the full
    /// legacy arm; nothing is silently dropped.
    rb_merkle_fallback: AtomicU64,
    /// The INITIAL pre-swap size probe's attr_for count (the narrowed
    /// probe's engagement proof): incremented exactly where the
    /// `pre_swap_sizes` collection calls `attr_for` — never by the
    /// post-swap shrink loop or any other attr site. The live-Merkle arm
    /// probes only the sparse-changed paths ∪ staged/dirty-handle nodes;
    /// the legacy arms probe every live node (the count reads ~ the live
    /// node count there). Read through
    /// `pre_swap_size_probe_count_for_test`.
    pre_swap_size_probes: AtomicU64,
    /// Test-only injection for the narrowed probe's mid-swap race: fired
    /// by `swap_rebuild_impl` AFTER the initial pre-swap probe and BEFORE
    /// the final check (no locks held), so a test can land a FIRST write
    /// or no-handle SIZE change on an originally-unchanged path — exactly
    /// the writer the initial candidates cannot have seen. Production
    /// never installs one (one mutex-nil check per swap).
    final_probe_hook: Mutex<Option<FinalProbeHook>>,
    /// Test-only probe of the narrowed arm's identity barrier (R1): fired
    /// by `swap_rebuild_impl` INSIDE the narrowed critical section —
    /// identity acquired, rebuild imminent. rename_file/rename_dir
    /// serialize on identity (not handles), and this is exactly the window
    /// the barrier exists to close. Legacy/pack/fallback never fire it
    /// (no barrier exists there). Production never installs one.
    pre_rebuild_hook: Mutex<Option<PreRebuildHook>>,
    /// Test-only failure injection after merge ref publication, before the
    /// mounted view swap and plan deletion.
    merge_post_publish_hook: Mutex<Option<MergePostPublishHook>>,
    /// Number of immutable-base path walks, exposed for lookup-path tests.
    rafs_path_lookups: AtomicU64,
    /// p98 hazard-injection debug knob — see ENV_DEBUG_RM_HOLD_FILE. None =
    /// inert (the per-removemapping cost is one branch).
    debug_rm_hold_file: Option<std::path::PathBuf>,
    debug_rm_hold_ms: u64,
}

enum ChildKind {
    Overlay(WtEntry),
    // Phase 7.5: carries the mode from the inode `merged_children` already
    // loaded, so `dir_snapshot` does not re-load it per base child.
    Base { ino: u64, mode: u32 },
    Hidden,
}

/// Ensure every live WorkingTree entry has its Phase 14 inode identity.
/// Entries with a legacy tag-3 link-group id keep it (the decoder aliases it
/// into `inode_id`); ids shared by ≥2 live entries gain the
/// `agentvfs.shared` marker. Rewritten blocks land in the WorkingTree delta.
fn ensure_working_tree_identities(store: &ObjectStore, wt: &WorkingTree) -> io::Result<usize> {
    crate::working_tree::ensure_working_tree_identities(store, wt).map_err(map_cas)
}

/// Phase 14 store migration: a pre-v3 store (no `format` marker at the store
/// root) gets its inode ids minted wholesale at mount, before serving. The
/// marker is written after a clean walk, so later mounts skip the pass.
/// Rolling back to a PRE-migration root afterwards is unsupported (id-less
/// entries fail resolution loudly, EIO).
fn migrate_store_v3(
    store: &Arc<ObjectStore>,
    wt: &WorkingTree,
    store_root: &Path,
) -> io::Result<()> {
    let marker = store_root.join("format");
    if marker.exists() {
        return Ok(());
    }
    let migrated = ensure_working_tree_identities(store, wt)?;
    if migrated > 0 {
        eprintln!("agentvfs: store migration to format v3: {migrated} entries received inode ids");
    }
    std::fs::write(&marker, b"3\n")?;
    Ok(())
}

/// Outcome of one `dir_snapshot` probe child (Phase 14): the identity data
/// derived unlocked (attrs blocks already read), so the locked pass only
/// re-walks map entries and allocates.
enum DirProbe {
    Overlay {
        e: WtEntry,
        key: NodeKey,
        rafs_path: Vec<u8>,
        backing: Backing,
        mode: u32,
    },
    Base {
        ino: u64,
        mode: u32,
    },
    /// A tombstone in the WorkingTree child set (shadows a base namesake).
    Hidden,
}

/// Outcome of an unlocked resolution probe (Phase 14 protocol): the
/// identity-relevant facts plus the WorkingTree entry they were derived
/// from, so the locked revalidation can confirm nothing moved (Entry
/// equality covers kind/content/attrs-hash — a setattr, copy-up, or
/// link-marker flip all diverge and force a re-probe).
enum ResolveProbe {
    /// Live WorkingTree entry: key/rafs_path/backing derived from its attrs
    /// block at probe time (already read — no IO in the locked section).
    Overlay {
        e: WtEntry,
        key: NodeKey,
        rafs_path: Vec<u8>,
        backing: Backing,
    },
    /// Base image child, including the parent location whose immutable RAFS
    /// lookup succeeded. A same-location locked revalidation need not walk
    /// that path again.
    Base {
        ino: u64,
        parent_rafs_path: Vec<u8>,
    },
    /// `checked_parent` is present when the probe actually walked the base
    /// child path and found it absent. Early opaque/deleted exits did not.
    Absent { checked_parent: Option<Vec<u8>> },
}

/// Outcome of an identity-section revalidation (`recheck_node`): does
/// `path` still name the file the op resolved?
enum Recheck {
    /// Yes — still base-backed (no WorkingTree entry, image still resolves).
    Base,
    /// Yes — the live overlay entry (returned for sever snapshots).
    Overlay(WtEntry),
    /// No — a rename, delete, recreate, or sever landed since the probe;
    /// the op linearizes after it and fails ENOENT.
    Gone,
}

impl AgentVfs {
    /// Mount: open the pack store at `cfg.store`, read ref `cfg.branch` ->
    /// root tree hash -> lazy CAS base (a missing ref mounts an
    /// empty authoritative tree over the RAFS base — first boot), then load
    /// the RAFS superblock and blob device exactly like `rafs_smoke.rs`.
    pub fn new(
        cfg: &AgentVfsMountConfig,
        rafs_cfg: Arc<ConfigV2>,
        bootstrap: &Path,
    ) -> io::Result<Self> {
        // Phase 16: arm the attribution census when AGENTVFS_CENSUS_DIR is
        // set (no-op otherwise; starts the fs-role sampler thread).
        crate::census::init("fs");
        if !cfg.entry_timeout_secs.is_finite()
            || cfg.entry_timeout_secs < 0.0
            || !cfg.attr_timeout_secs.is_finite()
            || cfg.attr_timeout_secs < 0.0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: timeouts must be finite, non-negative seconds",
            ));
        }

        // Phase 25 block-mode exclusions (recorded constraints, all loud):
        // - DAX: the harvest's delta reconciliation cannot tell scratch
        //   ingestions from stale residue; the S2 control plane never used
        //   DAX. Refuse the combination at mount.
        // - auto-checkpoint: the upper must be VM-paused at harvest; only
        //   the adapter's verb flow pauses.
        // - the Phase 17 opendir cache: the harvest's tree mutations bump
        //   no epoch (the cache is an opt-in reducer, off on this arm).
        if let Some(block) = &cfg.block {
            if cfg.dax {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "agentvfs: block mode and DAX are mutually exclusive",
                ));
            }
            if cfg.checkpoint_interval_secs > 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "agentvfs: block mode requires verb-driven checkpoints \
                     (checkpoint_interval_secs must be 0 — the upper harvest \
                     needs a paused VM)",
                ));
            }
            if std::env::var(ENV_OPENDIR_CACHE).as_deref() == Ok("1") {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "agentvfs: block mode and AGENTVFS_OPENDIR_CACHE are mutually exclusive",
                ));
            }
            if block.images_dir.is_empty() || block.upper_mb == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "agentvfs: block mode needs non-empty images_dir and upper_mb > 0",
                ));
            }
        }

        let parent_stores = mount_parent_stores(cfg)?;
        let mut store_pin = None;
        let store = match ObjectStore::open_pack_parent_chain_read_only(
            Path::new(&cfg.store),
            &parent_stores,
        )
        .map_err(map_cas)?
        {
            // Phase 6 sandbox fork: the child appends only to its own pack
            // (single-writer respected); the parent store (or the full
            // nearest-first read-only parent chain) is opened READ-ONLY and
            // never written, serving as the lower read layers.
            Some(parent_chain) => {
                let child = ObjectStore::new_pack_layered(Path::new(&cfg.store), parent_chain);
                // p112: pin the parent store against GC for this child's
                // lifetime (the pin carries the parent's live head set —
                // the complete closure this child can reference). The id is
                // the child store path's hash + pid: unique per mount —
                // two children of one process with the same store-dir
                // basename would otherwise collide on the pin file. The pin
                // File rides the AgentVfs (NOT the Arc-shared store) so it
                // releases exactly with the mount.
                let child_id = {
                    let h = blake3::hash(cfg.store.as_bytes());
                    format!(
                        "c-{}-{}",
                        &h.to_hex().as_str()[..16],
                        std::process::id()
                    )
                };
                store_pin = Some(child.pin_parent(&child_id).map_err(map_cas)?);
                Arc::new(child)
            }
            None => Arc::new(ObjectStore::new_pack(Path::new(&cfg.store))),
        };
        store.init_layout().map_err(map_cas)?;
        let wt = Arc::new(WorkingTree::new());
        match store.read_ref(&cfg.branch).map_err(map_cas)? {
            Some(target) => {
                let root = store.tree_root_for_ref(&target).map_err(map_cas)?;
                wt.attach_lazy(root, Arc::new(StorePageSource::new(store.clone())))?;
            }
            None => wt.set_base(BTreeMap::new()),
        }
        migrate_store_v3(&store, &wt, Path::new(&cfg.store))?;

        rafs_cfg.internal.set_blob_accessible(true);
        let (sb, _reader) =
            map_rafs!(RafsSuper::load_from_file(bootstrap, rafs_cfg.clone(), false))?;
        map_rafs!(sb.create_blob_device(rafs_cfg.clone()))?;
        let blob_infos = sb.superblock.get_blob_infos();
        let device = BlobDevice::new(&rafs_cfg, &blob_infos, "/")?;
        let root_rafs_ino = sb.superblock.root_ino();
        let blobcache_work_dir = rafs_cfg
            .get_cache_working_directory()
            .map(std::path::PathBuf::from)
            .unwrap_or_default();

        if cfg.dax {
            if blobcache_work_dir.as_os_str().is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "agentvfs: DAX requires a blobcache work_dir",
                ));
            }
            let cache_compressed = rafs_cfg
                .cache
                .as_ref()
                .map(|c| c.cache_compressed)
                .unwrap_or(false);
            if cache_compressed {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "agentvfs: DAX requires an uncompressed blobcache (cache.compressed=false)",
                ));
            }
            // Phase 21 crash contract (spec §8): wipe the scratch dir before
            // serving. Crash recovery replays from the committed root; orphan
            // scratches are never re-adopted.
            let scratch_dir = Path::new(&cfg.store).join(DAX_SCRATCH_DIR);
            match std::fs::remove_dir_all(&scratch_dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            std::fs::create_dir_all(&scratch_dir)?;
        }

        // Phase 17-F2: parse + validate the deferred Tier 2 window up front
        // (a malformed durability knob must fail loudly, never silently
        // degrade — the operator asked for a contract). §4bn flip: unset
        // defaults to 50 ms; `=0` is the synchronous opt-out.
        let defer_fsync_ms = match std::env::var(ENV_DEFER_FSYNC_MS) {
            Err(_) => 50,
            Ok(v) => v.parse::<u64>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("agentvfs: {ENV_DEFER_FSYNC_MS} must be a non-negative integer (ms), got {v:?}"),
                )
            })?,
        };

        let (sec, _) = now_secs();
        let sb = Arc::new(sb);
        let i_uid = unsafe { libc::geteuid() };
        let i_gid = unsafe { libc::getegid() };
        let mount_time = Arc::new(AtomicU64::new(sec as u64));
        let ingest_ctx = ScratchIngestCtx {
            sb: sb.clone(),
            i_uid,
            i_gid,
            mount_time: mount_time.clone(),
        };
        // Phase 25: the block-mode shared state (builder + harvest driver).
        // Spawns the builder thread; block-mode mounts are adapter-driven.
        let block = match &cfg.block {
            Some(_) => Some(crate::image_builder::BlockShared::new(
                cfg,
                rafs_cfg.clone(),
                bootstrap,
            )?),
            None => None,
        };
        let fs = Self {
            store,
            store_root: std::path::PathBuf::from(&cfg.store),
            wt,
            control: Arc::new(Mutex::new(ControlState {
                branch: cfg.branch.clone(),
            })),
            sb,
            device,
            root_rafs_ino,
            table: Arc::new(InodeTable::new(root_rafs_ino)),
            handles: Mutex::new(HandleTable {
                next: 1,
                ..Default::default()
            }),
            entry_timeout: Duration::from_secs_f64(cfg.entry_timeout_secs),
            attr_timeout: Duration::from_secs_f64(cfg.attr_timeout_secs),
            mount_time,
            i_uid,
            i_gid,
            checkpoint_thread: Mutex::new(None),
            _store_pin: store_pin,
            last_open_rewound: Mutex::new(Vec::new()),
            dax_enabled: cfg.dax,
            dax_prefixes: cfg.dax_prefixes.clone(),
            dax_exclude_prefixes: cfg.dax_exclude_prefixes.clone(),
            blobcache_work_dir,
            dax_maps: Arc::new(Mutex::new(BTreeMap::new())),
            dax_merge_back: RwLock::new(()),
            pending_dax_restore: Mutex::new(Vec::new()),
            dax_scratch: Arc::new(Mutex::new(BTreeMap::new())),
            dax_run_warmed: Mutex::new(HashSet::new()),
            dax_run_prefetches: AtomicU64::new(0),
            dax_run_prefetch_on: std::env::var(ENV_DAX_RUN_PREFETCH).as_deref() == Ok("1"), // default OFF (the p124 A/B PARK verdict; =1 opts in)
            dax_churn: Mutex::new(HashSet::new()),
            dax_churn_remaps: AtomicU64::new(0),
            ingest_ctx,
            fc_api_sock: cfg.fc_api_sock.as_ref().map(std::path::PathBuf::from),
            identity: Mutex::new(()),
            tree_epoch: AtomicU64::new(0),
            opendir_cache: std::env::var(ENV_OPENDIR_CACHE).as_deref() == Ok("1"),
            dir_cache_hits: AtomicU64::new(0),
            defer_fsync_ms,
            defer_flusher: Mutex::new(None),
            attrs_memo_on: std::env::var(ENV_ATTRS_MEMO).as_deref() != Ok("0"),
            attrs_memo: Mutex::new(std::collections::HashMap::new()),
            neg_entry_cache: std::env::var(ENV_NEG_ENTRY_CACHE).as_deref() != Ok("0"),
            noflush_ro: std::env::var(ENV_NOFLUSH_RO).as_deref() == Ok("1"),
            no_writeback: std::env::var(ENV_NO_WRITEBACK).as_deref() != Ok("0"), // default ON (§4bs re-flip on the p80 fix; =0 opts out)
            compound_ro_on: std::env::var(ENV_COMPOUND_RO).as_deref() != Ok("0"),
            relless_ro_on: std::env::var(ENV_RELLESS_RO).as_deref() != Ok("0"),
            relless_negotiated: AtomicBool::new(false),
            notify_on: std::env::var(ENV_NOTIFY).as_deref() != Ok("0"), // default ON (the p120 phase-2 flip, 2026-10-18; =0 opts out)
            notify_early_on: std::env::var(ENV_NOTIFY_EARLY).as_deref() == Ok("1"), // default OFF (p125 A/B wash — see ENV_NOTIFY_EARLY); =1 opts in
            notify_lazy_on: std::env::var(ENV_NOTIFY_LAZY).as_deref() != Ok("0"), // default ON (p126; inert without the guest's offer; =0 declines)
            notify_sink: Mutex::new(None),
            notify_live: Mutex::new(Arc::new(AtomicBool::new(false))),
            attr_updates: Arc::new(AttrCoalescer::default()),
            attr_flusher: Mutex::new(None),
            notify_flush_ms: NOTIFY_FLUSH_MS,
            attr_update_offers: AtomicU64::new(0),
            read_sibling_diverts: AtomicU64::new(0),
            block,
            rb_pack: Mutex::new(None),
            shrink_window: Mutex::new(std::collections::HashMap::new()),
            shrink_window_active: std::sync::atomic::AtomicBool::new(false),
            rollback_merkle_on: !matches!(
                std::env::var(ENV_ROLLBACK_MERKLE).as_deref(),
                Ok("0") | Ok("off") | Ok("false")
            ), // default ON (the no-pack rollback's live-Merkle fast path; =0/off/false opts out)
            rb_merkle_used: AtomicU64::new(0),
            rb_merkle_fallback: AtomicU64::new(0),
            pre_swap_size_probes: AtomicU64::new(0),
            final_probe_hook: Mutex::new(None),
            pre_rebuild_hook: Mutex::new(None),
            merge_post_publish_hook: Mutex::new(None),
            rafs_path_lookups: AtomicU64::new(0),
            debug_rm_hold_file: std::env::var(ENV_DEBUG_RM_HOLD_FILE)
                .ok()
                .map(std::path::PathBuf::from),
            debug_rm_hold_ms: std::env::var(ENV_DEBUG_RM_HOLD_MS)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(8000),
        };
        fs.start_checkpoint_thread(cfg.checkpoint_interval_secs)?;
        fs.start_defer_flusher();
        Ok(fs)
    }

    /// Phase 25 block mode: a read-only VIEW pinned at the committed root
    /// `root` — the image builder's walk source. Differences from `new`:
    /// the store opens read-only (parent chain included — the live daemon
    /// holds the single-writer role), the WorkingTree rebuilds from `root`
    /// (never the moving branch ref), and no background threads, store
    /// migration, census arming, or DAX scratch wipe run. The view never
    /// serves DAX, never checkpoints, never harvests, and carries no
    /// block-mode state of its own.
    pub fn new_view(
        cfg: &AgentVfsMountConfig,
        rafs_cfg: Arc<ConfigV2>,
        bootstrap: &Path,
        root: &Hash,
    ) -> io::Result<Self> {
        let parent_stores = mount_parent_stores(cfg)?;
        let store = match ObjectStore::open_pack_parent_chain_read_only(
            Path::new(&cfg.store),
            &parent_stores,
        )
        .map_err(map_cas)?
        {
            Some(parent_chain) => Arc::new(
                ObjectStore::new_pack_layered_read_only(Path::new(&cfg.store), parent_chain)
                    .map_err(map_cas)?,
            ),
            None => Arc::new(
                ObjectStore::new_pack_read_only(Path::new(&cfg.store)).map_err(map_cas)?,
            ),
        };
        let wt = Arc::new(WorkingTree::new());
        rebuild_working_tree(root, &store, &wt).map_err(map_cas)?;

        rafs_cfg.internal.set_blob_accessible(true);
        let (sb, _reader) =
            map_rafs!(RafsSuper::load_from_file(bootstrap, rafs_cfg.clone(), false))?;
        map_rafs!(sb.create_blob_device(rafs_cfg.clone()))?;
        let blob_infos = sb.superblock.get_blob_infos();
        let device = BlobDevice::new(&rafs_cfg, &blob_infos, "/")?;
        let root_rafs_ino = sb.superblock.root_ino();
        let blobcache_work_dir = rafs_cfg
            .get_cache_working_directory()
            .map(std::path::PathBuf::from)
            .unwrap_or_default();

        let (sec, _) = now_secs();
        let sb = Arc::new(sb);
        let i_uid = unsafe { libc::geteuid() };
        let i_gid = unsafe { libc::getegid() };
        let mount_time = Arc::new(AtomicU64::new(sec as u64));
        let ingest_ctx = ScratchIngestCtx {
            sb: sb.clone(),
            i_uid,
            i_gid,
            mount_time: mount_time.clone(),
        };
        Ok(Self {
            store,
            store_root: std::path::PathBuf::from(&cfg.store),
            wt,
            control: Arc::new(Mutex::new(ControlState {
                branch: cfg.branch.clone(),
            })),
            sb,
            device,
            root_rafs_ino,
            table: Arc::new(InodeTable::new(root_rafs_ino)),
            handles: Mutex::new(HandleTable {
                next: 1,
                ..Default::default()
            }),
            entry_timeout: Duration::from_secs_f64(cfg.entry_timeout_secs),
            attr_timeout: Duration::from_secs_f64(cfg.attr_timeout_secs),
            mount_time,
            i_uid,
            i_gid,
            checkpoint_thread: Mutex::new(None),
            _store_pin: None, // a read-only view never pins (p112)
            last_open_rewound: Mutex::new(Vec::new()),
            dax_enabled: false,
            dax_prefixes: Vec::new(),
            dax_exclude_prefixes: Vec::new(),
            blobcache_work_dir,
            dax_maps: Arc::new(Mutex::new(BTreeMap::new())),
            dax_merge_back: RwLock::new(()),
            pending_dax_restore: Mutex::new(Vec::new()),
            dax_scratch: Arc::new(Mutex::new(BTreeMap::new())),
            dax_run_warmed: Mutex::new(HashSet::new()),
            dax_run_prefetches: AtomicU64::new(0),
            // the view never serves a map — the run-prefetch knob stays inert.
            dax_run_prefetch_on: false,
            dax_churn: Mutex::new(HashSet::new()),
            dax_churn_remaps: AtomicU64::new(0),
            ingest_ctx,
            fc_api_sock: None,
            identity: Mutex::new(()),
            tree_epoch: AtomicU64::new(0),
            opendir_cache: false,
            dir_cache_hits: AtomicU64::new(0),
            defer_fsync_ms: 0,
            defer_flusher: Mutex::new(None),
            attrs_memo_on: false,
            attrs_memo: Mutex::new(std::collections::HashMap::new()),
            neg_entry_cache: false,
            noflush_ro: false,
            no_writeback: false,
            compound_ro_on: false,
            relless_ro_on: false,
            relless_negotiated: AtomicBool::new(false),
            // the view never serves FUSE — the notify channel stays inert.
            notify_on: false,
            notify_early_on: false,
            notify_lazy_on: false,
            notify_sink: Mutex::new(None),
            notify_live: Mutex::new(Arc::new(AtomicBool::new(false))),
            attr_updates: Arc::new(AttrCoalescer::default()),
            attr_flusher: Mutex::new(None),
            notify_flush_ms: NOTIFY_FLUSH_MS,
            attr_update_offers: AtomicU64::new(0),
            read_sibling_diverts: AtomicU64::new(0),
            block: None,
            rb_pack: Mutex::new(None),
            shrink_window: Mutex::new(std::collections::HashMap::new()),
            shrink_window_active: std::sync::atomic::AtomicBool::new(false),
            // the view never rolls back — the live-Merkle knob stays inert.
            rollback_merkle_on: false,
            rb_merkle_used: AtomicU64::new(0),
            rb_merkle_fallback: AtomicU64::new(0),
            pre_swap_size_probes: AtomicU64::new(0),
            final_probe_hook: Mutex::new(None),
            pre_rebuild_hook: Mutex::new(None),
            merge_post_publish_hook: Mutex::new(None),
            rafs_path_lookups: AtomicU64::new(0),
            // the view never serves DAX — the p98 debug knob stays inert.
            debug_rm_hold_file: None,
            debug_rm_hold_ms: 0,
        })
    }

    /// Whether virtio-fs DAX is enabled for this mount.
    pub fn dax_enabled(&self) -> bool {
        self.dax_enabled
    }

    /// p118: whether the notify channel is armed (the `AGENTVFS_NOTIFY`
    /// mount — default ON since the p120 phase-2 flip; `=0` opts out). The nydusd backend probes this to arm its park/complete
    /// channel and install the sink — the DAX probe's shape.
    pub fn notify_enabled(&self) -> bool {
        self.notify_on
    }

    /// p118: install the daemon-side channel endpoint (the backend's
    /// adapter; called once from the backend's arming probe) plus the
    /// channel-liveness flag shared with it — the adapter's channel sets
    /// the flag TRUE at the guest's first parked LISTEN and FALSE at the
    /// teardown drain, and THIS side reads it for the conditional TTL
    /// (see `reply_timeouts`) and the attr-update offers. Replaces any
    /// earlier sink — the backend installs exactly one.
    pub fn install_notify_sink(
        &self,
        sink: Arc<dyn crate::notify::NotifySink>,
        live: Arc<AtomicBool>,
    ) {
        *self.notify_sink.lock().expect("notify_sink mutex poisoned") = Some(sink);
        *self.notify_live.lock().expect("notify_live mutex poisoned") = live;
    }

    /// p118: push one batch through the sink. Never called under the
    /// control or identity locks (the sink may take the vring-0 guard,
    /// which blocks for at most one in-flight kick section); a missing
    /// sink (channel never armed — stock guest, or not yet parked) drops
    /// the batch: the TTL revalidation backstop covers everything the
    /// push would have covered (spec §3).
    fn notify_push(&self, batch: crate::notify::NotifyBatch) {
        let sink = self
            .notify_sink
            .lock()
            .expect("notify_sink mutex poisoned")
            .clone();
        notify_push_to(sink, batch);
    }

    /// p124-ack: bounded wait for the guest to APPLY the batches this
    /// sink already delivered — the patched guest's LISTEN completion
    /// handler applies the batch synchronously and only then re-posts,
    /// so a re-post is proof of application. True when everything
    /// delivered is applied (or no sink/queue exists: nothing owed).
    fn notify_wait_applied(&self, timeout: std::time::Duration) -> (bool, std::time::Duration) {
        let sink = self
            .notify_sink
            .lock()
            .expect("notify_sink mutex poisoned")
            .clone();
        let t0 = std::time::Instant::now();
        let applied = match &sink {
            Some(s) => s.wait_applied(timeout),
            None => true,
        };
        (applied, t0.elapsed())
    }

    /// p120: read the shared channel-liveness flag (see the field doc).
    fn notify_live(&self) -> bool {
        self.notify_live
            .lock()
            .expect("notify_live mutex poisoned")
            .load(Ordering::Relaxed)
    }

    /// p120: the reply-path (entry, attr) timeout pair. Dark channel
    /// (default): the configured values, byte-identical to the pre-p120
    /// replies. LIVE channel: `max(configured, NOTIFY_TTL_SECS)` each —
    /// the push carries freshness, the lifted TTL is the never-infinity
    /// floor (a config asking for MORE than 30 s keeps its larger
    /// value). Every reply construction routes through this except the
    /// deliberately-zero rollback-pack replies and the p39 shrink
    /// window — which derives its deadline from THIS pair too (the
    /// effective timeouts; see `swap_rebuild`).
    fn reply_timeouts(&self) -> (Duration, Duration) {
        if self.notify_live() {
            (
                Duration::from_secs_f64(self.entry_timeout.as_secs_f64().max(NOTIFY_TTL_SECS)),
                Duration::from_secs_f64(self.attr_timeout.as_secs_f64().max(NOTIFY_TTL_SECS)),
            )
        } else {
            (self.entry_timeout, self.attr_timeout)
        }
    }

    /// p120: offer the PARENT DIR's fresh attr to the ATTR_UPDATE
    /// coalescer after a successful child-LIST mutation (the guest's
    /// stock path would invalidate the parent's cached attrs here and
    /// revalidate in a storm; the push updates the cache instead — p120
    /// spec §2). DARK PATH FIRST: one short mutex hold + a relaxed
    /// atomic load, no attr computation, no coalescer touch — a stock
    /// guest (or an armed daemon never parked against) pays nothing
    /// beyond that. Never
    /// called under the identity or control locks (attr_for takes the
    /// table/handles locks; see the module lock order). Best-effort by
    /// contract: a parent that no longer resolves (a concurrent swap) or
    /// an attr that fails to build just skips the update — the TTL
    /// backstop covers it.
    fn notify_attr_update(&self, parent: u64) {
        if !self.notify_live() {
            return;
        }
        let Some(node) = self.table.get(parent) else {
            return;
        };
        // The exact attr a getattr reply for this dir would carry:
        // attr_for (the reply path, staged-size overlay included) with
        // the reply's nlink shape, converted the way the serve layer
        // converts getattr replies (`Attr::from(stat64)` = flags 0 —
        // the DAX mark is regular-files-only, so a dir's reply flags
        // are always 0).
        let Ok(attr) = self.attr_for(&node, true) else {
            return;
        };
        // The refreshed cache entry's TTL is the daemon's reply-path
        // choice: offers are live-gated, so reply_timeouts() returns the
        // lifted backstop pair here — the push's entry lives exactly as
        // long as a getattr reply's would.
        let ttl_secs = self.reply_timeouts().1.as_secs();
        let cap_full = self
            .attr_updates
            .offer(parent, Attr::from(attr), ttl_secs);
        self.attr_update_offers.fetch_add(1, Ordering::Relaxed);
        crate::census::stage_gauge(crate::census::Stage::NotifyAttrUpdates, 0);
        self.ensure_attr_flusher();
        if cap_full {
            // Lazy flush: the buffer hit the distinct-parent bound —
            // drain now instead of waiting for the tick. Still one
            // mutex push on the mutator's thread; the bound is a buffer
            // limit, not a storm valve (the p118 64-batch pending-queue
            // overflow → INVALIDATE_ALL stays the safety floor).
            self.attr_updates_flush();
        }
    }

    /// p120: spawn the coalescer flusher on the FIRST LIVE offer (not at
    /// mount): at-mount spawn would run a 2 ms polling thread for every
    /// notify-armed mount even against stock guests — a thread whose
    /// buffer provably never fills violates the dark envelope ("no
    /// flusher thread work"); first-live-offer spawn means the thread
    /// exists only once something pushable exists, and the live flag
    /// already proves the sink is installed. Idempotent (the flag-slot
    /// check races two first offers; the loser sees Some and returns —
    /// the extra buffered record flushes on the winner's thread).
    fn ensure_attr_flusher(&self) {
        let mut slot = self
            .attr_flusher
            .lock()
            .expect("attr flusher mutex poisoned");
        if slot.is_some() {
            return;
        }
        let Some(sink) = self
            .notify_sink
            .lock()
            .expect("notify_sink mutex poisoned")
            .clone()
        else {
            // Unreachable while live (flag and sink install together);
            // leave the record buffered — the lazy cap or a later offer
            // retries.
            return;
        };
        let cadence = Duration::from_millis(self.notify_flush_ms.max(1));
        let stop = Arc::new(AtomicBool::new(false));
        let join = std::thread::Builder::new()
            .name("agentvfs-attr-flusher".to_string())
            .spawn({
                let coalescer = self.attr_updates.clone();
                let stop_flag = stop.clone();
                move || attr_update_flush_loop(coalescer, sink, cadence, stop_flag)
            })
            .expect("spawn attr-update flusher");
        *slot = Some(CheckpointThread {
            stop,
            join: Some(join),
        });
    }

    /// p120: drain the coalescer through `notify_push` (the lazy flush
    /// the offering mutator runs at the cap, and the test hook's path).
    /// Returns whether anything flushed.
    fn attr_updates_flush(&self) -> bool {
        match self.attr_updates.take_batch() {
            Some(batch) => {
                self.notify_push(batch);
                true
            }
            None => false,
        }
    }

    /// Stop the p120 coalescer flusher, if any. Idempotent; called by
    /// `destroy()` and Drop. Records still buffered at stop are dropped
    /// unpushed: the channel is tearing down (umount/daemon exit), so
    /// there is no guest left to deliver them to — the TTL backstop's
    /// own endgame.
    fn stop_attr_flusher(&self) {
        let taken = self
            .attr_flusher
            .lock()
            .expect("attr flusher mutex poisoned")
            .take();
        if let Some(t) = taken {
            t.stop.store(true, Ordering::Relaxed);
            self.attr_updates.kick();
            if let Some(join) = t.join {
                let _ = join.join();
            }
        }
    }

    /// The nodeid the inode table currently holds for an exact path, or
    /// None — never looked up, or drained. None means the guest cannot
    /// have that node cached (the table is the daemon's map of every
    /// nodeid the guest has seen), so the batch skips it. Hardlink
    /// members resolved under a different path are missed here (the
    /// table keys identity by the most recent lookup path) — they fall
    /// back to the TTL like every other under-invalidation.
    /// Retained p124 (post coarse-invalidation flip): the precise-batch
    /// parent resolver, including the deleted-and-draining fallback. No
    /// live caller since the swap paths moved to INVALIDATE_ALL — kept
    /// as the future precise-batch consumer's resolver.
    #[allow(dead_code)]
    fn notify_nodeid_at(&self, path: &[u8]) -> Option<u64> {
        if let Some(id) = self
            .table
            .live_ids_matching(&|n: &Node| n.path == path)
            .into_iter()
            .next()
        {
            return Some(id);
        }
        // p124: a swap that collapses an overlay dir (uncommitted at the
        // target checkpoint) sweeps its node deleted-and-draining BEFORE
        // the batch is built — the live-only lookup then misses, the
        // INVAL_ENTRYs for that dir's CHILDREN are skipped, and the guest
        // keeps stale positive dentries for exactly those names (the
        // gate14 reset-cell probe: /tmp restamped post-cK, collapsed by
        // the swap, probe dentry survives). The guest's id namespace is
        // the daemon's historical ids: a draining node's id is still the
        // right invalidation target, and a guest that already forgot it
        // no-ops the record.
        self.table
            .deleted_ids_matching(&|n: &Node| n.path == path)
            .into_iter()
            .next()
    }

    /// p118: the invalidation batch for a computed tree delta — one
    /// INVAL_ENTRY per changed path against its parent's CURRENT nodeid
    /// plus, for content-bearing files, one whole-file INVAL_INODE on
    /// the file's nodeid (the nodeids are stable across the p38 swap:
    /// the table survives it, only generations move). None when the
    /// notify channel is disarmed or the delta names nothing resolvable.
    /// Retained p124 (post coarse-invalidation flip): the precise
    /// per-path INVAL batch builder. Dead on swap paths since the
    /// INVALIDATE_ALL flip (the guest's apply proved fragile for hot
    /// parents — the ilookup-miss dig); kept for a future precise-batch
    /// consumer whose parents the guest provably still caches. The
    /// notify_nodeid_at draining fallback inside is the piece that stays.
    #[allow(dead_code)]
    pub(crate) fn notify_batch_for_ops(
        &self,
        ops: &[crate::tree_delta::DeltaOp],
    ) -> Option<crate::notify::NotifyBatch> {
        if !self.notify_on {
            if p124_debug() {
                warn!("[P124DEBUG] batch skipped: notify dark");
            }
            return None;
        }
        let mut batch = crate::notify::NotifyBatch::new();
        for op in ops {
            let (path, content_bearing) = match op {
                crate::tree_delta::DeltaOp::File { path, .. } => (path, true),
                crate::tree_delta::DeltaOp::Symlink { path, .. }
                | crate::tree_delta::DeltaOp::Mkdir { path, .. }
                | crate::tree_delta::DeltaOp::Delete { path } => (path, false),
            };
            // The delta's paths are absolute ("/a/b/c"); the root itself
            // never changes, so there is always a parent + name split.
            // ('/' cannot appear inside a multi-byte UTF-8 sequence, so
            // the byte index splits cleanly.)
            let Some(i) = path.rfind('/') else {
                continue; // malformed path: skip, never guess
            };
            let parent_path: &str = if i == 0 { "/" } else { &path[..i] };
            let name = &path[i + 1..];
            let parent = match self.notify_nodeid_at(parent_path.as_bytes()) {
                Some(p) => p,
                None => {
                    if p124_debug() {
                        warn!(
                            "[P124DEBUG] batch record DROPPED (parent miss) op_path={} parent_path={}",
                            path,
                            parent_path
                        );
                    }
                    continue;
                }
            };
            batch.push_entry(parent, name.as_bytes());
            let mut inode_inval = None;
            if content_bearing {
                if let Some(nodeid) = self.notify_nodeid_at(path.as_bytes()) {
                    batch.push_inode(nodeid);
                    inode_inval = Some(nodeid);
                }
            }
            if p124_debug() {
                warn!(
                    "[P124DEBUG] batch record op_path={} parent_path={} parent_nodeid={} name={} content_bearing={} inode_inval={:?}",
                    path,
                    parent_path,
                    parent,
                    String::from_utf8_lossy(name.as_bytes()),
                    content_bearing,
                    inode_inval
                );
            }
        }
        if batch.is_empty() {
            None
        } else {
            Some(batch)
        }
    }


    /// Phase 17 opendir cache: test-only arm/disarm. Production arming is the
    /// `AGENTVFS_OPENDIR_CACHE` env read at `new`; integration tests link the
    /// normal build (no cfg(test) items) and share one process, so env
    /// arming would race across parallel tests — this setter is per-mount.
    #[doc(hidden)]
    pub fn set_opendir_cache(&mut self, on: bool) {
        self.opendir_cache = on;
    }

    /// 17-F2 deferred Tier 2: test-only arm (same env-race rationale as
    /// `set_opendir_cache`; production arming is `AGENTVFS_DEFER_FSYNC_MS`
    /// at `new`). Starts the flusher on first arm.
    #[doc(hidden)]
    pub fn set_defer_fsync_ms_for_test(&mut self, ms: u64) {
        self.defer_fsync_ms = ms;
        if ms > 0
            && self
                .defer_flusher
                .lock()
                .expect("defer flusher mutex poisoned")
                .is_none()
        {
            self.start_defer_flusher();
        }
    }

    /// 17-A attrs memo: test-only arm + occupancy probe (same env-race
    /// rationale; production arming is `AGENTVFS_ATTRS_MEMO` at `new`).
    #[doc(hidden)]
    pub fn set_attrs_memo_for_test(&mut self, on: bool) {
        self.attrs_memo_on = on;
    }

    /// p118 notify channel: test-only arm (same env-race rationale as
    /// `set_opendir_cache`; production arming is `AGENTVFS_NOTIFY=1` at
    /// `new`). The sink itself installs through `install_notify_sink`.
    #[doc(hidden)]
    pub fn set_notify_for_test(&mut self, on: bool) {
        self.notify_on = on;
    }

    /// p125: test-only toggle for the rollback verb's early coarse
    /// invalidation (production arming is `AGENTVFS_NOTIFY_EARLY=1` at
    /// `new`, default OFF since the A/B washed — see ENV_NOTIFY_EARLY).
    #[doc(hidden)]
    pub fn set_notify_early_for_test(&mut self, on: bool) {
        self.notify_early_on = on;
    }

    /// p125: test-only read of the early-push arm (the env-knob pin).
    #[doc(hidden)]
    pub fn notify_early_enabled_for_test(&self) -> bool {
        self.notify_early_on
    }

    /// p126: test-only toggle for the lazy-invalidation advertise
    /// (production arming is `AGENTVFS_NOTIFY_LAZY` at `new`, default ON).
    #[doc(hidden)]
    pub fn set_notify_lazy_for_test(&mut self, on: bool) {
        self.notify_lazy_on = on;
    }

    /// p120: test-only flush-cadence override (ms) — a huge value pins
    /// the flusher to its condvar so a test exercises ONLY the lazy/kick
    /// flush paths, deterministically.
    #[doc(hidden)]
    pub fn set_notify_flush_ms_for_test(&mut self, ms: u64) {
        self.notify_flush_ms = ms;
    }

    /// p120: wake the flusher and let it drain (the deterministic flush
    /// trigger — no sleeps; the kicked thread does the push). Returns
    /// after a synchronous drain instead when no flusher was ever
    /// spawned (never-live mounts in tests).
    #[doc(hidden)]
    pub fn notify_attr_flush_kick_for_test(&self) {
        if self
            .attr_flusher
            .lock()
            .expect("attr flusher mutex poisoned")
            .is_some()
        {
            self.attr_updates.kick();
        } else {
            self.attr_updates_flush();
        }
    }

    /// p120: LIVE attr-update offers so far (the dark-path counting
    /// hook: zero after any number of mutations on a dark channel —
    /// the offer path exits at the atomic load, before any attr
    /// computation).
    #[doc(hidden)]
    pub fn attr_update_offer_count_for_test(&self) -> u64 {
        self.attr_update_offers.load(Ordering::Relaxed)
    }

    /// p123-sig2: reads served from a dirty staged sibling so far (the
    /// cross-fd read-your-writes divert counter — the test hook for the
    /// `read.sibling_stage_divert` census gauge).
    #[doc(hidden)]
    pub fn read_sibling_diverts_for_test(&self) -> u64 {
        self.read_sibling_diverts.load(Ordering::Relaxed)
    }

    /// p124 T1: whole-run first-touch prefetches fired so far (the test
    /// hook for the `dax.prefetch_run` census gauge — one per file per
    /// daemon lifetime).
    #[doc(hidden)]
    pub fn dax_run_prefetches_for_test(&self) -> u64 {
        self.dax_run_prefetches.load(Ordering::Relaxed)
    }

    /// p124 T3: reclaim-churn re-maps counted so far (the test hook for
    /// the `dax.remap` census gauge).
    #[doc(hidden)]
    pub fn dax_churn_remaps_for_test(&self) -> u64 {
        self.dax_churn_remaps.load(Ordering::Relaxed)
    }

    #[doc(hidden)]
    pub fn rafs_path_lookups_for_test(&self) -> u64 {
        self.rafs_path_lookups.load(Ordering::Relaxed)
    }

    #[doc(hidden)]
    pub fn attrs_memo_len_for_test(&self) -> usize {
        self.attrs_memo
            .lock()
            .expect("attrs memo mutex poisoned")
            .len()
    }

    /// p81: snapshot-cache hits served so far (fh0 + opendir read paths;
    /// the census OpendirCacheHit gauge is disarmed under `cargo test`).
    #[doc(hidden)]
    pub fn dir_cache_hit_count_for_test(&self) -> u64 {
        self.dir_cache_hits.load(Ordering::Relaxed)
    }

    /// Negative-dentry caching: test-only override (same env-race
    /// rationale; production arming is `AGENTVFS_NEG_ENTRY_CACHE` at
    /// `new`, default ON, `=0` to opt out).
    #[doc(hidden)]
    pub fn set_neg_entry_cache_for_test(&mut self, on: bool) {
        self.neg_entry_cache = on;
    }

    /// p72 A1: test-only override (same env-race rationale; production
    /// arming is `AGENTVFS_NOFLUSH_RO=1` at `new`, default OFF pending the
    /// A/B).
    #[doc(hidden)]
    pub fn set_noflush_ro_for_test(&mut self, on: bool) {
        self.noflush_ro = on;
    }

    /// p76: test-only override (same env-race rationale; production arming
    /// is default-ON at `new` (§4bs re-flip on the p80 fix, 2026-08-31) —
    /// `AGENTVFS_NO_WRITEBACK=0` opts out).
    #[doc(hidden)]
    pub fn set_no_writeback_for_test(&mut self, on: bool) {
        self.no_writeback = on;
    }

    /// p73 B1: test-only override (same env-race rationale; production
    /// arming is default-ON at `new`, `AGENTVFS_COMPOUND_RO=0` opts out).
    #[doc(hidden)]
    pub fn set_compound_ro_for_test(&mut self, on: bool) {
        self.compound_ro_on = on;
    }

    /// The no-pack rollback's live-Merkle fast path: test-only override
    /// (same env-race rationale; production arming is
    /// `AGENTVFS_ROLLBACK_MERKLE` at `new`, default ON, `=0`/`off`/`false`
    /// opts out).
    #[doc(hidden)]
    pub fn set_rollback_merkle_for_test(&mut self, on: bool) {
        self.rollback_merkle_on = on;
    }

    /// The no-pack rollback's live-Merkle engagement counters (the
    /// per-mount twins of the `rb.merkle_used` / `rb.merkle_fallback`
    /// census gauges): successes of the sparse diff, and no-pack verbs
    /// that fell back to the legacy full-map arm.
    #[doc(hidden)]
    pub fn rb_merkle_used_for_test(&self) -> u64 {
        self.rb_merkle_used.load(Ordering::Relaxed)
    }

    #[doc(hidden)]
    pub fn rb_merkle_fallback_for_test(&self) -> u64 {
        self.rb_merkle_fallback.load(Ordering::Relaxed)
    }

    /// The INITIAL pre-swap size probe's `attr_for` count — the narrowing
    /// proof for the live-Merkle arm: only the sparse-changed paths ∪
    /// staged/dirty-handle nodes are probed there (unchanged nodes never
    /// reach `attr_for`), while the legacy/pack arms probe every live node.
    /// The final supplementary pass under the handles hold counts too. The
    /// post-swap shrink loop's attr reads never count.
    #[doc(hidden)]
    pub fn pre_swap_size_probe_count_for_test(&self) -> u64 {
        self.pre_swap_size_probes.load(Ordering::Relaxed)
    }

    /// Test-only: install/clear the narrowed probe's mid-swap racer hook
    /// (see the field doc). Fires on EVERY swap while installed — tests
    /// must clear it after the measured swap.
    #[doc(hidden)]
    pub fn set_final_probe_hook_for_test(&mut self, hook: Option<FinalProbeHook>) {
        *self
            .final_probe_hook
            .lock()
            .expect("final probe hook mutex poisoned") = hook;
    }

    /// Test-only: install/clear the narrowed barrier's pre-rebuild probe
    /// (see the field doc). Fires on EVERY narrowed swap while installed —
    /// tests must clear it after the measured swap.
    #[doc(hidden)]
    pub fn set_pre_rebuild_hook_for_test(&mut self, hook: Option<PreRebuildHook>) {
        *self
            .pre_rebuild_hook
            .lock()
            .expect("pre-rebuild hook mutex poisoned") = hook;
    }

    #[doc(hidden)]
    pub fn set_merge_post_publish_hook_for_test(&mut self, hook: Option<MergePostPublishHook>) {
        *self
            .merge_post_publish_hook
            .lock()
            .expect("merge post-publish hook mutex poisoned") = hook;
    }

    /// Test-only: `try_lock` the identity mutex — `true` = it was FREE
    /// (acquired here, released on return), `false` = WouldBlock (held by
    /// someone — inside the narrowed barrier, by this very swap). The
    /// pre-rebuild hook asserts the NEGATIVE; never BLOCK on identity from
    /// a hook (the barrier's own holder is this thread).
    #[doc(hidden)]
    pub fn identity_try_lock_for_test(&self) -> bool {
        self.identity.try_lock().is_ok()
    }

    /// Phase 21: test-only probes of the DAX scratch registry.
    #[doc(hidden)]
    pub fn dax_scratch_len_for_test(&self) -> usize {
        self.dax_scratch.lock().unwrap().len()
    }

    #[doc(hidden)]
    pub fn dax_scratch_dirty_for_test(&self, node: u64) -> Option<bool> {
        self.dax_scratch.lock().unwrap().get(&node).map(|r| r.dirty)
    }

    #[doc(hidden)]
    pub fn dax_scratch_defer_for_test(&self, node: u64) -> Option<u64> {
        self.dax_scratch
            .lock()
            .unwrap()
            .get(&node)
            .and_then(|r| r.defer_truncate_to)
    }

    /// The mounted WorkingTree (host-side assertions and Phase 5 verbs).
    pub fn working_tree(&self) -> &WorkingTree {
        &self.wt
    }

    /// The pack object store.
    pub fn object_store(&self) -> &ObjectStore {
        &self.store
    }

    /// The inode table (tests; Phase 5 consumes the generation machinery).
    pub fn inode_table(&self) -> &InodeTable {
        &self.table
    }

    /// Test accessor: the current rollback pack's (gen, bytes), or None
    /// when no pack is assembled.
    pub fn rb_pack_snapshot_for_test(&self) -> Option<(u64, Vec<u8>)> {
        self.rb_pack
            .lock()
            .expect("rb_pack mutex poisoned")
            .as_ref()
            .map(|p| (p.gen, (*p.data).clone()))
    }

    /// Whether a rollback pack is currently served (the v2 pack carries the
    /// op-order section — the guest needs no serial manifest). The control
    /// plane reports it so the adapter skips the RBCHUNK channel.
    pub fn rb_pack_present(&self) -> bool {
        self.rb_pack
            .lock()
            .expect("rb_pack mutex poisoned")
            .is_some()
    }

    /// The mounted branch name.
    pub fn branch(&self) -> String {
        self.control_lock().branch.clone()
    }

    /// Tier 3 — Committed: serialize the WorkingTree (v2) and advance the
    /// mounted branch ref; after this returns, restart state equals
    /// checkpoint state exactly. Atomic with respect to filesystem mutation
    /// (the serialization boundary is a single WorkingTree lock hold), and
    /// callable while mounted. Returns the new root hash. Phase 57: an
    /// EXTERNAL commit (adapter verb, auto-checkpoint, signal hook) — it
    /// force-lands a pending async capture first; the checkpoint
    /// pipeline's own in-pause commit is `commit_internal`.
    pub fn commit(&self) -> io::Result<Hash> {
        self.checkpoint_handle().commit().map(|o| o.root)
    }

    /// Phase 57: the DEVICE_STATE-save commit — the checkpoint pipeline's
    /// own internal commit (see `CheckpointHandle::commit_internal`).
    /// Coexists with a pending async capture; identical to `commit` with
    /// nothing pending (the fs arm always, the knob-off block arm always).
    pub fn commit_internal(&self) -> io::Result<Hash> {
        self.checkpoint_handle().commit_internal().map(|o| o.root)
    }

    /// Phase 57: force-land any pending block capture under the control
    /// mutex (locking form — `block_ensure_image` and other entry points
    /// that do not already hold it). No-op with nothing pending.
    fn force_land(&self) -> io::Result<()> {
        let control = self.control_lock();
        self.force_land_locked(&control.branch)
    }

    /// Phase 57 ordering guard, shared body: every tree-mutating verb
    /// (rollback, rollback_with_delta, branch_select, the next commit) and
    /// every generation-boundary image verb force-lands a pending capture
    /// FIRST, synchronously, under the already-held control mutex —
    /// identical cost to today at those boundaries (the capture's parse/
    /// apply/serialize rides the boundary instead of the checkpoint verb
    /// that shed it), correctness unchanged: the rollback's before-map and
    /// the fork's triple artifacts must see the LANDED tree.
    fn force_land_locked(&self, branch: &str) -> io::Result<()> {
        let Some(b) = &self.block else {
            return Ok(());
        };
        if !b.has_pending_capture() {
            return Ok(());
        }
        self.checkpoint_handle().land_locked(branch)?;
        Ok(())
    }

    /// A checkpoint handle for the control plane: the auto-checkpoint
    /// thread, the vendored nydusd signal hooks, and the Phase 5 verbs.
    pub fn checkpoint_handle(&self) -> CheckpointHandle {
        CheckpointHandle {
            wt: self.wt.clone(),
            store: self.store.clone(),
            control: self.control.clone(),
            table: self.table.clone(),
            dax_scratch: self.dax_scratch.clone(),
            ingest_ctx: self.ingest_ctx.clone(),
            dax_maps: self.dax_maps.clone(),
            fc_api_sock: self.fc_api_sock.clone(),
            block: self.block.clone(),
        }
    }

    /// The store this mount owns (its single writer). Workspace-session
    /// verbs and intent listing share it.
    pub fn store_arc(&self) -> Arc<ObjectStore> {
        self.store.clone()
    }

    /// Whether the working-tree view carries an uncommitted delta (the
    /// sandbox's overlay-dirty signal; guest surface writes that have not
    /// been flushed/ingested are NOT visible here — that is what a
    /// checkpoint boundary is for).
    pub fn overlay_dirty(&self) -> bool {
        self.wt.has_pending_delta()
    }

    /// Phase 25: the block-mode ensure-image verb (adapter, generation
    /// boundaries). Synchronously build-or-reuse the base image for `root`;
    /// `fresh_upper` also mints a new upper image. InvalidInput on the fs
    /// arm. Phase 57: a pending capture is force-landed first (hazard 6 —
    /// `ensure_image` at generation boundaries must see the LANDED tree's
    /// triple artifacts).
    pub fn block_ensure_image(
        &self,
        root: &Hash,
        fresh_upper: bool,
    ) -> io::Result<crate::image_builder::EnsureReport> {
        self.force_land()?;
        match &self.block {
            Some(b) => b.ensure_image(root, fresh_upper),
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: ensure_image on a non-block mount",
            )),
        }
    }

    /// The block-mode restore-path verb (adapter, generation boundaries):
    /// restore `path` as committed at `root` into the OFFLINE upper image
    /// `upper_img` — a single-file restore without a full rollback (the
    /// coherence contract lives in `upper_restore`'s module docs).
    /// InvalidInput on the fs arm.
    pub fn block_restore_path(
        &self,
        root: &Hash,
        path: &[u8],
        upper_img: &Path,
    ) -> io::Result<crate::upper_restore::RestoreReport> {
        match &self.block {
            Some(b) => b.restore_path(root, path, upper_img),
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: restore_path on a non-block mount",
            )),
        }
    }

    /// Phase 31: the block-mode gc-images verb (adapter, periodic). Sweep
    /// the content-keyed images whose root is neither a live ref head nor in
    /// `keep_roots` (the caller's physical-stability anchors — the lineage
    /// birth root the daemon cannot know). Images are LOCAL derived
    /// artifacts; CAS is the truth and a swept image rebuilds on demand via
    /// `block_ensure_image`, so sweeping never touches correctness and never
    /// deletes store objects. InvalidInput on the fs arm.
    pub fn block_gc_images(
        &self,
        keep_roots: &[Hash],
    ) -> io::Result<crate::image_builder::GcImagesReport> {
        match &self.block {
            Some(b) => {
                let mut keep = std::collections::BTreeSet::new();
                for (_, target) in self.store.list_refs().map_err(map_cas)? {
                    let root = self.store.tree_root_for_ref(&target).map_err(map_cas)?;
                    keep.insert(hash_to_hex(&root));
                }
                for h in keep_roots {
                    keep.insert(hash_to_hex(h));
                }
                // Phase 57 belt-and-braces (hazard 6): a sweep between
                // capture and land must never delete content a capture is
                // about to make a ref head. The pending capture's root is
                // not yet knowable (CAS has not advanced), but the sweep
                // can only delete positively-identified CONTENT-KEYED
                // names whose key is absent from every live ref — and a
                // pending capture is about to create a new head whose key
                // is new. Pin nothing content-keyed beyond the ref heads:
                // instead, simply refuse to sweep while a capture is
                // unlanded (the sweep is advisory and reruns; correctness
                // never depends on it).
                if b.has_pending_capture() {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "agentvfs: gc_images refused — a capture is pending land \
                         (force-land or land first; the sweep reruns)",
                    ));
                }
                b.gc_images(&keep)
            }
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: gc_images on a non-block mount",
            )),
        }
    }

    /// Phase 28: file-granular restore for the block arm — write `path` as
    /// committed at THIS view's root (the caller pins the view via
    /// `new_view`) into an OFFLINE upper image. The inverse harvest; the
    /// coherence contract and scope live in `upper_restore`'s module docs.
    pub fn restore_path_into_upper(
        &self,
        path: &[u8],
        upper_img: &Path,
    ) -> io::Result<crate::upper_restore::RestoreReport> {
        crate::upper_restore::restore_path(self, path, upper_img)
    }

    // -- Phase 5 control verbs ---------------------------------------------

    /// Rollback: move the mounted branch to the committed tree `root` —
    /// git `reset --hard` semantics. Rebuilds the WorkingTree from `root`
    /// (discarding the uncommitted delta and all staged write state),
    /// advances the branch ref (O(1) pack head record), and bumps the
    /// generation of every live inode-table node so guest entry/attr/data
    /// caches revalidate together (atomic invalidation; the Phase 5 spec).
    ///
    /// The target is validated by a full rebuild before any state moves: a
    /// bad hash or a missing/corrupt tree object fails with the `map_cas`
    /// mapping (Missing -> ENOENT, corrupt/unreadable -> EIO) and leaves
    /// tree, table, handles, and ref untouched. Open handles stay valid;
    /// post-rollback reads resolve against the new tree (no per-handle
    /// snapshot isolation), post-rollback writes re-stage via copy-up from
    /// it, and paths absent from the target fail resolution naturally
    /// (ESTALE/ENOENT). Crash between the tree publish and `write_ref`
    /// restarts at the pre-rollback ref; crash after, at the rolled-back
    /// ref — both consistent (the Phase 4 Tier-3 promise).
    pub fn rollback(&self, root: &Hash) -> io::Result<()> {
        let control = self.control_lock();
        let branch = control.branch.clone();
        // Phase 57 ordering guard (rollback site): force-land any pending
        // capture before the swap — the target tree must be the LANDED one.
        self.force_land_locked(&branch)?;
        *self
            .last_open_rewound
            .lock()
            .expect("open_rewound mutex poisoned") = Vec::new();
        let target = if self.store.object_tag(root).map_err(map_cas)?.as_slice() == COMMIT_TAG {
            Some(*root)
        } else {
            None
        };
        let root = self.store.tree_root_for_ref(root).map_err(map_cas)?;
        self.swap_tree(&root, Some((&branch, target)))
    }

    /// The last delta rollback's open-fd witness (see `OpenRewound`):
    /// every writable handle that rode the swap, flagged by whether its
    /// file was rewound. Empty when no writable handle was open, or after
    /// a plain `rollback` / `branch_select`.
    pub fn open_rewound(&self) -> Vec<OpenRewound> {
        self.last_open_rewound
            .lock()
            .expect("open_rewound mutex poisoned")
            .clone()
    }

    /// Rollback with the replay manifest: same swap as `rollback`, plus the
    /// `tree_delta` op list from the pre-swap effective tree to the
    /// target's — computed IN MEMORY apart from the rebuild the rollback
    /// pays anyway (both maps ride the live WorkingTree; base paths are
    /// probed against the RAFS image, `base_probe`). The block arm's
    /// in-place live rollback (Gate-5-style): the guest replays these ops
    /// through its own overlay mount instead of suffering the VM restore
    /// envelope. An uncommitted delta at call time is part of `before` —
    /// the ops revert it exactly as the swap discards it.
    ///
    /// Phase 38: the swap's invalidation is PRECISE here — the generation
    /// bump covers exactly the delta's paths, not every live node. The fs
    /// arm's in-place rollback rides this path under a RUNNING guest: the
    /// mass bump made every cached dentry race revalidation at once (the
    /// Phase-37 storm class — getcwd ENOENTs mid-walk, exec faults racing
    /// inode re-instantiation); an unchanged path now keeps its generation,
    /// so the guest's cached state for unchanged content stays valid. The
    /// bump-all's safety argument does not weaken: the delta IS the changed
    /// set by construction (the block arm's guest apply trusts it
    /// byte-exactly). Swap-orphaned nodes (deleted by the rollback) are
    /// swept to deleted-and-draining by `swap_rebuild`.
    pub fn rollback_with_delta(&self, root: &Hash) -> io::Result<Vec<crate::tree_delta::DeltaOp>> {
        self.rollback_with_delta_opts(root, true)
    }

    /// `rollback_with_delta` with the rb-pack assembly optional: `pack_rb`
    /// false skips the synthetic side-channel entirely (a caller with no
    /// pack consumer pays neither the assembly nor its reads) while the
    /// delta computation, precise generation bump, witness, and notify
    /// behave byte-for-byte as the packing path. A skip still WITHDRAWS a
    /// stale pack — a withdrawn-then-skipped surface must never serve an
    /// older manifest — so `rb_pack_present()` reports false and the
    /// reserved name resolves ENOENT. `include_delta=false` callers use
    /// the plain `rollback` and never reach here.
    ///
    /// The no-pack arm additionally carries the live-Merkle fast path
    /// (`AGENTVFS_ROLLBACK_MERKLE`, default ON — see ENV_ROLLBACK_MERKLE):
    /// instead of the two full `overlay_map` passes the verb snapshots the
    /// live tree once (`merkle_snapshot`) and diffs it against the target
    /// with `sparse_delta_live`; `delta_of` then runs over the SPARSE
    /// maps. The swap is the same full rebuild on both arms — the diff
    /// only replaces the map work, never the swap — and `delta_of` still
    /// runs AFTER the swap on both. A missing snapshot or any walk error
    /// falls back to the legacy arm inside the same verb (fallback rows
    /// counted; the result never differs). pack_rb=true never attempts
    /// the walk: the packing arm's `assemble_rb_pack` reads the full
    /// after-map, and the legacy pipeline there is untouched.
    pub fn rollback_with_delta_opts(
        &self,
        root: &Hash,
        pack_rb: bool,
    ) -> io::Result<Vec<crate::tree_delta::DeltaOp>> {
        self.rollback_with_delta_impl(root, pack_rb, None, None)
    }

    fn rollback_with_delta_impl(
        &self,
        root: &Hash,
        pack_rb: bool,
        clean_expected: Option<Hash>,
        control_held: Option<std::sync::MutexGuard<'_, ControlState>>,
    ) -> io::Result<Vec<crate::tree_delta::DeltaOp>> {
        let target = if self.store.object_tag(root).map_err(map_cas)?.as_slice() == COMMIT_TAG {
            Some(*root)
        } else {
            None
        };
        let target_root = self.store.tree_root_for_ref(root).map_err(map_cas)?;
        let root = &target_root;
        // p125: the early coarse invalidation (spec
        // docs/superpowers/specs/2026-10-20-agentvfs-p125-early-invalidate-design.md).
        // Pushed BEFORE the control lock — both because the push never
        // nests under it and because the point is to start the guest's
        // eager apply before the verb interior runs. Idempotent against
        // the post-swap push below; skipped when disarmed or opted out.
        if clean_expected.is_none() && self.notify_on && self.notify_early_on {
            self.notify_push(crate::notify::NotifyBatch::invalidate_all());
        }
        let control = match control_held {
            Some(control) => control,
            None => self.control_lock(),
        };
        let branch = control.branch.clone();
        // Phase 57 ordering guard (rollback_with_delta site): the in-place
        // rollback's before-map MUST see the LANDED tree — the adapter's
        // tail pre-checkpoint normally lands the capture itself, but the
        // ordering is the daemon's to guarantee, not the caller's.
        // rb.force_land leg: a pending capture lands here (block arm), so
        // its cost is part of this verb's wall.
        {
            let _leg = crate::census::stage(crate::census::Stage::RbForceLand);
            self.force_land_locked(&branch)?;
        }
        if let Some(expected) = clean_expected {
            let current = self.store.read_ref(&branch).map_err(map_cas)?;
            if current != Some(expected) && current != target {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!(
                        "agentvfs: merge-back branch '{branch}' advanced past expected-old {}",
                        hash_to_hex(&expected)
                    ),
                ));
            }
            let target_commit = target.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "agentvfs: merge-back target must be a commit",
                )
            })?;
            if !crate::merge::is_ancestor(&self.store, &expected, &target_commit)
                .map_err(map_cas)?
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "agentvfs: merge-back target is not a descendant of expected-old",
                ));
            }
        }
        let dax_merge_back = clean_expected
            .map(|_| self.dax_merge_back.write().expect("DAX merge-back lock poisoned"));
        // The no-pack live-Merkle fast path (fs arm): snapshot + sparse
        // diff BEFORE the swap (the snapshot is the pre-swap tree; the
        // swap replaces it). pack_rb=true and the opted-out knob never
        // construct a timer here. rb.before_map prices the before side's
        // map work on BOTH arms — the legacy `overlay_map` or the fast
        // `merkle_snapshot`; rb.merkle_diff prices ONLY the
        // `sparse_delta_live` walk. used/fallback count on the per-mount
        // atomics AND the census gauges (disarmed under test — the
        // atomics are the engagement proof there). The RAW snapshot tuple
        // rides along: the swap's final probe check diffs the CURRENT
        // delta against it.
        let mut merkle: Option<crate::tree_delta::SparseDelta> = None;
        let mut snap_hold: Option<crate::working_tree::MerkleSnapshot> = None;
        if !pack_rb && self.rollback_merkle_on {
            let snap = {
                let _leg = crate::census::stage(crate::census::Stage::RbBeforeMap);
                self.wt.try_merkle_snapshot()?
            };
            match snap {
                None => {
                    self.rb_merkle_fallback.fetch_add(1, Ordering::Relaxed);
                    crate::census::stage_gauge(crate::census::Stage::RbMerkleFallback, 0);
                }
                Some((base_root, base, delta)) => {
                    let snapshot = crate::tree_delta::LiveTreeSnapshot {
                        base_root,
                        base,
                        delta,
                    };
                    let diff = {
                        let _leg = crate::census::stage(crate::census::Stage::RbMerkleDiff);
                        crate::tree_delta::sparse_delta_live(&snapshot, root, self.store.as_ref())
                    };
                    match diff {
                        Ok(sparse) => {
                            self.rb_merkle_used.fetch_add(1, Ordering::Relaxed);
                            crate::census::stage_gauge(crate::census::Stage::RbMerkleUsed, 0);
                            // Recover the snapshot tuple for the swap's
                            // final check (sparse only borrowed it).
                            let crate::tree_delta::LiveTreeSnapshot {
                                base_root,
                                base,
                                delta,
                            } = snapshot;
                            snap_hold = Some((base_root, base, delta));
                            merkle = Some(sparse);
                        }
                        Err(_) => {
                            // Unsupported delta shape / walk error: the
                            // legacy arm below produces the identical
                            // verb result — never a silent success.
                            self.rb_merkle_fallback.fetch_add(1, Ordering::Relaxed);
                            crate::census::stage_gauge(crate::census::Stage::RbMerkleFallback, 0);
                        }
                    }
                }
            }
        };
        // The two swap arms. BOTH swap EXACTLY once (the same full
        // rebuild — the diff changes only where the before/after maps come
        // from) and BOTH run delta_of AFTER the swap. Fast arm: the sparse
        // diff's maps stand in for both overlay passes (the tree_delta
        // oracle pins sparse→delta_of op-for-op equal to the full-map
        // pipeline); rb.after_map stays legacy-only — the fast arm has no
        // post-swap map work to price. Legacy arm: byte-for-byte the
        // pre-Merkle pipeline (before-map → swap → after-map → delta_of,
        // same error order).
        let ops;
        let after_full;
        match merkle.as_ref() {
            Some(sparse) => {
                // The narrowed pre-swap probe's changed set: every path the
                // sparse diff named (before ∪ after — tombstones included).
                // Paths outside it (and outside the staged/dirty handles,
                // named inside the swap) survive entry-identical and skip
                // the attr probe entirely.
                let changed: std::collections::BTreeSet<Vec<u8>> = sparse
                    .before
                    .keys()
                    .chain(sparse.after.keys())
                    .cloned()
                    .collect();
                {
                    let _leg = crate::census::stage(crate::census::Stage::RbSwap);
                    self.swap_rebuild_legs_changed(
                        root,
                        Some((&branch, target)),
                        Some(&changed),
                        snap_hold.as_ref(),
                        clean_expected,
                    )?;
                }
                ops = {
                    let _leg = crate::census::stage(crate::census::Stage::RbDeltaOf);
                    crate::tree_delta::delta_of(
                        self.store.as_ref(),
                        &sparse.before,
                        &sparse.after,
                        &mut |p| self.base_probe(p),
                    )?
                };
                after_full = None;
            }
            None => {
                let before = {
                    let _leg = crate::census::stage(crate::census::Stage::RbBeforeMap);
                    crate::tree_delta::overlay_map(&self.wt)
                };
                {
                    // rb.swap: the swap's TOTAL wall — the instrumented variant's
                    // rb.pre_size/rb.rebuild/rb.dax/rb.orphan rows nest inside it
                    // (never summed with it; the surgical read is
                    // rb.rebuild/rb.swap). The plain swaps keep those rows empty.
                    let _leg = crate::census::stage(crate::census::Stage::RbSwap);
                    self.swap_rebuild_legs(root, Some((&branch, target)), clean_expected)?;
                }
                let after = {
                    let _leg = crate::census::stage(crate::census::Stage::RbAfterMap);
                    crate::tree_delta::overlay_map(&self.wt)
                };
                ops = {
                    let _leg = crate::census::stage(crate::census::Stage::RbDeltaOf);
                    crate::tree_delta::delta_of(self.store.as_ref(), &before, &after, &mut |p| {
                        self.base_probe(p)
                    })?
                };
                after_full = Some(after);
            }
        }
        drop(dax_merge_back);
        {
            use std::collections::HashSet;
            let changed: HashSet<&[u8]> = ops
                .iter()
                .map(|op| match op {
                    crate::tree_delta::DeltaOp::File { path, .. }
                    | crate::tree_delta::DeltaOp::Symlink { path, .. }
                    | crate::tree_delta::DeltaOp::Mkdir { path, .. }
                    | crate::tree_delta::DeltaOp::Delete { path } => path.as_bytes(),
                })
                .collect();
            self.table
                .bump_generations(&|n: &Node| changed.contains(n.path.as_slice()));
            // The open-fd witness (Phase 40): every WRITABLE handle riding
            // the swap — a kept-open fd whose guest may hold dirty (or
            // mmap-dirty) pages that flush AFTER it. Those pages are
            // fs-arm-invisible, so their content silently survives (or
            // overwrites) the rollback — the Phase 39 residual's
            // wholesale-resurrection class. `rewound` marks the subset
            // whose file is in the delta (the re-flush lands over REWOUND
            // content). A witness, not a fix. Computed under the same
            // control hold from the post-swap handle table; the plain
            // `rollback` / `branch_select` clear it.
            let mut by_path: BTreeMap<Vec<u8>, (Vec<u64>, bool)> = BTreeMap::new();
            {
                let handles = self.handles_lock();
                for (id, fh) in &handles.files {
                    if !fh.writable {
                        continue;
                    }
                    let Some(node) = self.table.get(fh.node) else {
                        continue;
                    };
                    let entry = by_path
                        .entry(node.path.clone())
                        .or_insert_with(|| (Vec::new(), changed.contains(node.path.as_slice())));
                    entry.0.push(*id);
                }
            }
            let mut witness: Vec<OpenRewound> = by_path
                .into_iter()
                .map(|(path, (mut fds, rewound))| {
                    fds.sort_unstable();
                    OpenRewound {
                        path: String::from_utf8_lossy(&path).into_owned(),
                        fds,
                        rewound,
                    }
                })
                .collect();
            witness.sort_by(|a, b| a.path.cmp(&b.path));
            *self
                .last_open_rewound
                .lock()
                .expect("open_rewound mutex poisoned") = witness;
        }
        // The batched content side-channel: every content-carrying op's
        // bytes + restore metadata into ONE synthetic file the guest reads
        // in a single streamed read (collapsing the per-file control-plane
        // fetches). Assemble fully BEFORE installing — a failed assembly
        // withdraws any older pack (a stale one must never serve a newer
        // manifest) and propagates like a delta_of failure (the swap
        // already landed; the verb reports the error). pack_rb=false
        // skips the assembly (no consumer on this path) but takes the
        // same withdraw step — the installed None clears any stale pack.
        // rb.pack leg: the timer covers the assembly (count+latency); the
        // bytes slot is a post-hoc stage_bytes add (the length exists only
        // after the assembly — stage_sized pins its bytes up front) and
        // stays 0 for an empty delta (Ok(None), nothing assembled). A
        // failed assembly still records its spent time. rb.pack_skipped:
        // every EXPLICIT pack_rb=false verb counts once, empty delta
        // included (the disabled-pack request rate is the pricing signal).
        let pack = if pack_rb {
            // pack_rb=true never arms the Merkle arm (the walk is checked
            // off above), so the full after-map is always present here.
            let after = after_full
                .as_ref()
                .expect("pack_rb rides the legacy arm: full after map present");
            let assembled = {
                let _leg = crate::census::stage(crate::census::Stage::RbPack);
                match self.assemble_rb_pack(&ops, after) {
                    Ok(p) => p,
                    Err(e) => {
                        *self.rb_pack.lock().expect("rb_pack mutex poisoned") = None;
                        return Err(e);
                    }
                }
            };
            if let Some(p) = assembled.as_ref() {
                crate::census::stage_bytes(crate::census::Stage::RbPack, p.data.len() as u64);
            }
            assembled
        } else {
            crate::census::stage_gauge(crate::census::Stage::RbPackSkipped, 0);
            None
        };
        *self.rb_pack.lock().expect("rb_pack mutex poisoned") = pack;
        // p118: the invalidation batch is BUILT while the control lock is
        // still held (it reads only the inode table) but PUSHED after the
        // lock drops — the push takes the notify channel's locks and may
        // block briefly on the vring-0 guard, which must never nest under
        // the control lock. A disarmed channel (AGENTVFS_NOTIFY unset)
        // builds nothing and pushes nothing: bit-for-bit the pre-p118
        // behavior, the TTL backstop untouched.
        // p124: the swap pushes ONE INVALIDATE_ALL batch (the coarse
        // escape) when the delta is non-empty; an empty delta pushes
        // nothing (no view change, no dcache thrash). See the trade
        // comment at the push below.
        let batch = if !self.notify_on || ops.is_empty() {
            // Disarmed channel: bit-for-bit the pre-p118 behavior. Empty
            // delta: no view change — no coarse invalidate, no dcache
            // thrash.
            None
        } else {
            Some(crate::notify::NotifyBatch::invalidate_all())
        };
        drop(control);
        if let Some(batch) = batch {
            // p124-ack: the swap's invalidation must be APPLIED in the
            // guest before this verb replies — the delivered LISTEN's
            // re-post is the applied-ack (the patched guest's
            // fuse_agentvfs_notify_done applies the batch synchronously,
            // THEN reposts). Bounded 250 ms; on timeout the verb proceeds
            // anyway (the TTL backstop owns correctness) and the
            // notify.apply_ack_timeout census gauge counts it. This is
            // what the gate's +6 ms post-GO probe margin actually races:
            // without the wait, a delivered-but-not-yet-applied batch
            // left the probe's stat on a stale positive dentry.
            // Locking: the wait runs AFTER the control lock dropped (the
            // reply cannot precede it) and holds only the channel's
            // locks; ATTR_UPDATE pushes racing on other threads deliver
            // through the same counter and their re-posts ack the same
            // way, so they never stall the swap's own accounting past
            // the bound. The control lock serializes swaps — a second
            // swap cannot start while this ack is pending.
            let carries = !batch.is_empty();
            let live = self.notify_live();
            self.notify_push(batch);
            if carries && live {
                // rb.notify_ack leg: ONLY the applied-ack wait — the push,
                // liveness probe, timeout gauge, and debug print price
                // elsewhere. No batch (empty delta) or dark channel never
                // constructs the timer (no clock read, no row).
                let (applied, took) = {
                    let _leg = crate::census::stage(crate::census::Stage::RbNotifyAck);
                    self.notify_wait_applied(std::time::Duration::from_millis(
                        NOTIFY_APPLY_ACK_MS,
                    ))
                };
                if !applied {
                    crate::census::stage_gauge(
                        crate::census::Stage::NotifyApplyAckTimeout,
                        1,
                    );
                }
                if p124_debug() {
                    warn!(
                        "[P124DEBUG] apply-ack waited_ms={} applied={} timeout={}",
                        took.as_millis(),
                        applied,
                        !applied
                    );
                }
            }
        }
        // p127: the post-GO storm sizing's anchor — a census marker at the
        // verb's end (GO follows within ms on the harness path). Dark
        // census = one atomic load, no write (the census marker contract).
        let _ = crate::census::marker(crate::census::MARKER_XATTR, b"rb-end");
        // rb.ops gauge: this completed delta rollback and the manifest it
        // hands the guest (count=1, bytes=ops). Only the success tail
        // reaches here — a failed verb (bad target, failed delta_of or
        // assembly) counted its legs but not this pairing.
        crate::census::stage_gauge(crate::census::Stage::RbOps, ops.len() as u64);
        Ok(ops)
    }

    /// The tree_delta base probe: the RAFS entry's meta at a tree path, or
    /// None when the image does not provide it. uid/gid mirror
    /// `base_stat`'s explicit-uidgid rule. pub for the vendored control
    /// plane's tree-delta verb (same semantics as `rollback_with_delta`).
    pub fn base_probe(&self, path: &[u8]) -> io::Result<Option<crate::tree_delta::BaseMeta>> {
        let ino = match self.rafs_ino_at(path) {
            Ok(i) => i,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let inode = map_rafs!(self.sb.get_inode(ino, false))?;
        let mut attr = inode.get_attr();
        if !self.sb.meta.explicit_uidgid() {
            attr.uid = self.i_uid;
            attr.gid = self.i_gid;
        }
        Ok(Some(crate::tree_delta::BaseMeta {
            mode: attr.mode,
            uid: attr.uid,
            gid: attr.gid,
        }))
    }

    /// Assemble the rollback pack for a computed delta: every content-
    /// carrying op's bytes (read HOST-locally — CAS blob for a swapped-in
    /// overlay entry, RAFS read for a base-restore op) plus the restore
    /// metadata the guest must set (mode/uid/gid/mtime/xattrs), serialized
    /// per the `RB_PACK_NAME` wire format. v2 (Phase 34): the ordered op
    /// list (deletes included) is a pack section, so the guest's apply
    /// needs NO serial manifest — one streamed read carries the whole
    /// rollback. Returns None only for an empty delta (nothing to apply).
    /// Never touches the WorkingTree — the pack is a serving-side buffer
    /// only.
    fn assemble_rb_pack(
        &self,
        ops: &[crate::tree_delta::DeltaOp],
        after: &BTreeMap<Vec<u8>, WtEntry>,
    ) -> io::Result<Option<RbPack>> {
        use crate::tree_delta::DeltaOp;
        if ops.is_empty() {
            return Ok(None);
        }
        let mut data: Vec<u8> = Vec::with_capacity(64 * 1024);
        data.extend_from_slice(RB_PACK_MAGIC);
        data.extend_from_slice(&RB_PACK_VERSION.to_le_bytes());
        // The op-order section first: kind + path per op, in apply order
        // (deletes included — they carry no content entry).
        data.extend_from_slice(&(ops.len() as u32).to_le_bytes());
        for op in ops {
            let path = match op {
                DeltaOp::File { path, .. } => path,
                DeltaOp::Symlink { path, .. } => path,
                DeltaOp::Mkdir { path, .. } => path,
                DeltaOp::Delete { path } => path,
            };
            let kind = match op {
                DeltaOp::File { .. } => RB_PACK_KIND_FILE,
                DeltaOp::Symlink { .. } => RB_PACK_KIND_SYMLINK,
                DeltaOp::Mkdir { .. } => RB_PACK_KIND_MKDIR,
                DeltaOp::Delete { .. } => RB_PACK_KIND_DELETE,
            };
            // The wire is relative (no leading slash); the op's path rides
            // the tree's `/a/b` form.
            let rel = path
                .strip_prefix('/')
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("agentvfs rb pack: unrooted delta path {path:?}"),
                    )
                })?;
            if rel.len() > u16::MAX as usize {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "agentvfs rb pack: path longer than the u16 wire field",
                ));
            }
            data.push(kind);
            data.extend_from_slice(&(rel.len() as u16).to_le_bytes());
            data.extend_from_slice(rel.as_bytes());
        }
        // The content section: one entry per content-carrying op (the count
        // field is patched once known).
        let count_off = data.len();
        data.extend_from_slice(&0u32.to_le_bytes());
        let mut count: u32 = 0;
        for op in ops {
            let (kind, path, mode, uid, gid, xattrs) = match op {
                DeltaOp::File { path, mode, uid, gid, xattrs } => {
                    (RB_PACK_KIND_FILE, path.as_bytes(), *mode, *uid, *gid, xattrs)
                }
                DeltaOp::Symlink { path, uid, gid, xattrs } => {
                    // Symlinks carry no mode (the guest lchowns, never chmods).
                    (RB_PACK_KIND_SYMLINK, path.as_bytes(), 0u32, *uid, *gid, xattrs)
                }
                DeltaOp::Mkdir { path, mode, uid, gid, xattrs } => {
                    (RB_PACK_KIND_MKDIR, path.as_bytes(), *mode, *uid, *gid, xattrs)
                }
                // No content: the guest's rm -rf/unlink rides the manifest.
                DeltaOp::Delete { .. } => continue,
            };
            // The wire is relative (no leading slash); the op's path rides
            // the tree's `/a/b` form.
            let rel = path
                .strip_prefix(b"/".as_slice())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("agentvfs rb pack: unrooted delta path {path:?}"),
                    )
                })?;
            if rel.len() > u16::MAX as usize {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "agentvfs rb pack: path longer than the u16 wire field",
                ));
            }
            let content = self.rb_pack_content(kind, path, after)?;
            let (mtime_sec, mtime_nsec) = self.rb_pack_mtime(path, after)?;
            count = count.checked_add(1).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "agentvfs rb pack: entry_count overflow")
            })?;
            data.push(kind);
            data.extend_from_slice(&(rel.len() as u16).to_le_bytes());
            data.extend_from_slice(rel);
            data.extend_from_slice(&mode.to_le_bytes());
            data.extend_from_slice(&uid.to_le_bytes());
            data.extend_from_slice(&gid.to_le_bytes());
            data.extend_from_slice(&mtime_sec.to_le_bytes());
            data.extend_from_slice(&mtime_nsec.to_le_bytes());
            if xattrs.len() > u16::MAX as usize {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "agentvfs rb pack: xattr_count longer than the u16 wire field",
                ));
            }
            data.extend_from_slice(&(xattrs.len() as u16).to_le_bytes());
            for (name, hexv) in xattrs {
                // The op carries (name, hex); the pack wire is raw bytes.
                let val = hex_decode(hexv).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("agentvfs rb pack: malformed xattr hex for {name:?}"),
                    )
                })?;
                if name.len() > u16::MAX as usize {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "agentvfs rb pack: xattr name longer than the u16 wire field",
                    ));
                }
                data.extend_from_slice(&(name.len() as u16).to_le_bytes());
                data.extend_from_slice(name.as_bytes());
                data.extend_from_slice(&(val.len() as u32).to_le_bytes());
                data.extend_from_slice(&val);
            }
            data.extend_from_slice(&(content.len() as u64).to_le_bytes());
            data.extend_from_slice(&content);
        }
        // v2: a delete-only delta still packs (the op section alone).
        data[count_off..count_off + 4].copy_from_slice(&count.to_le_bytes());
        let gen = self
            .rb_pack
            .lock()
            .expect("rb_pack mutex poisoned")
            .as_ref()
            .map(|p| p.gen)
            .unwrap_or(0)
            + 1;
        Ok(Some(RbPack {
            data: Arc::new(data),
            gen,
        }))
    }

    /// One pack entry's content bytes: the swapped-in overlay's CAS blob
    /// when the post-rollback tree carries the path, else the RAFS base's
    /// content (a base-restore op — the rollback exposed a base path).
    fn rb_pack_content(
        &self,
        kind: u8,
        path: &[u8],
        after: &BTreeMap<Vec<u8>, WtEntry>,
    ) -> io::Result<Vec<u8>> {
        if kind == RB_PACK_KIND_MKDIR {
            return Ok(Vec::new());
        }
        if let Some(e) = after.get(path) {
            // delta_of only creates LIVE entries; a tombstone here is a
            // daemon invariant break — loud, never a silent empty file.
            if e.kind == EntryKind::Deleted {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("agentvfs rb pack: tombstoned create path {path:?}"),
                ));
            }
            // Files and symlinks both ride blob content (a symlink's blob
            // is its target bytes).
            return self.store.read_blob(&e.hash).map_err(map_cas);
        }
        let ino = match self.rafs_ino_at(path) {
            Ok(i) => i,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "agentvfs rb pack: no content source for {} (absent from the \
                         swapped-in tree AND the base)",
                        String::from_utf8_lossy(path)
                    ),
                ));
            }
            Err(e) => return Err(e),
        };
        let inode = map_rafs!(self.sb.get_inode(ino, false))?;
        match kind {
            RB_PACK_KIND_FILE => {
                if !inode.is_reg() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("agentvfs rb pack: base path {path:?} is not a regular file"),
                    ));
                }
                // Streamed slice (the read_base_content CHUNK_SIZE-cap rule).
                let mut w = VecWriter::default();
                let size = inode.size();
                let mut off = 0u64;
                while off < size {
                    let want = std::cmp::min(size - off, CHUNK_SIZE as u64) as u32;
                    let n = self.read_base(ino, &mut w, want, off)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("agentvfs rb pack: short base read at {path:?}"),
                        ));
                    }
                    off += n as u64;
                }
                Ok(w.0)
            }
            RB_PACK_KIND_SYMLINK => {
                if !inode.is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("agentvfs rb pack: base path {path:?} is not a symlink"),
                    ));
                }
                Ok(map_rafs!(inode.get_symlink())?.into_vec())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "agentvfs rb pack: unexpected content kind",
            )),
        }
    }

    /// One pack entry's mtime: the overlay entry's attrs-block stamp (the
    /// serve path's `agentvfs.mtime`, mount-time fallback — exactly what
    /// `overlay_stat` reports), or the RAFS attr for a base-restore op
    /// (`base_stat`'s rule). These are the values the pre-pack
    /// control-plane copy (`copy2`) used to carry.
    fn rb_pack_mtime(
        &self,
        path: &[u8],
        after: &BTreeMap<Vec<u8>, WtEntry>,
    ) -> io::Result<(i64, u32)> {
        if let Some(e) = after.get(path) {
            let block = self.read_attrs_opt(e)?;
            return Ok(attrs_mtime(&block).unwrap_or((self.mount_time() as i64, 0)));
        }
        let ino = self.rafs_ino_at(path)?;
        let attr = map_rafs!(self.sb.get_inode(ino, false))?.get_attr();
        if attr.mtime == 0 {
            return Ok((self.mount_time() as i64, 0));
        }
        Ok((attr.mtime as i64, attr.mtimensec))
    }

    /// Synthetic attr of the pack (regular file, 0o444, size = the current
    /// pack length), plus the pack's generation — lookup/getattr share it.
    /// None when no pack is present.
    fn rb_pack_stat(&self) -> Option<(stat64, u64)> {
        let (size, gen) = {
            let guard = self.rb_pack.lock().expect("rb_pack mutex poisoned");
            let pack = guard.as_ref()?;
            (pack.data.len() as u64, pack.gen)
        };
        let mut st: stat64 = unsafe { std::mem::zeroed() };
        st.st_ino = RB_PACK_INO;
        st.st_mode = libc::S_IFREG | 0o444;
        st.st_nlink = 1;
        st.st_size = size as i64;
        st.st_blocks = (size as i64 + 511) / 512;
        st.st_blksize = 4096;
        let t = self.mount_time() as i64;
        st.st_atime = t;
        st.st_ctime = t;
        st.st_mtime = t;
        Some((st, gen))
    }

    /// Read-only inspection of committed versus live WorkingTree content.
    /// Pending block captures are not force-landed by this operation.
    pub fn live_diff(&self) -> io::Result<Vec<crate::tree_delta::DeltaOp>> {
        let control = self.control_lock();
        crate::repository::Repository::from_arc(self.store.clone())
            .live_diff(&control.branch, &self.wt)
    }

    pub fn log(&self, limit: usize) -> io::Result<Vec<crate::inspection::CommitSummary>> {
        let control = self.control_lock();
        crate::repository::Repository::from_arc(self.store.clone()).log(&control.branch, limit)
    }

    pub fn show(&self, target: &Hash) -> io::Result<crate::inspection::CommitDetails> {
        let _control = self.control_lock();
        crate::repository::Repository::from_arc(self.store.clone()).show(target)
    }

    pub fn committed_diff(&self, from: &Hash, to: &Hash) -> io::Result<Vec<crate::tree_delta::DeltaOp>> {
        let _control = self.control_lock();
        crate::repository::Repository::from_arc(self.store.clone()).committed_diff(from, to)
    }

    /// Build a durable three-way merge plan for `source` into `target`.
    /// Fast-forward and up-to-date outcomes are represented explicitly so
    /// `merge_commit` need not manufacture a redundant merge commit.
    pub fn merge_plan(
        &self,
        source: &str,
        target: &str,
    ) -> io::Result<crate::merge_state::MergePlan> {
        if source == target {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: cannot merge a branch into itself",
            ));
        }
        let control = self.control_lock();
        if control.branch == target {
            self.force_land_locked(target)?;
        }
        crate::repository::Repository::from_arc(self.store.clone()).merge_plan(source, target)
    }

    /// Replan against the current target while retaining only resolutions
    /// whose complete conflict inputs are unchanged.
    pub fn merge_replan(&self, id: &Hash) -> io::Result<crate::merge_state::MergePlan> {
        let control = self.control_lock();
        let target = self.store.read_merge_plan(id).map_err(map_cas)?.plan.target_branch;
        if control.branch == target {
            self.force_land_locked(&target)?;
        }
        crate::repository::Repository::from_arc(self.store.clone()).merge_replan(id)
    }

    /// Apply one conflict resolution and, once every path is resolved,
    /// materialize the final tree through another structural merge pass.
    pub fn merge_resolve(
        &self,
        id: &Hash,
        path: &[u8],
        resolution: crate::merge_state::MergeResolution,
    ) -> io::Result<crate::merge_state::MergePlan> {
        let _control = self.control_lock();
        crate::repository::Repository::from_arc(self.store.clone()).merge_resolve(id, path, resolution)
    }

    /// Return a durable merge plan, including all conflicts and resolutions.
    pub fn merge_status(&self, id: &Hash) -> io::Result<crate::merge_state::MergePlan> {
        let _control = self.control_lock();
        crate::repository::Repository::from_arc(self.store.clone()).merge_status(id)
    }

    /// Abort an active merge and release its GC roots. The merge commit and
    /// its parents are not affected if the plan was already published.
    pub fn merge_abort(&self, id: &Hash) -> io::Result<bool> {
        let _control = self.control_lock();
        crate::repository::Repository::from_arc(self.store.clone()).merge_abort(id)
    }

    /// Publish a ready merge plan. Fast-forward moves only the ref; a real
    /// merge writes a two-parent commit. The target branch must still name
    /// the plan's `ours` commit, and the active plan is retained on CAS
    /// failure so the caller can retry or abort without losing its history.
    pub fn merge_commit(&self, id: &Hash) -> io::Result<CommitOutcome> {
        let control = self.control_lock();
        let plan = self.store.read_merge_plan(id).map_err(map_cas)?.plan;
        if plan.unresolved() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "agentvfs: merge has unresolved conflicts",
            ));
        }
        if control.branch == plan.target_branch {
            self.force_land_locked(&plan.target_branch)?;
        }
        let mounted = control.branch == plan.target_branch;
        let published = crate::repository::Repository::from_arc(self.store.clone())
            .merge_commit_with(id, |root, _commit| {
                if let Some(hook) = self
                    .merge_post_publish_hook
                    .lock()
                    .expect("merge post-publish hook mutex poisoned")
                    .as_ref()
                {
                    hook()?;
                }
                if mounted {
                    self.swap_tree(root, None)?;
                }
                Ok(())
            })?;
        drop(control);
        if mounted && self.notify_on {
            let batch = crate::notify::NotifyBatch::invalidate_all();
            let carries = !batch.is_empty();
            let live = self.notify_live();
            self.notify_push(batch);
            if carries && live {
                let (applied, _took) =
                    self.notify_wait_applied(std::time::Duration::from_millis(NOTIFY_APPLY_ACK_MS));
                if !applied {
                    crate::census::stage_gauge(crate::census::Stage::NotifyApplyAckTimeout, 1);
                }
            }
        }
        Ok(CommitOutcome {
            root: published.root,
            commit: published.commit,
            objects: 0,
            ingest: IngestStats::default(),
            harvest: None,
        })
    }

    /// Revert a commit by publishing its tree with the current head as parent,
    /// then refresh the mounted view. This is not a reset: history moves forward.
    pub fn revert(&self, target: &Hash) -> io::Result<CommitOutcome> {
        let control = self.control_lock();
        self.store.tree_root_for_ref(target).map_err(map_cas)?;
        self.force_land_locked(&control.branch)?;
        let published = crate::repository::Repository::from_arc(self.store.clone())
            .revert(&control.branch, target)?;
        self.swap_tree(&published.root, None)?;
        self.last_open_rewound
            .lock()
            .expect("last open rewound mutex poisoned")
            .clear();
        drop(control);
        if self.notify_on {
            let batch = crate::notify::NotifyBatch::invalidate_all();
            let carries = !batch.is_empty();
            let live = self.notify_live();
            self.notify_push(batch);
            if carries && live {
                let (applied, _took) =
                    self.notify_wait_applied(std::time::Duration::from_millis(NOTIFY_APPLY_ACK_MS));
                if !applied {
                    crate::census::stage_gauge(crate::census::Stage::NotifyApplyAckTimeout, 1);
                }
            }
        }
        Ok(CommitOutcome {
            root: published.root,
            commit: published.commit,
            objects: 0,
            ingest: IngestStats::default(),
            harvest: None,
        })
    }

    /// Fetch a source branch's exact commit closure into a local tracking ref.
    /// The mounted view is unchanged; the fetched ref can feed merge_plan.
    /// The control lock is held throughout transfer, serializing ref-plane
    /// operations and checkpoints while a large closure is copied.
    pub fn fetch_ref(
        &self,
        source: &ObjectStore,
        source_ref: &str,
        remote_ref: &str,
        expected_old: Option<Hash>,
    ) -> io::Result<crate::transfer::FetchOutcome> {
        let control = self.control_lock();
        if remote_ref == control.branch {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: fetch destination must be a tracking ref, not the mounted branch",
            ));
        }
        crate::transfer::fetch_ref(source, source_ref, &self.store, remote_ref, expected_old)
            .map_err(map_cas)
    }

    fn runtime_merge_back_state(
        store: &ObjectStore,
        expected_old: &Hash,
        source_commit: &Hash,
    ) -> io::Result<RuntimeMergeBack> {
        let target = store.read_commit(source_commit).map_err(map_cas)?;
        let Some(manifest) = target.runtime_snapshot_ref else {
            return Ok(RuntimeMergeBack::None);
        };
        let old = store.read_commit(expected_old).map_err(map_cas)?;
        let layers = crate::memsnap::open_memory_layers(store)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "agentvfs: runtime reuse requires a pack-layout memory half",
                )
            })?;
        let reader = crate::memsnap::LayeredMemoryReader::new(
            layers
                .iter()
                .map(|store| store as &dyn crate::memsnap::MemoryRecordReader)
                .collect(),
        )
        .map_err(map_cas)?;
        crate::memsnap::verify_memory_closure(&reader, &[manifest]).map_err(map_cas)?;
        let manifest_body = crate::memsnap::load_manifest_from_reader(&reader, &manifest)
            .map_err(map_cas)?;
        let decision = crate::commit::runtime_reuse(crate::commit::RuntimeReuseInputs {
            base_tree: target.tree,
            candidate_tree: target.tree,
            manifest_fs_root: manifest_body.fs_root,
            base_compat: target.runtime_compat.as_ref(),
            candidate_compat: old.runtime_compat.as_ref(),
            allow_legacy_unsafe: false,
        });
        match decision {
            crate::commit::RuntimeReuseDecision::Reuse => {
                let compat = target.runtime_compat.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "agentvfs: reusable runtime snapshot lacks compatibility evidence",
                    )
                })?;
                Ok(RuntimeMergeBack::Reused { manifest, compat })
            }
            crate::commit::RuntimeReuseDecision::Recapture(block) => {
                Ok(RuntimeMergeBack::RecaptureRequired {
                    reason: format!("{block:?}"),
                })
            }
        }
    }

    /// Open a source pack and its parents (oldest first) read-only, then
    /// merge back the exact commit without taking the source writer lock.
    pub fn merge_back_from_store(
        &self,
        source_store: &Path,
        source_parents: &[String],
        source_commit: &Hash,
        remote_ref: &str,
        expected_old: &Hash,
    ) -> io::Result<MergeBackOutcome> {
        let mut layer = match source_parents.first() {
            Some(oldest) => ObjectStore::new_pack_read_only(Path::new(oldest)).map_err(map_cas)?,
            None => ObjectStore::new_pack_read_only(source_store).map_err(map_cas)?,
        };
        for parent in source_parents.iter().skip(1) {
            layer = ObjectStore::new_pack_layered_read_only(Path::new(parent), layer)
                .map_err(map_cas)?;
        }
        let source = if source_parents.is_empty() {
            layer
        } else {
            ObjectStore::new_pack_layered_read_only(source_store, layer).map_err(map_cas)?
        };
        self.merge_back(&source, source_commit, remote_ref, expected_old)
    }

    /// Fetch one exact integration commit and advance the mounted branch to it
    /// without rebooting the guest. The source is read-only; this daemon stays
    /// the destination store's only writer. Unlike rollback, merge-back fails
    /// closed on uncommitted content, writable handles, or writable DAX state.
    pub fn merge_back(
        &self,
        source: &ObjectStore,
        source_commit: &Hash,
        remote_ref: &str,
        expected_old: &Hash,
    ) -> io::Result<MergeBackOutcome> {
        if self.block.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: merge-back is currently supported on the fs arm only",
            ));
        }
        crate::remote::validate_remote_ref(remote_ref).map_err(map_cas)?;
        for commit in [expected_old, source_commit] {
            if source.object_tag(commit).map_err(map_cas)?.as_slice() != COMMIT_TAG {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "agentvfs: merge-back expected-old and target must be commits",
                ));
            }
        }
        if !crate::merge::is_ancestor(source, expected_old, source_commit).map_err(map_cas)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentvfs: merge-back target is not a descendant of expected-old",
            ));
        }
        let control = self.control_lock();
        let branch = control.branch.clone();
        let current = self.store.read_ref(&branch).map_err(map_cas)?;
        if current != Some(*expected_old) && current != Some(*source_commit) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("agentvfs: merge-back branch '{branch}' does not match expected-old"),
            ));
        }
        let already_applied = current == Some(*source_commit);
        let remote_expected = match self.store.read_ref(remote_ref).map_err(map_cas)? {
            None => None,
            Some(commit) if commit == *source_commit => Some(*source_commit),
            Some(commit)
                if crate::merge::is_ancestor(source, &commit, source_commit).map_err(map_cas)? =>
            {
                Some(commit)
            }
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("agentvfs: merge-back remote ref '{remote_ref}' names another commit"),
                ));
            }
        };
        let bundle_required = crate::transfer::commit_closure_has_runtime(source, source_commit)
            .map_err(map_cas)?;
        let (remote_ref, transfer) = if bundle_required {
            let layers = crate::memsnap::open_memory_layers(source)
                .map_err(map_cas)?
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "agentvfs: runtime transfer requires a pack-layout memory half",
                    )
                })?;
            let reader = crate::memsnap::LayeredMemoryReader::new(
                layers
                    .iter()
                    .map(|store| store as &dyn crate::memsnap::MemoryRecordReader)
                    .collect(),
            )
            .map_err(map_cas)?;
            let path = self.store.root().join(format!(
                ".merge-back-{}-{}.avpb",
                std::process::id(),
                source_commit
            ));
            let _ = std::fs::remove_file(&path);
            let _temporary = MergeBackBundle(path.clone());
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&path)?;
            crate::transfer::export_commit_bundle(source, &reader, source_commit, &mut file)
                .map_err(map_cas)?;
            file.sync_all()?;
            drop(file);
            let transport = crate::transfer::FileArtifactSource::open(&path).map_err(map_cas)?;
            let mut destination_mem =
                crate::pack_store::MemStore::open(self.store.root()).map_err(map_cas)?;
            // The fetch appends records, so this second MemStore on the
            // store root must hold the append epoch (the p70 rule): without
            // it its cursor is stale against the daemon's own mem half and
            // its envelopes misname their records.
            let _epoch = destination_mem.begin_append_epoch().map_err(map_cas)?;
            let outcome = crate::transfer::fetch_commit_bundle(
                &self.store,
                &mut destination_mem,
                &transport,
                "",
                source_commit,
                remote_ref,
                remote_expected,
                1,
            )
            .map_err(map_cas)?;
            (outcome.transfer.remote_ref, outcome.transfer.stats)
        } else {
            let fetched = crate::transfer::fetch_commit(
                source,
                source_commit,
                &self.store,
                remote_ref,
                remote_expected,
            )
            .map_err(map_cas)?;
            (fetched.remote_ref, fetched.stats)
        };
        let runtime = Self::runtime_merge_back_state(&self.store, expected_old, source_commit)?;
        let root = self.store.tree_root_for_ref(source_commit).map_err(map_cas)?;
        self.rollback_with_delta_impl(
            source_commit,
            false,
            Some(*expected_old),
            Some(control),
        )?;
        Ok(MergeBackOutcome {
            branch,
            root,
            commit: *source_commit,
            remote_ref,
            transfer,
            already_applied,
            runtime,
        })
    }

    /// Branch-create: a new ref `name` pointing at `from` (default: the
    /// mounted branch's current head). O(1) — one pack head record; the
    /// mounted branch and tree are unchanged. Ref names are validated by
    /// the store (`[A-Za-z0-9._/-]+`, no `..`, max 128). Fails with
    /// `NotFound` when `from` is None and the mounted branch was never
    /// committed, or with `InvalidInput` when an explicit `from` names no
    /// stored object. Returns the head the new branch points at.
    pub fn branch_create(&self, name: &str, from: Option<&Hash>) -> io::Result<Hash> {
        let control = self.control_lock();
        let head = match from {
            Some(h) => {
                if !self.store.object_exists(h) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("agentvfs: branch from unknown object {}", hash_to_hex(h)),
                    ));
                }
                *h
            }
            None => self
                .store
                .read_ref(&control.branch)
                .map_err(map_cas)?
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "agentvfs: branch '{}' has no head to branch from (never committed)",
                            control.branch
                        ),
                    )
                })?,
        };
        let root = self.store.tree_root_for_ref(&head).map_err(map_cas)?;
        if !self
            .store
            .compare_and_swap_ref(name, None, &head)
            .map_err(map_cas)?
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("agentvfs: branch '{name}' already exists"),
            ));
        }
        Ok(root)
    }

    /// p112: delete a branch ref. Refuses the currently mounted branch (the
    /// daemon serves one branch; deleting it under the mount would strand
    /// every later commit's write_ref target). Ok(false) for an unknown
    /// ref (idempotent). The pack backend's zero-root tombstone makes the
    /// deletion crash-safe; the tree's objects are the p112 GC sweep's
    /// business, never the delete's.
    pub fn branch_delete(&self, name: &str) -> io::Result<bool> {
        let control = self.control_lock();
        if control.branch == name {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("agentvfs: cannot delete the mounted branch '{name}'"),
            ));
        }
        crate::repository::Repository::from_arc(self.store.clone()).branch_delete(name)
    }

    /// p112c/d: the GC verb. Maintenance operation — runs the sweep with the
    /// control lock held (commits block, reads continue; compact rebuilds
    /// the store's own read/append state across the swap). Does NOT
    /// auto-commit: a dirty pending set fails the sweep loudly ("checkpoint
    /// first"), which on the block arm is also what keeps a live-upper
    /// harvest from ever running here. Refuses while a fork child's pin is
    /// live; reclaim_mem additionally fails closed on pre-anchor stores.
    pub fn gc_store(&self, reclaim_mem: bool) -> io::Result<String> {
        let _control = self.control_lock();
        let out = self.store.gc(reclaim_mem).map_err(map_cas)?;
        Ok(format!(
            "{{\"data_bytes_before\":{},\"data_bytes_after\":{},\"mem_bytes_reclaimed\":{},\"fs_objects_kept\":{}}}",
            out.data_bytes_before, out.data_bytes_after, out.mem_bytes_reclaimed,
            out.fs_objects_kept
        ))
    }

    /// Branch-select: switch the mounted branch to `name` — a
    /// rollback-style tree swap to the ref's head (same uncommitted-delta
    /// discard, staged-state drop, and generation bumps), then the branch
    /// name swap. No ref moves: `name` already heads at the target tree,
    /// and the previous branch keeps its last checkpoint. Subsequent
    /// commits (including the auto-checkpoint thread and the nydusd signal
    /// hooks) advance `name`. Fails with `NotFound` for an unknown or
    /// never-committed ref and leaves the old branch mounted. Returns the
    /// selected head.
    pub fn branch_select(&self, name: &str) -> io::Result<Hash> {
        let mut control = self.control_lock();
        let target = self
            .store
            .read_ref(name)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("agentvfs: no such branch (or never committed): {name}"),
                )
            })?;
        let root = self.store.tree_root_for_ref(&target).map_err(map_cas)?;
        // Phase 57 ordering guard (branch_select site): force-land before
        // the tree swap — the guard's call set (spec p57 hazards 2-3).
        self.force_land_locked(&control.branch)?;
        self.swap_tree(&root, None)?;
        *self
            .last_open_rewound
            .lock()
            .expect("open_rewound mutex poisoned") = Vec::new();
        control.branch = name.to_string();
        // p118/p124: a branch switch is a wholesale view change — the
        // same INVALIDATE_ALL coarse escape as the rollback (see the
        // rollback_with_delta trade comment). Built under the control
        // hold, pushed after it drops (the push may block briefly on
        // the vring-0 guard; never under control).
        let batch = if self.notify_on {
            Some(crate::notify::NotifyBatch::invalidate_all())
        } else {
            None
        };
        drop(control);
        if let Some(batch) = batch {
            // p124-ack: the same applied-ack contract as
            // rollback_with_delta — the verb's reply must not outrun the
            // guest's application of its own invalidation (bounded 250 ms;
            // the TTL backstop owns a timeout, the census gauge counts
            // it).
            let carries = !batch.is_empty();
            let live = self.notify_live();
            self.notify_push(batch);
            if carries && live {
                let (applied, _took) =
                    self.notify_wait_applied(std::time::Duration::from_millis(
                        NOTIFY_APPLY_ACK_MS,
                    ));
                if !applied {
                    crate::census::stage_gauge(
                        crate::census::Stage::NotifyApplyAckTimeout,
                        1,
                    );
                }
            }
        }
        Ok(root)
    }

    /// The status verb's payload: mounted branch and head, every ref, and
    /// the table/store gauges the gate asserts on.
    pub fn status(&self) -> io::Result<AgentVfsStatus> {
        let control = self.control_lock();
        let head_target = self.store.read_ref(&control.branch).map_err(map_cas)?;
        let targets = self.store.list_refs().map_err(map_cas)?;
        let mut refs = Vec::with_capacity(targets.len());
        let mut commit_refs = Vec::new();
        for (name, target) in targets {
            if crate::retention::is_history_ref(&name) {
                continue;
            }
            let root = self.store.tree_root_for_ref(&target).map_err(map_cas)?;
            refs.push((name.clone(), hash_to_hex(&root)));
            if self.store.object_tag(&target).map_err(map_cas)?.as_slice() == COMMIT_TAG {
                commit_refs.push((name, hash_to_hex(&target)));
            }
        }
        let head = match head_target {
            Some(target) => Some(hash_to_hex(
                &self.store.tree_root_for_ref(&target).map_err(map_cas)?,
            )),
            None => None,
        };
        let commit = commit_refs
            .iter()
            .find(|(name, _)| name == &control.branch)
            .map(|(_, hash)| hash.clone());
        let (last_landed_seq, last_landed_root) = self
            .block
            .as_ref()
            .and_then(|b| b.last_landed())
            .map_or((None, None), |(s, r)| (Some(s), Some(r)));
        let (runtime_snapshot_ref, runtime_compat) = match head_target {
            Some(target)
                if self.store.object_tag(&target).map_err(map_cas)?.as_slice() == COMMIT_TAG =>
            {
                let commit = self.store.read_commit(&target).map_err(map_cas)?;
                (
                    commit.runtime_snapshot_ref.map(|hash| hash_to_hex(&hash)),
                    commit.runtime_compat,
                )
            }
            _ => (None, None),
        };
        Ok(AgentVfsStatus {
            branch: control.branch.clone(),
            head,
            commit,
            runtime_snapshot_ref,
            runtime_compat,
            refs,
            commit_refs,
            live_nodes: self.table.len(),
            allocated_nodes: self.table.allocated_count() as usize,
            pending_objects: self.store.pending_snapshot().len(),
            entry_timeout_secs: self.entry_timeout.as_secs_f64(),
            attr_timeout_secs: self.attr_timeout.as_secs_f64(),
            pending_capture: self
                .block
                .as_ref()
                .and_then(|b| b.pending_capture_seq()),
            last_landed_seq,
            last_landed_root,
        })
    }

    // -- Phase 6 fork state ------------------------------------------------

    /// The mount-time base for default atime/ctime/mtime. Restored verbatim
    /// by `restore_state`, so default times stay byte-identical across a
    /// fork.
    pub fn mount_time(&self) -> u64 {
        self.mount_time.load(Ordering::Relaxed)
    }

    /// Phase 6 quiesce primitive: persist every dirty staged write buffer
    /// through the same `persist_stage` path `flush()` uses for one handle
    /// — dirty handles persist in place (the chunked stage holds no
    /// whole-file buffer to clone), then clear their dirty flags. Returns
    /// the number of handles flushed: at a true cooperative boundary that
    /// is zero (a no-op), and a persist error here means the boundary was
    /// violated.
    pub fn flush_all_dirty(&self) -> io::Result<usize> {
        let dirty: Vec<u64> = {
            let handles = self.handles_lock();
            handles
                .files
                .iter()
                .filter(|(_, fh)| fh.dirty)
                .map(|(id, _)| *id)
                .collect()
        };
        let mut flushed = 0;
        for id in dirty {
            let mut handles = self.handles_lock();
            if let Some(fh) = handles.files.get_mut(&id) {
                if fh.dirty {
                    let node = self
                        .table
                        .get(fh.node)
                        .ok_or_else(|| io_err(libc::ESTALE))?;
                    if let Some(stage) = fh.staged.as_mut() {
                        self.persist_stage(&node, stage)?;
                    }
                    fh.dirty = false;
                }
                flushed += 1;
            }
            drop(handles);
        }
        Ok(flushed)
    }

    /// Phase 6 capture: serialize the minimal faithful AgentVfs state —
    /// `"AVFSST01"` || one bincode document (version, branch, tree root,
    /// optional commit target, mount_time, table and handles). The caller
    /// runs quiesce first (flush-all-dirty → `commit()`), so the committed
    /// ref provably equals the WorkingTree's merged view. `root` is resolved
    /// through the current ref at save time and keeps its tree-hash meaning
    /// for memsnap and WorkingTree rebuilds. A dirty
    /// handle at capture means the boundary was violated and fails the save
    /// (staged/dirty otherwise serialize as None/false). Takes the control
    /// mutex; handles/table/store are read sequentially under it (the
    /// Phase 5 lock order, never nested).
    pub fn save_state(&self) -> io::Result<Vec<u8>> {
        let control = self.control_lock();
        // Phase 21 §6: window content is uncommitted until ingested, and
        // fork captures carry committed state only — never capture with a
        // dirty scratch outstanding. Force ingestion + commit first (the
        // gate flows already checkpoint pre-capture, making this a no-op
        // there; the force covers the bare-save_state path). Scratch state
        // is not handle state, so the dirty-handle assertion below stands.
        //
        // Phase 23 gate23-P2: this path must NEVER fetch the window dirty
        // bitmap. save_state runs inside FC's synchronous snapshot/create
        // flow, so a fetch here is a circular wait — the fetch is a
        // synchronous HTTP callback into the very FC that is synchronously
        // waiting for this state blob (vmm lock held), broken only by the
        // 5 s read timeout. And the timeout's conservative fallback would
        // then filter candidates by the flags alone, MISSING bitmap-only
        // dirt (flags cleared by a recent tracked commit, mapping still
        // live — the normal Phase 22/23 state), so the fork resumed from
        // the snapshot would silently serve pre-write window content (the
        // DAX window lives outside the RAM image). Instead: re-arm every
        // live-write scratch dirty and ingest with no socket — the
        // whole-file pass covers every mapping that could hold uncommitted
        // window writes (Phase 21's capture-exactness guarantee, at the
        // recorded cost of whole-file-ingesting live-write scratches).
        for r in self.dax_scratch.lock().unwrap().values_mut() {
            if r.live_write {
                r.dirty = true;
            }
        }
        if ingest_dirty_dax_scratches(
            &self.wt,
            &self.store,
            &self.table,
            &self.dax_scratch,
            &self.ingest_ctx,
            &self.dax_maps,
            None,
        )?
        .ingested
            > 0
        {
            let mut written = Vec::new();
            let root = serialize_working_tree_v2(&self.wt, &self.store, &mut written, None)
                .map_err(map_cas)?;
            publish_tree_commit(&self.store, &control.branch, root)?;
        }
        let target = self
            .store
            .read_ref(&control.branch)
            .map_err(map_cas)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "agentvfs: save_state on never-committed branch '{}' (quiesce commits first)",
                        control.branch
                    ),
                )
            })?;
        let root = self.store.tree_root_for_ref(&target).map_err(map_cas)?;
        let commit = if self.store.object_tag(&target).map_err(map_cas)?.as_slice() == COMMIT_TAG {
            Some(target)
        } else {
            None
        };
        let handles = {
            let handles = self.handles_lock();
            for (id, fh) in &handles.files {
                if fh.dirty {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("agentvfs: save_state with dirty handle {id} (quiesce violated)"),
                    ));
                }
            }
            HandlesState {
                next: handles.next,
                // Staged buffers do not ride the blob (a Some(clean) buffer
                // equals tree content anyway); fallback_blob does.
                files: handles
                    .files
                    .iter()
                    .map(|(id, fh)| {
                        (
                            *id,
                            FileHandle {
                                node: fh.node,
                                writable: fh.writable,
                                append: fh.append,
                                sync: fh.sync,
                                staged: None,
                                dirty: false,
                                noflush: fh.noflush,
                                fallback_blob: fh.fallback_blob,
                            },
                        )
                    })
                    .collect(),
                dirs: handles
                    .dirs
                    .iter()
                    .map(|(id, dh)| {
                        (
                            *id,
                            DirHandle {
                                node: dh.node,
                                entries: dh
                                    .entries
                                    .iter()
                                    .map(|e| DirSnapEntry {
                                        name: e.name.clone(),
                                        nodeid: e.nodeid,
                                        type_: e.type_,
                                    })
                                    .collect(),
                            },
                        )
                    })
                    .collect(),
            }
        };
        let blob = StateBlob {
            version: STATE_BLOB_VERSION,
            branch: control.branch.clone(),
            root,
            mount_time: self.mount_time(),
            table: TableState {
                next: self.table.next_id(),
                allocated: self.table.allocated_count(),
                nodes: self.table.snapshot_all(),
            },
            handles,
            dax_mappings: self
                .dax_maps
                .lock()
                .unwrap()
                .values()
                .copied()
                .collect(),
            commit,
        };
        let mut out = STATE_BLOB_MAGIC.to_vec();
        // bincode, not JSON — see STATE_BLOB_VERSION v4 note (the JSON
        // array-per-byte encoding was the >256MB desktop-blob blow-up)
        bincode::serialize_into(&mut out, &blob).map_err(io::Error::other)?;
        Ok(out)
    }

    /// Phase 6 fork: install a `save_state` blob into this filesystem —
    /// compare-and-swap the child-local ref to the blob's commit target (a v4
    /// blob falls back to its tree root), attach a lazy CAS base from the
    /// blob's tree root, and install the inode and handle tables VERBATIM
    /// (nodeids, generations, refcounts,
    /// handle ids — the resumed kernel's dentries/fds/cookies match
    /// exactly). Branch and `mount_time` come from the blob. Magic and
    /// version are validated before anything moves (InvalidData on
    /// mismatch; a rejected blob leaves all state untouched). Apply runs
    /// under the control mutex with the Phase 5 lock order — the handles
    /// guard is held across the locked rebuild, matching `swap_tree`.
    pub fn restore_state(&self, blob: &[u8]) -> io::Result<()> {
        let payload = blob.strip_prefix(STATE_BLOB_MAGIC.as_slice()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "agentvfs: state blob: bad magic",
            )
        })?;
        let state = decode_state_blob(payload)?;
        if !(STATE_BLOB_MIN_VERSION..=STATE_BLOB_VERSION).contains(&state.version) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "agentvfs: state blob: version {} (want {STATE_BLOB_MIN_VERSION}..={STATE_BLOB_VERSION})",
                    state.version
                ),
            ));
        }
        let state_commit = match std::env::var("AGENTVFS_RUNTIME_COMMIT") {
            Ok(hex) => Some(hex_to_hash_strict(&hex).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid runtime commit override")
            })?),
            Err(std::env::VarError::NotPresent) => state.commit,
            Err(error) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("agentvfs: read runtime commit override: {error}"),
                ))
            }
        };
        if let Some(commit) = state_commit {
            let commit_root = self.store.tree_root_for_ref(&commit).map_err(map_cas)?;
            if commit_root != state.root {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "agentvfs: state blob commit {} names tree {}, but blob root is {}",
                        hash_to_hex(&commit),
                        hash_to_hex(&commit_root),
                        hash_to_hex(&state.root)
                    ),
                ));
            }
        }
        let mut control = self.control_lock();
        let expected = self.store.read_ref(&state.branch).map_err(map_cas)?;
        let target = state_commit.unwrap_or(state.root);
        crate::retention::retain_ref_history(&self.store, &state.branch, expected).map_err(map_cas)?;
        if !self
            .store
            .compare_and_swap_ref(&state.branch, expected, &target)
            .map_err(map_cas)?
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("agentvfs: branch '{}' changed during restore", state.branch),
            ));
        }
        let mut handles = self.handles_lock();
        self.wt.attach_lazy_locked(
            state.root,
            Arc::new(StorePageSource::new(self.store.clone())),
        )?;
        // Handle table wholesale: next verbatim; files deserialize with
        // staged None / dirty false (serde-skip defaults); dirs verbatim.
        handles.next = state.handles.next;
        handles.files = state.handles.files.into_iter().collect();
        handles.dirs = state.handles.dirs.into_iter().collect();
        drop(handles);
        // Inode table wholesale: by_id from the node list, by_key rebuilt
        // from the non-deleted nodes, counters verbatim.
        self.table.install(InodeTable::restore(
            state.table.nodes,
            state.table.next,
            state.table.allocated,
        ));
        control.branch = state.branch;
        self.mount_time.store(state.mount_time, Ordering::Relaxed);
        // Phase 21: the wholesale table install retires every pre-restore
        // node id — a stale scratch registry entry (and its file) must not
        // be re-adopted for a colliding id. Re-materialization happens on
        // demand via `dax_scratch_ensure` / `restore_dax_mappings`.
        {
            let mut reg = self.dax_scratch.lock().unwrap();
            for rec in reg.values() {
                let _ = std::fs::remove_file(&rec.path);
            }
            reg.clear();
        }
        // Phase 17: the wholesale table/tree install invalidates every
        // opendir snapshot cache (the restored nodes carry empty caches;
        // the epoch bump covers any node still held by id).
        self.tree_epoch.fetch_add(1, Ordering::Relaxed);
        // DAX mappings ride the blob but are re-established only once the
        // backend-req channel exists — the daemon calls
        // `restore_dax_mappings` when both halves are present.
        *self.pending_dax_restore.lock().unwrap() = state.dax_mappings;
        Ok(())
    }

    /// The shared body of `rollback` and `branch_select`: rebuild and
    /// publish the tree for `root` under one WorkingTree lock hold (the
    /// mutation barrier — concurrent mutations block rather than being
    /// acknowledged and discarded), optionally advance `advance_branch`'s
    /// ref, drop staged write state (handles stay open; post-swap reads
    /// resolve from the new tree, writes re-stage from it), and bump every
    /// live node's generation. Callers hold the control mutex.
    ///
    /// Lock nesting: the handles guard is taken BEFORE the rebuild and held
    /// across it, matching `write()`'s own nesting (handles -> tree ->
    /// store; vfs.rs `fn write` holds the guard across `derive_stage`).
    /// Taking the tree lock first would invert against a writer blocked in
    /// `wt.lookup` with the handles guard held. Held across the rebuild, the
    /// guard also stops a racing write from re-staging old-tree content onto
    /// the new tree mid-swap.
    fn swap_tree(&self, root: &Hash, advance_branch: Option<(&str, Option<Hash>)>) -> io::Result<()> {
        self.swap_rebuild(root, advance_branch)?;
        // Conservative atomic invalidation: bump every live node (root
        // included). An unchanged node costs one revalidation; a missed
        // change is a correctness bug. For the callers without a delta
        // (restore-envelope rollback, branch_select) this stays the rule;
        // `rollback_with_delta` invalidates precisely instead (Phase 38).
        self.table.bump_generations(&|n: &Node| !n.deleted);
        Ok(())
    }

    /// The swap's shared body: WorkingTree rebuild + handle reset + branch
    /// advance + DAX scratches + the orphan sweep + the tree epoch. The
    /// invalidation policy rides on top (`swap_tree` bumps everything;
    /// `rollback_with_delta` bumps exactly the delta's paths). Uninstrumented
    /// — the plain-swap callers (plain rollback, branch_select, ...) keep
    /// the rb.* sub-leg rows empty.
    fn swap_rebuild(&self, root: &Hash, advance_branch: Option<(&str, Option<Hash>)>) -> io::Result<()> {
        self.swap_rebuild_impl(root, advance_branch, false, None, None, None)
    }

    /// `swap_rebuild` with the rb.* sub-leg timers on — the delta-rollback
    /// path ONLY, so the sub-leg rows price the in-place rollback's swap
    /// and nothing else. rb.swap (the caller's leg) is the TOTAL wall;
    /// rb.pre_size / rb.rebuild / rb.dax / rb.orphan nest inside it.
    fn swap_rebuild_legs(
        &self,
        root: &Hash,
        advance_branch: Option<(&str, Option<Hash>)>,
        clean_expected: Option<Hash>,
    ) -> io::Result<()> {
        self.swap_rebuild_impl(root, advance_branch, true, None, None, clean_expected)
    }

    /// `swap_rebuild_legs` with the pre-swap size probe NARROWED to
    /// `changed` (∪ staged/dirty handles) — the live-Merkle arm ONLY: the
    /// sparse diff proves every path outside the set survives the swap
    /// entry-identical, so its size cannot shrink and probing it is pure
    /// waste. `changed` is the sparse before∪after KEY set (tombstones
    /// included); `snapshot` is the ORIGINAL `merkle_snapshot` the diff
    /// ran against — the final check's identity and delta-diff input.
    /// `changed = None` degrades to the legacy full scan and ignores
    /// `snapshot`.
    fn swap_rebuild_legs_changed(
        &self,
        root: &Hash,
        advance_branch: Option<(&str, Option<Hash>)>,
        changed: Option<&std::collections::BTreeSet<Vec<u8>>>,
        snapshot: Option<&crate::working_tree::MerkleSnapshot>,
        clean_expected: Option<Hash>,
    ) -> io::Result<()> {
        debug_assert_eq!(changed.is_some(), snapshot.is_some());
        self.swap_rebuild_impl(root, advance_branch, true, changed, snapshot, clean_expected)
    }

    /// The shared impl behind the wrappers. `legs=false` never
    /// constructs a `StageTimer` and never reads the census (`then` skips
    /// the closure); `legs=true` starts each timer at its own leg and drops
    /// it at the leg's end — the `?` early returns record the failed leg
    /// and propagate unchanged. The legs hold no locks; the lock schedule
    /// and the error order are byte-for-byte the uninstrumented swap's.
    /// `changed` (the live-Merkle arm) narrows the pre-swap size probe to
    /// the sparse-changed paths plus the staged/dirty-handle nodes, then
    /// re-checks ONCE under the handles hold (see below); None (every
    /// other caller) keeps the full per-node scan with no final pass.
    fn swap_rebuild_impl(
        &self,
        root: &Hash,
        advance_branch: Option<(&str, Option<Hash>)>,
        legs: bool,
        changed: Option<&std::collections::BTreeSet<Vec<u8>>>,
        snapshot: Option<&crate::working_tree::MerkleSnapshot>,
        clean_expected: Option<Hash>,
    ) -> io::Result<()> {
        // Phase 39 stale-write shrink window: snapshot every live regular
        // file's size BEFORE the rebuild so the post-rebuild pass can name
        // the files the swap SHRANK. A write offset computed from pre-swap
        // guest state (cached i_size, a kept-open fd's f_pos) can point past
        // the rewound EOF for up to the guest's revalidation envelope —
        // stage_write would zero-extend the gap (the rewound-log NUL hole,
        // the p40 spike). Scratch nodes are excluded: their sizes ride the
        // Phase 21 DAX machinery (re-materialized below). The probe runs
        // per LIVE NODE and reads only mode+size, so it must not pay
        // st_nlink (need_nlink=false — see overlay_stat): a marked
        // hardlink member's group scan is O(tree) with an unmemoized attrs
        // store read per entry, and H marked nodes x T entries per swap
        // made a conda-scale rollback an hour-class 100%-CPU spin (the
        // OSWorld 023 reset hang).
        // The narrowed arm (changed=Some, live-Merkle only): one SHORT
        // handles hold names the nodes carrying STAGED or DIRTY write
        // state — the swap drops both, and attr_for overlays the staged
        // length, so such a file's pre-swap size can exceed its post-swap
        // size even at a path the sparse diff never named (an empty
        // changed set with a staged writer must still probe). The hold
        // releases before the per-node probes.
        //
        // rb.pre_size leg: the WHOLE pre-rebuild probe prices into ONE
        // timer — the initial collection, the mid-swap racer hook, the
        // handles/identity guard acquisition, and the narrowed final
        // check. The rebuild itself prices into rb.rebuild, never here:
        // the timer drops at this block's close while the guards ESCAPE
        // it and live on into p124 / the rebuild.
        let (pre_swap_sizes, mut handles, _identity) = {
            let _leg = legs.then(|| crate::census::stage(crate::census::Stage::RbPreSize));
            let mut pre_swap_sizes: Vec<(u64, u64)> = Vec::new();
            let mut initially_probed: std::collections::BTreeSet<u64> =
                std::collections::BTreeSet::new();
            let staged_dirty: std::collections::BTreeSet<u64> = match changed {
                None => std::collections::BTreeSet::new(),
                Some(_) => self
                    .handles_lock()
                    .files
                    .values()
                    .filter(|fh| fh.staged.is_some() || fh.dirty)
                    .map(|fh| fh.node)
                    .collect(),
            };
            for id in self.table.live_ids_matching(&|n: &Node| !n.scratch) {
                let Some(node) = self.table.get(id) else {
                    continue;
                };
                // Narrowed arm: only the sparse-changed paths and the
                // staged/dirty writers reach attr_for — every other path
                // survives the swap entry-identical (the sparse oracle), so
                // its size cannot shrink. Legacy arms (changed=None):
                // today's full scan, byte-for-byte.
                if let Some(changed) = changed {
                    if !changed.contains(node.path.as_slice()) && !staged_dirty.contains(&id) {
                        continue;
                    }
                    initially_probed.insert(id);
                }
                self.pre_swap_size_probes.fetch_add(1, Ordering::Relaxed);
                let Ok(st) = self.attr_for(&node, false) else {
                    continue;
                };
                if (st.st_mode & libc::S_IFMT) == libc::S_IFREG {
                    pre_swap_sizes.push((id, st.st_size as u64));
                }
            }
            // Test-only mid-swap racer: fired after the initial probe and
            // before the final check — precisely the gap where a FIRST write
            // / no-handle SIZE change on an originally-unchanged path lands.
            // The hook is a leaf mutex; the closure may take handles/table/wt
            // (none of which touch it).
            {
                let hook = self
                    .final_probe_hook
                    .lock()
                    .expect("final probe hook mutex poisoned");
                if let Some(hook) = hook.as_deref() {
                    hook(self);
                }
            }
            let handles = self.handles_lock();
            // R1: the narrowed arm's identity barrier. rename_file/rename_dir
            // serialize on the IDENTITY lock (not handles), so a rename could
            // otherwise interleave between the final check below and the
            // rebuild — planting a delta entry the check cannot see and the
            // rebuild then discards. Take identity here and hold through the
            // p124 drops and the rebuild. Lock order: handles → identity (the
            // established direction — every identity section in this file
            // takes table/wt/store under it, never handles, so no cycle), and
            // identity → wt for the check's merkle_snapshot and the rebuild's
            // publish (the documented order). Released right after the
            // rebuild, BEFORE the root replant / shrink loop / DAX legs — the
            // post-rebuild path can reach copy_up, which takes identity
            // itself. Legacy/pack/fallback (changed/snapshot None) take no
            // identity: their full-scan probe is unchanged. (The pre-rebuild
            // hook fires LATER — immediately before the rebuild, after p124 —
            // see below.)
            let _identity = (clean_expected.is_some() || matches!((changed, snapshot), (Some(_), Some(_))))
                .then(|| self.identity_lock());
            if clean_expected.is_some() {
                if let Some((handle, _)) = handles.files.iter().find(|(_, file)| file.writable) {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!(
                            "agentvfs: merge-back requires no writable FUSE handles (handle {handle} is open)"
                        ),
                    ));
                }
                let writable_dax = self.dax_maps.lock().unwrap().values().any(|map| map.writable);
                let dirty_scratch = self
                    .dax_scratch
                    .lock()
                    .unwrap()
                    .values()
                    .any(|scratch| {
                        scratch.dirty
                            || scratch.fuse_dirty
                            || scratch.live_write
                            || scratch.defer_truncate_to.is_some()
                    });
                if writable_dax || dirty_scratch {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "agentvfs: merge-back requires no writable DAX mappings or dirty scratches",
                    ));
                }
            }
            // The narrowed arm's FINAL check (live-Merkle only), under the
            // same handles hold the rebuild runs under: every handle-carrying
            // writer (write / flush / release / O_TRUNC, the staged and delta
            // mutators) blocks on this guard until after the tree swap, so
            // what this check sees is exactly what the rebuild will discard —
            // no new writer window between check and rebuild. Two candidate
            // sources the initial probe cannot have covered:
            //   - the WorkingTree delta GROWN or CHANGED since the snapshot
            //     (a first write that already flushed, or a no-handle SIZE
            //     setattr — neither leaves a staged trace to scan);
            //   - the CURRENT staged/dirty nodes (a first write still staged
            //     at check time).
            // The snapshot identity must still hold — same base root AND the
            // same base map allocation (the diff is meaningless against a
            // republished base) — else the arm conservatively falls back to
            // the FULL probe under this same guard. ONE pass, no rescan loop:
            // the hold makes the check point-in-time complete, and nodes the
            // initial pass already probed are never re-probed.
            if let (Some(_changed), Some(snap)) = (changed, snapshot) {
                match self.wt.try_merkle_snapshot()? {
                    Some((root2, base2, delta2))
                        if root2 == snap.0 && Arc::ptr_eq(&base2, &snap.1) =>
                    {
                        let mut fresh: std::collections::BTreeSet<Vec<u8>> =
                            std::collections::BTreeSet::new();
                        for (p, e2) in &delta2 {
                            if snap.2.get(p) != Some(e2) {
                                fresh.insert(p.clone());
                            }
                        }
                        let mut candidates: std::collections::BTreeSet<u64> = self
                            .table
                            .live_ids_matching(&|n: &Node| {
                                !n.scratch && fresh.contains(n.path.as_slice())
                            })
                            .into_iter()
                            .collect();
                        for fh in handles.files.values() {
                            if fh.staged.is_some() || fh.dirty {
                                candidates.insert(fh.node);
                            }
                        }
                        for id in candidates {
                            if initially_probed.contains(&id) {
                                continue;
                            }
                            let Some(node) = self.table.get(id) else {
                                continue;
                            };
                            self.pre_swap_size_probes.fetch_add(1, Ordering::Relaxed);
                            if let Ok(st) = self.attr_for_with_handles(&node, false, &handles) {
                                if (st.st_mode & libc::S_IFMT) == libc::S_IFREG {
                                    pre_swap_sizes.push((id, st.st_size as u64));
                                }
                            }
                        }
                    }
                    _ => {
                        // Snapshot identity lost mid-swap (base republished):
                        // the sparse diff no longer describes the live tree,
                        // so re-probe EVERYTHING under this guard.
                        pre_swap_sizes.clear();
                        for id in self.table.live_ids_matching(&|n: &Node| !n.scratch) {
                            let Some(node) = self.table.get(id) else {
                                continue;
                            };
                            self.pre_swap_size_probes.fetch_add(1, Ordering::Relaxed);
                            if let Ok(st) = self.attr_for_with_handles(&node, false, &handles) {
                                if (st.st_mode & libc::S_IFMT) == libc::S_IFREG {
                                    pre_swap_sizes.push((id, st.st_size as u64));
                                }
                            }
                        }
                    }
                }
            }
            (pre_swap_sizes, handles, _identity)
        };
        // p124: drop the ATTR_UPDATE coalescer's buffered offers at the
        // swap point. They carry PRE-swap attrs (a mutator's restamped dir
        // offered microseconds before GO); a stale offer flushing after
        // the swap's INVAL batch re-arms the guest's cached attrs with
        // pre-swap values — the torn stale-view shape (the sympy
        // opposite-direction report). Offers made after this point carry
        // post-swap attrs and flush normally; a dropped offer costs the
        // guest its regular TTL revalidation.
        let _ = self.attr_updates.take_batch();
        // p124-sig4: and drop the channel's QUEUED-UNDELIVERED attr-only
        // batches. The p122 drained rollback SIGSTOPs the guest's notify
        // worker, so queued pre-swap attr refreshes apply BEFORE the
        // swap's INVAL batch at GO — the worker catches up in queue order
        // and the INVAL lands behind a replay of stale freshness, past
        // the guest's probe margin (the +6 ms PRESENT / +137 ms heal
        // signature). Kind-3 payloads are freshness-only; their loss
        // degrades to the TTL backstop. INVAL/INVAL_ALL/mixed queued
        // batches survive. Lock note: the sink clone + the channel's
        // short `inner` hold nest under the control lock, but the drop
        // never takes the vring-0 guard (no completion), so the
        // push-path rule (channel locks never under control) is not
        // inverted.
        let dropped_pending = {
            let sink = self
                .notify_sink
                .lock()
                .expect("notify_sink mutex poisoned")
                .clone();
            sink.map(|s| s.drop_pending_attr_updates()).unwrap_or(0)
        };
        if dropped_pending > 0 && p124_debug() {
            warn!(
                "[P124DEBUG] swap dropped {dropped_pending} queued ATTR_UPDATE batch(es)"
            );
        }
        // p123: the ROOT dir's live attrs entry survives the swap. "/" is
        // the tree itself — no committed tree can carry it (the serializer
        // skips the root vpath, tree_serialize pass 1 `name.is_empty()`),
        // so the rebuild always drops it; but the root NODE keeps the
        // Overlay backing `restamp_dir`'s copy-up gave it, and an Overlay-
        // backed node with no WT entry answers ESTALE on every attr read
        // (the swap-time ESTALE storm the p123 fix initially caused).
        // Re-plant the pre-swap entry: session state, not committed state
        // (deltas filter "/" — `tree_delta::overlay_map`; commits skip it).
        let root_entry = self.wt.try_lookup_raw(b"/")?;
        // Test-only R1 probe: fired INSIDE the narrowed barrier — p124
        // done, root_entry taken, identity + handles still held, and the
        // rebuild is the very next statement. THIS position is what proves
        // the final-check→rebuild window fully barriered (a hook at
        // identity-acquisition time could not). Narrowed only —
        // legacy/pack/fallback have no barrier and never fire it.
        if matches!((changed, snapshot), (Some(_), Some(_))) {
            let hook = self
                .pre_rebuild_hook
                .lock()
                .expect("pre-rebuild hook mutex poisoned");
            if let Some(hook) = hook.as_deref() {
                hook(self);
            }
        }
        // rb.rebuild leg: the CAS-tree → in-memory pass ONLY — the root
        // replant above/below, the handle reset, and the ref write price
        // elsewhere (the surgical-rebuild read is rb.rebuild/rb.swap).
        {
            let _leg = legs.then(|| crate::census::stage(crate::census::Stage::RbRebuild));
            if let Some(expected) = clean_expected {
                let (branch, target) = advance_branch.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "agentvfs: clean merge-back must name a branch and commit",
                    )
                })?;
                let current = self.store.read_ref(branch).map_err(map_cas)?;
                if current != Some(expected) && current != target {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!("agentvfs: merge-back branch '{branch}' changed before tree rebuild"),
                    ));
                }
                let head = current.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::WouldBlock, "agentvfs: merge-back branch is unborn")
                })?;
                let committed_root = self.store.tree_root_for_ref(&head).map_err(map_cas)?;
                let committed = crate::tree_delta::effective(&self.store, &committed_root)?;
                let resumed_target = if current == Some(expected) && target != current {
                    Some(crate::tree_delta::effective(&self.store, root)?)
                } else {
                    None
                };
                rebuild_working_tree_locked_checked(root, &self.store, &self.wt, |live| {
                    let dirty = crate::tree_delta::delta_of(
                        &self.store,
                        &committed,
                        &live,
                        &mut |_| Ok(None),
                    )?;
                    if dirty.is_empty() {
                        return Ok(());
                    }
                    if let Some(target) = resumed_target.as_ref() {
                        let remaining = crate::tree_delta::delta_of(
                            &self.store,
                            target,
                            &live,
                            &mut |_| Ok(None),
                        )?;
                        if remaining.is_empty() {
                            return Ok(());
                        }
                    }
                    Err(CasError::Io(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!(
                            "agentvfs: merge-back requires a clean working tree ({} live changes)",
                            dirty.len()
                        ),
                    )))
                })
                .map_err(map_cas)?;
            } else {
                rebuild_working_tree_locked(root, &self.store, &self.wt).map_err(map_cas)?;
            }
        }
        // R1: the identity barrier's job is done — the tree is published.
        // Release BEFORE the root replant / shrink loop / DAX legs: the
        // post-rebuild path can reach copy_up, which takes identity itself
        // (holding it here would self-deadlock). On the rebuild's `?`
        // error path the guard drops with the scope, as normal.
        drop(_identity);
        if let Some(e) = root_entry {
            self.wt.upsert(b"/", e);
        }
        // The inode table resets with the swap; depth state re-derives from
        // the new lineage's lookups.
        crate::census_detail::clear_depth();
        for fh in handles.files.values_mut() {
            fh.staged = None;
            fh.dirty = false;
        }
        {
            let mut window = self
                .shrink_window
                .lock()
                .expect("shrink_window mutex poisoned");
            window.clear();
            // The backstop covers the guest's worst-case revalidation
            // (entry_timeout + one use interval of the measured writers);
            // the evidence hooks close entries far earlier in practice.
            // p120: the deadline derives from the EFFECTIVE timeouts
            // (`reply_timeouts`), not the configured ones — deliberate,
            // owner's call, recorded. If the reply TTLs lift to
            // NOTIFY_TTL_SECS while this window stayed at the
            // configured ~2 s, the guest could hold a stale cached
            // i_size for up to 30 s past the swap while the window (the
            // only guard against the gapped-write zero-extension, the
            // rewound-log NUL hole) had closed — the p39 class would
            // reopen. Stretching the window with the same TTLs preserves
            // p39's invariant (the window outlives the worst-case cache)
            // at p39's own recorded price: deliberate real zeros past a
            // just-shrunk file's prefix get stripped for longer —
            // bounded by 2×NOTIFY_TTL_SECS + slack, named in p39's
            // residual set. The window still closes ONLY on its
            // backstop deadline, never on push evidence (p39's rule).
            let (entry_timeout, attr_timeout) = self.reply_timeouts();
            let deadline = std::time::Instant::now()
                + attr_timeout.max(entry_timeout) * 2
                + SHRINK_WINDOW_SLACK;
            for (id, old_size) in pre_swap_sizes {
                let Some(node) = self.table.get(id) else {
                    continue;
                };
                // A node the swap orphaned (rollback-deleted path, or a
                // base-only restore the attr probe can no longer resolve)
                // is not a shrink — the orphan sweep / ESTALE own those.
                // need_nlink=false, same per-node sweep argument as above.
                // Probe under the handles guard this leg already holds:
                // attr_for would re-take it (self-deadlock), and taking
                // handles WHILE holding shrink_window inverts the write
                // path's handles -> shrink_window order — a deadlock with a
                // concurrent write (the p39 shrink-window leg).
                let Ok(st) = self.attr_for_with_handles(&node, false, &handles) else {
                    continue;
                };
                if (st.st_mode & libc::S_IFMT) == libc::S_IFREG && (st.st_size as u64) < old_size {
                    window.insert(id, (st.st_size as u64, deadline));
                }
            }
            self.shrink_window_active
                .store(!window.is_empty(), Ordering::Relaxed);
        }
        drop(handles);
        if let Some((branch, target)) = advance_branch {
            reset_ref_to_target(&self.store, branch, *root, target)?;
        }
        // Phase 21 §7 rollback coherence under live mappings: scratch files
        // backing live WRITE mappings would keep serving pre-rollback bytes
        // (there is no daemon-initiated guest unmap in virtio-fs DAX), so
        // every scratch is re-materialized IN PLACE from the new tree (or
        // zeroed when its node is absent) before the generation bump makes
        // the guest revalidate. Window pages are MAP_SHARED — the swap is
        // immediately guest-visible, no page cache between.
        // rb.dax / rb.orphan legs: the scratch re-materialization and the
        // orphan sweep, the tail legs of the swap wall.
        {
            let _leg = legs.then(|| crate::census::stage(crate::census::Stage::RbDax));
            self.dax_rollback_scratches()?;
        }
        {
            let _leg = legs.then(|| crate::census::stage(crate::census::Stage::RbOrphan));
            self.drain_swap_orphans()?;
        }
        // Phase 17: the tree swap invalidates every opendir snapshot cache
        // (per-node dir_versions are untouched; the epoch mismatch forces
        // rebuild on next opendir).
        self.tree_epoch.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Phase 39: the node's REWOUND SIZE while it sits inside the post-swap
    /// shrink window (the anchor for the stale-write collapse and the
    /// stale-view flush reconstruction — see the `shrink_window` field
    /// docs), None outside it. Lazily evicts the expired entry on a miss.
    fn shrink_window_rewound(&self, node: u64) -> Option<u64> {
        if !self.shrink_window_active.load(Ordering::Relaxed) {
            return None;
        }
        let mut window = self
            .shrink_window
            .lock()
            .expect("shrink_window mutex poisoned");
        match window.get(&node) {
            Some(&(rewound, deadline)) if std::time::Instant::now() < deadline => Some(rewound),
            Some(_) => {
                window.remove(&node);
                if window.is_empty() {
                    self.shrink_window_active.store(false, Ordering::Relaxed);
                }
                None
            }
            None => None,
        }
    }

    /// Phase 38: a tree swap can orphan live nodes. An overlay-backed node
    /// whose path is absent from the NEW WorkingTree (a rollback-deleted
    /// path, or one the swap un-hid back to the base image — `wt.lookup`
    /// filters tombstones) would otherwise stay "live" FOREVER:
    /// mark_deleted rides guest unlinks only, so swap-orphaned nodes never
    /// drain and the table's bound (the live tree plus draining zombies)
    /// breaks. Sweep them to deleted with no snapshot: open handles keep
    /// serving from the open-time fallback_blob, the node drains on
    /// forget. Base-backed nodes are never swap-orphaned (the image is
    /// immutable); scratch-backed nodes (Phase 21 DAX windows) keep their
    /// lifetime to the mapping machinery. POSIX unlink semantics for a
    /// swap-deleted path: old bytes for existing opens, ENOENT for new
    /// lookups.
    fn drain_swap_orphans(&self) -> io::Result<()> {
        self.wt.materialize_base()?;
        // scratch-backed nodes (Phase 21 DAX windows) are EXCLUDED: their
        // lifetime belongs to the mapping machinery (a base-only scratch
        // node with a live WRITE mapping must survive the swap — the
        // re-materialization step above serves it from the new tree).
        let orphans = self.table.live_ids_matching(&|n: &Node| {
            n.backing == Backing::Overlay
                && !n.scratch
                && self.wt.lookup(&n.path).is_none()
        });
        for id in orphans {
            self.table.mark_deleted(id, None);
        }
        Ok(())
    }

    fn control_lock(&self) -> std::sync::MutexGuard<'_, ControlState> {
        self.control.lock().expect("control mutex poisoned")
    }

    /// Spawn the auto-checkpoint thread when `interval_secs` > 0 (default 0
    /// = off; a tuning knob, not part of the durability contract).
    fn start_checkpoint_thread(&self, interval_secs: u64) -> io::Result<()> {
        if interval_secs == 0 {
            return Ok(());
        }
        let handle = self.checkpoint_handle();
        let interval = Duration::from_secs(interval_secs);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let join = std::thread::Builder::new()
            .name("agentvfs-checkpoint".to_string())
            .spawn(move || checkpoint_loop(handle, interval, stop_flag))?;
        let mut slot = self
            .checkpoint_thread
            .lock()
            .expect("checkpoint thread mutex poisoned");
        *slot = Some(CheckpointThread {
            stop,
            join: Some(join),
        });
        Ok(())
    }

    /// Stop the auto-checkpoint thread, if any. Idempotent; called by
    /// `destroy()` and by Drop.
    fn stop_checkpoint_thread(&self) {
        let taken = self
            .checkpoint_thread
            .lock()
            .expect("checkpoint thread mutex poisoned")
            .take();
        if let Some(t) = taken {
            t.stop.store(true, Ordering::Relaxed);
            if let Some(join) = t.join {
                let _ = join.join();
            }
        }
    }

    /// 17-F2: spawn the deferred Tier-2 flusher when armed (no-op at 0).
    fn start_defer_flusher(&self) {
        if self.defer_fsync_ms == 0 {
            return;
        }
        let interval = Duration::from_millis(self.defer_fsync_ms.max(1));
        let store = self.store.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let join = std::thread::Builder::new()
            .name("agentvfs-tier2-flusher".to_string())
            .spawn(move || defer_flush_loop(store, interval, stop_flag))
            .expect("spawn tier-2 flusher");
        let mut slot = self
            .defer_flusher
            .lock()
            .expect("defer flusher mutex poisoned");
        *slot = Some(CheckpointThread {
            stop,
            join: Some(join),
        });
    }

    /// Stop the 17-F2 flusher, if any. Idempotent; called by `destroy()`.
    /// The caller follows with a synchronous `tier2_fsync` (clean-unmount
    /// flush), so the deferred window closes at destroy.
    fn stop_defer_flusher(&self) {
        let taken = self
            .defer_flusher
            .lock()
            .expect("defer flusher mutex poisoned")
            .take();
        if let Some(t) = taken {
            t.stop.store(true, Ordering::Relaxed);
            if let Some(join) = t.join {
                let _ = join.join();
            }
        }
    }

    fn handles_lock(&self) -> std::sync::MutexGuard<'_, HandleTable> {
        self.handles.lock().expect("HandleTable mutex poisoned")
    }

    fn identity_lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.identity.lock().expect("identity mutex poisoned")
    }

    /// Identity-section revalidation (Phase 14): does `path` still name the
    /// file `node` resolved as? Publishers call this inside the identity
    /// lock before severing or moving, so an op racing a rename linearizes
    /// after it (ENOENT) instead of severing a file that moved away — the
    /// rename-vs-op aliasing the multi-worker protocol forbids.
    fn recheck_node(&self, node: &Node, path: &[u8], rafs_path: &[u8]) -> io::Result<Recheck> {
        let fresh = self.table.get(node.id).ok_or_else(|| io_err(libc::ESTALE))?;
        if fresh.deleted {
            return Ok(Recheck::Gone);
        }
        let cur = self.wt.try_lookup_raw(path)?;
        match (&fresh.key, cur) {
            (NodeKey::Base(_), cur) => {
                // Still base-backed iff no REAL entry shadows the path. A
                // synthesized virtual ancestor dir (ensure_ancestors) is
                // transparent to identity — the child_identity rule — so the
                // base twin keeps resolving beneath it; anything else (real
                // entry, tombstone) means the path moved on.
                let transparent = match cur {
                    None => true,
                    Some(e) if e.kind == EntryKind::Tree => {
                        let block = self.read_attrs_opt(&e)?;
                        attrs_virtual(&block) && attrs_base_prefix(&block).is_none()
                    }
                    _ => false,
                };
                if transparent && self.rafs_has(rafs_path) {
                    Ok(Recheck::Base)
                } else {
                    Ok(Recheck::Gone)
                }
            }
            (NodeKey::Overlay(id) | NodeKey::OverlayShared(id), Some(e))
                if e.kind != EntryKind::Deleted =>
            {
                match read_inode_id(&self.store, &e).map_err(map_cas)? {
                    Some(eid) if eid == *id => Ok(Recheck::Overlay(e)),
                    _ => Ok(Recheck::Gone),
                }
            }
            _ => Ok(Recheck::Gone),
        }
    }

    // -- resolution --------------------------------------------------------

    /// Identity (table key, rafs_path, backing) for a child resolved through
    /// a live WorkingTree entry — shared by `resolve_node` and `dir_snapshot`
    /// so lookup and readdirplus can never disagree about a child's nodeid.
    ///
    /// A plain synthesized virtual ancestor dir (`ensure_ancestors`, marked
    /// `agentvfs.virtual`, no `base_prefix` anchor) is TRANSPARENT to
    /// identity: while the path still resolves in the base image, the child
    /// keeps the BASE identity — key `Base(rafs_ino)`, backing `Base` — the
    /// same as if the WorkingTree entry did not exist. Without this rule the
    /// first mutation under a base-backed directory flips its resolutions to
    /// a fresh `Overlay`-keyed nodeid, and the kernel — still holding the
    /// pre-mutation dentry — invalidates that dentry on the next
    /// entry-timeout revalidation (a different nodeid for the same name). A
    /// process parked in such a directory then loses its cwd:
    /// `getcwd()` → ENOENT (the agent-state agentvfs-fc matplotlib failure:
    /// the first `.pyc` write under /testbed synthesized the virtual entry,
    /// and the import's later path walks dropped the process's cwd dentry).
    ///
    /// The transparency stops where the entry carries real overlay state: a
    /// `base_prefix` anchor (renamed base dir — its RAFS location no longer
    /// matches the path) or a virtual entry with no base twin (an ancestor
    /// synthesized under a pure-overlay path).
    fn child_identity(
        &self,
        child_path: &[u8],
        child_rafs_path: &[u8],
        e: &WtEntry,
        block: &AttrsBlock,
    ) -> io::Result<(NodeKey, Vec<u8>, Backing)> {
        if e.kind == EntryKind::Tree
            && attrs_virtual(block)
            && attrs_base_prefix(block).is_none()
        {
            match self.rafs_ino_at(child_rafs_path) {
                Ok(rafs_ino) => {
                    return Ok((
                        NodeKey::Base(rafs_ino),
                        child_rafs_path.to_vec(),
                        Backing::Base(rafs_ino),
                    ));
                }
                Err(err) if err.raw_os_error() == Some(libc::EIO) => return Err(err),
                Err(_) => {} // no base twin: a genuine overlay dir
            }
        }
        // Phase 14: identity comes from the entry's inode id (attrs tag 4) —
        // invariant under rename. A missing id is store corruption (every
        // non-transparent overlay entry carries one post-migration); fail
        // loudly, never fall back to path keys.
        let id = block.inode_id.ok_or_else(|| {
            eprintln!(
                "agentvfs: overlay entry without inode id: {} (unmigrated v2 store?)",
                String::from_utf8_lossy(child_path)
            );
            io_err(libc::EIO)
        })?;
        // The shared marker (agentvfs.shared) mirrors hardlink membership so
        // sever/nlink can discriminate groups without a tree scan.
        let key = if attrs_shared(block) {
            NodeKey::OverlayShared(id)
        } else {
            NodeKey::Overlay(id)
        };
        // A renamed base directory anchors its RAFS-side location in the
        // attrs block so the fallback survives node eviction.
        let rafs_path = if e.kind == EntryKind::Tree {
            attrs_base_prefix(block).unwrap_or_else(|| child_rafs_path.to_vec())
        } else {
            child_rafs_path.to_vec()
        };
        Ok((key, rafs_path, Backing::Overlay))
    }
    /// Unlocked resolution probe (Phase 14): WorkingTree delta/base
    /// (tombstone -> Absent) then RafsSuper at the parent's `rafs_path` (the
    /// base-prefix rule). All IO happens here; the locked revalidation in
    /// `resolve_node` only re-runs map lookups and compares.
    fn probe_child(&self, parent: u64, name: &[u8]) -> io::Result<ResolveProbe> {
        let pnode = self.table.get(parent).ok_or_else(|| io_err(libc::ESTALE))?;
        if pnode.deleted {
            // The locked pass returns ENOENT without using the probe.
            return Ok(ResolveProbe::Absent { checked_parent: None });
        }
        if !self.is_dir_node(&pnode)? {
            return Err(io_err(libc::ENOTDIR));
        }
        let child_path = join_path(&pnode.path, name);
        let child_rafs_path = join_path(&pnode.rafs_path, name);
        // 1+2. WorkingTree delta -> base map (lookup_raw keeps whiteouts).
        if let Some(e) = self.wt.try_lookup_raw(&child_path)? {
            if e.kind == EntryKind::Deleted {
                return Ok(ResolveProbe::Absent { checked_parent: None });
            }
            let block = self.read_attrs_opt(&e)?;
            let (key, rafs_path, backing) =
                self.child_identity(&child_path, &child_rafs_path, &e, &block)?;
            return Ok(ResolveProbe::Overlay {
                e,
                key,
                rafs_path,
                backing,
            });
        }
        // 3. RafsSuper at the base path. Opaque dirs (mkdir over a base dir)
        // suppress the fallback entirely.
        if self.node_is_opaque(&pnode)? {
            return Ok(ResolveProbe::Absent { checked_parent: None });
        }
        match self.rafs_ino_at(&child_rafs_path) {
            Ok(ino) => Ok(ResolveProbe::Base {
                ino,
                parent_rafs_path: pnode.rafs_path,
            }),
            Err(e) if e.raw_os_error() == Some(libc::EIO) => Err(e),
            Err(_) => Ok(ResolveProbe::Absent {
                checked_parent: Some(pnode.rafs_path),
            }),
        }
    }

    /// Locked-section absence check (Phase 14): is `path` still unresolvable
    /// — tombstone, opaque parent, or no base child? Used by `resolve_node`'s
    /// Absent revalidation and by create-family probes.
    fn absent_still(&self, pnode: &Node, path: &[u8], rafs_path: &[u8]) -> io::Result<bool> {
        self.absent_still_impl(pnode, path, rafs_path, None)
    }

    fn absent_still_impl(
        &self,
        pnode: &Node,
        path: &[u8],
        rafs_path: &[u8],
        checked_parent: Option<&[u8]>,
    ) -> io::Result<bool> {
        match self.wt.try_lookup_raw(path)? {
            Some(cur) => Ok(cur.kind == EntryKind::Deleted),
            None => {
                if self.node_is_opaque(pnode)? {
                    return Ok(true);
                }
                if checked_parent == Some(pnode.rafs_path.as_slice()) {
                    // The immutable base child is still absent at this parent
                    // location; only the mutable checks above need repeating.
                    return Ok(true);
                }
                match self.rafs_ino_at(rafs_path) {
                    Ok(_) => Ok(false), // base child present
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => Err(e),
                    Err(_) => Ok(true),
                }
            }
        }
    }

    /// Full resolution of `(parent nodeid, name)` to a node (Phase 14
    /// probe/revalidation protocol): the probe runs unlocked (all IO); the
    /// identity-lock section then re-validates that the tree still matches
    /// the probe and get-or-allocates. Publishers hold the same lock across
    /// their WorkingTree publish + identity-table transitions, so every
    /// resolve linearizes wholly before or after any mutation — no
    /// interleaving mints a duplicate nodeid for one file. `take_ref` adds
    /// one kernel lookup ref to the returned node.
    fn resolve_node(&self, parent: u64, name: &[u8], take_ref: bool) -> io::Result<Node> {
        check_name(name)?;
        let mut probe = self.probe_child(parent, name)?;
        loop {
            let pnode;
            {
                let _g = self.identity_lock();
                // Re-fetch the parent under the lock: a rename re-points
                // paths inside its own critical section, and the
                // revalidation must compare against the post-rename tree.
                pnode = self.table.get(parent).ok_or_else(|| io_err(libc::ESTALE))?;
                if pnode.deleted {
                    return Err(io_err(libc::ENOENT));
                }
                let child_path = join_path(&pnode.path, name);
                let child_rafs_path = join_path(&pnode.rafs_path, name);
                match &probe {
                    ResolveProbe::Overlay {
                        e,
                        key,
                        rafs_path,
                        backing,
                    } => {
                        if let Some(cur) = self.wt.try_lookup_raw(&child_path)? {
                            if cur == *e {
                                let (node, _) = self.table.get_or_alloc(
                                    key.clone(),
                                    &child_path,
                                    rafs_path,
                                    *backing,
                                    take_ref,
                                )?;
                                return Ok(node);
                            }
                        }
                    }
                    ResolveProbe::Base {
                        ino,
                        parent_rafs_path,
                    } => {
                        if self.wt.try_lookup_raw(&child_path)?.is_none()
                            && !self.node_is_opaque(&pnode)?
                            && (parent_rafs_path.as_slice() == pnode.rafs_path.as_slice()
                                || self.rafs_ino_at(&child_rafs_path).ok() == Some(*ino))
                        {
                            let (node, _) = self.table.get_or_alloc(
                                NodeKey::Base(*ino),
                                &child_path,
                                &child_rafs_path,
                                Backing::Base(*ino),
                                take_ref,
                            )?;
                            return Ok(node);
                        }
                    }
                    ResolveProbe::Absent { checked_parent } => {
                        if self.absent_still_impl(
                            &pnode,
                            &child_path,
                            &child_rafs_path,
                            checked_parent.as_deref(),
                        )? {
                            return Err(io_err(libc::ENOENT));
                        }
                    }
                }
            }
            // Diverged between probe and lock (a publisher's section landed):
            // re-probe with fresh state and retry.
            probe = self.probe_child(parent, name)?;
        }
    }

    /// RAFS inode number at a base path, or ENOENT. `ino_from_path` reports
    /// every miss as an error; ordinary misses become ENOENT here (genuine
    /// image corruption stays EIO).
    fn rafs_ino_at(&self, rafs_path: &[u8]) -> io::Result<u64> {
        self.rafs_path_lookups.fetch_add(1, Ordering::Relaxed);
        rafs_ino_at_sb(&self.sb, rafs_path)
    }

    fn rafs_has(&self, rafs_path: &[u8]) -> bool {
        self.rafs_ino_at(rafs_path).is_ok()
    }

    /// `Some(rafs_ino)` when `e` (the live WorkingTree entry at `node.path`)
    /// is a synthesized virtual ancestor dir (`ensure_ancestors`, carrying
    /// the `agentvfs.virtual` marker) whose base location still resolves in
    /// the RAFS image. Such dirs fall through to the base for attribute and
    /// xattr reads, preserving the pre-commit no-WorkingTree-entry semantics
    /// exactly; a genuine RAFS error (image corruption) still propagates.
    fn virtual_rafs_ino(&self, node: &Node, e: &WtEntry) -> io::Result<Option<u64>> {
        if e.kind != EntryKind::Tree {
            return Ok(None);
        }
        let Some(attrs) = e.attrs else {
            return Ok(None);
        };
        if !attrs_virtual(&read_attrs_block(&self.store, &attrs).map_err(map_cas)?) {
            return Ok(None);
        }
        match self.rafs_ino_at(&node.rafs_path) {
            Ok(ino) => Ok(Some(ino)),
            Err(e) if e.raw_os_error() == Some(libc::EIO) => Err(e),
            Err(_) => Ok(None),
        }
    }

    /// Phase 14-followup: probe a freshly-minted identity for a live
    /// collision before it is published. The base derivation collides when
    /// the same inputs were minted before and that first entry was RENAMED
    /// AWAY (not deleted — deletion retires the key, so the documented
    /// delete-recreate re-derivation stays exact). A same-path live hit is
    /// re-synthesis reuse (rollback/ensure_ancestors) and keeps the base
    /// id; a different-path hit re-derives with salt 1,2,… until free.
    /// Salt 0 is always tried first, so every recorded derivation is
    /// byte-identical when no live collision exists. Both overlay key
    /// variants are probed — a plain mint must not alias a hardlink
    /// group's shared id either.
    ///
    /// Atomicity: create-family callers hold the identity critical section
    /// across probe → publish → get_or_alloc (their pre-existing shape);
    /// ensure_ancestors probes unlocked — its publishes are idempotent
    /// (same inputs, same entry), matching its pre-existing race envelope.
    ///
    /// Post-rollback: a committed salted id rides the store and is never
    /// re-derived; a TRANSIENT salted entry discarded by a rollback may
    /// re-mint with a different salt — the orphan keeps its old nodeid
    /// (retired-identity zombie semantics). That trades st_ino stability
    /// across the swap for never aliasing two live entries.
    fn collision_free_id(&self, base: Hash, path: &[u8], salted: &dyn Fn(u64) -> Hash) -> Hash {
        collision_free_id_in(&self.table, base, path, salted)
    }

    /// Chain-completeness at mutation time (Tier 3): the tree serializer
    /// only links directory tree objects for paths present as WorkingTree
    /// entries, so a sparse delta under a base directory (copy-up of
    /// /usr/local/bin/probe, a whiteout at /etc/issue) would be written but
    /// unreachable from the root — silently lost at commit. Called after
    /// every successful mutation at `path`: walk its ancestors up to the
    /// root and synthesize a virtual Tree entry for each one with no
    /// WorkingTree entry, stopping at the first ancestor that already has
    /// one (live or tombstone — a tombstoned ancestor means the mutation
    /// could not have succeeded, which the success-path call sites rule
    /// out). Synthesized entries carry the `agentvfs.virtual` marker and
    /// take their attrs from the RAFS base when the path exists there
    /// (uid/gid resolved like a base stat), else 0755 root:root; reads on
    /// them fall through to the base (`virtual_rafs_ino`). The walk never
    /// overwrites a real entry and never synthesizes the root itself.
    fn ensure_ancestors(&self, path: &[u8]) -> io::Result<()> {
        ensure_ancestors_in(&self.ingest_ctx, &self.wt, &self.store, &self.table, path)
    }

    fn is_dir_node(&self, node: &Node) -> io::Result<bool> {
        if node.deleted {
            if let Some(e) = node.deleted_entry {
                return Ok(e.kind == EntryKind::Tree);
            }
            return match node.backing {
                Backing::Base(ino) => {
                    let i = map_rafs!(self.sb.get_inode(ino, false))?;
                    Ok(i.is_dir())
                }
                Backing::Overlay => Err(io_err(libc::ESTALE)),
            };
        }
        if let Some(e) = self.wt.try_lookup(&node.path)? {
            return Ok(e.kind == EntryKind::Tree);
        }
        match node.backing {
            Backing::Base(ino) => {
                let i = map_rafs!(self.sb.get_inode(ino, false))?;
                Ok(i.is_dir())
            }
            Backing::Overlay => Err(io_err(libc::ESTALE)),
        }
    }

    /// Opacity check (the `agentvfs.opaque` anchor): an opaque dir suppresses
    /// the RAFS fallback for its children.
    fn node_is_opaque(&self, node: &Node) -> io::Result<bool> {
        if node.deleted {
            return Ok(false);
        }
        let Some(e) = self.wt.try_lookup(&node.path)? else {
            return Ok(false);
        };
        if e.kind != EntryKind::Tree {
            return Ok(false);
        }
        match e.attrs {
            Some(h) => Ok(attrs_opaque(
                &read_attrs_block(&self.store, &h).map_err(map_cas)?,
            )),
            None => Ok(false),
        }
    }

    // -- attributes --------------------------------------------------------

    fn read_attrs_opt(&self, e: &WtEntry) -> io::Result<AttrsBlock> {
        let Some(h) = e.attrs else {
            return Ok(empty_attrs());
        };
        if !self.attrs_memo_on {
            return read_attrs_block(&self.store, &h).map_err(map_cas);
        }
        // 17-A memo: blocks are content-addressed and immutable, so a hit
        // can never be stale; misses populate (bounded, clear-on-full).
        if let Some(b) = self
            .attrs_memo
            .lock()
            .expect("attrs memo mutex poisoned")
            .get(&h)
        {
            crate::census::stage_gauge(crate::census::Stage::AttrsMemoHit, 0);
            return Ok((**b).clone());
        }
        crate::census::stage_gauge(crate::census::Stage::AttrsMemoMiss, 0);
        let b = read_attrs_block(&self.store, &h).map_err(map_cas)?;
        let mut m = self.attrs_memo.lock().expect("attrs memo mutex poisoned");
        if m.len() >= ATTRS_MEMO_CAP {
            m.clear();
        }
        m.insert(h, std::sync::Arc::new(b.clone()));
        Ok(b)
    }

    /// Write an attrs block, or return `None` when it carries nothing (the
    /// v1-compatible "no side-table" state). Post-Phase-14 every overlay
    /// entry carries an inode id, so overlay blocks always write.
    fn write_attrs_opt(&self, block: &AttrsBlock) -> io::Result<Option<Hash>> {
        if block.xattrs.is_empty() && block.device.is_none() && block.inode_id.is_none() {
            return Ok(None);
        }
        write_attrs_block(&self.store, block)
            .map(Some)
            .map_err(map_cas)
    }

    fn base_stat(&self, node: &Node, rafs_ino: u64) -> io::Result<stat64> {
        let inode = map_rafs!(self.sb.get_inode(rafs_ino, false))?;
        let mut attr = inode.get_attr();
        // Mirror nydus's get_inode_attr (rafs/src/fs.rs:334-361): uid/gid
        // override when the image has no explicit ids, runtime timestamp for
        // mtime-less inodes, and the 0755 root-mode workaround.
        if !self.sb.meta.explicit_uidgid() {
            attr.uid = self.i_uid;
            attr.gid = self.i_gid;
        }
        if attr.mtime == 0 {
            attr.atime = self.mount_time();
            attr.ctime = self.mount_time();
            attr.mtime = self.mount_time();
        }
        if attr.ino == self.root_rafs_ino {
            attr.mode = attr.mode & !0o777 | 0o755;
        }
        let mut st: stat64 = attr.into();
        st.st_ino = node.id;
        Ok(st)
    }

    fn overlay_stat(&self, node: &Node, e: &WtEntry, need_nlink: bool) -> io::Result<stat64> {
        let block = self.read_attrs_opt(e)?;
        let size = match e.kind {
            EntryKind::Blob | EntryKind::Symlink => {
                self.store.blob_payload_size(&e.hash).map_err(map_cas)?
            }
            _ => 0,
        };
        // nlink via link_count for live entries; a deleted node's path is
        // tombstoned, so count surviving group members directly. The count
        // is priced for per-op guest replies: a marked hardlink member's
        // scan is O(tree) with an unmemoized attrs store read per entry, so
        // per-LIVE-NODE swap probes (the Phase 39 shrink window, which
        // never reads nlink) pass need_nlink=false — H marked nodes x T
        // entries per rollback was the OSWorld 023 reset's hour-class spin.
        let nlink = if !need_nlink {
            1u64
        } else if e.kind == EntryKind::Tree {
            2u64
        } else if node.deleted {
            match block.inode_id.filter(|_| attrs_shared(&block)) {
                Some(g) => self.group_member_paths(g)?.len().max(1) as u64,
                None => 1,
            }
        } else {
            match link_count(&self.wt, &self.store, &node.path) {
                Ok(n) => n as u64,
                // The path vanished between the caller's resolution and this
                // stat (a rollback swapped the tree past it): the entry in
                // hand already landed, so report it with nlink 1 rather than
                // failing the reply — generation revalidation drops the
                // dentry afterwards (Gate 5 semantics). Store errors
                // still propagate.
                Err(CasError::InvalidInput(_)) => 1,
                Err(e) => return Err(map_cas(e)),
            }
        };
        let (sec, nsec) = attrs_mtime(&block).unwrap_or((self.mount_time() as i64, 0));
        let mut st: stat64 = unsafe { std::mem::zeroed() };
        st.st_ino = node.id;
        st.st_mode = e.mode;
        st.st_nlink = nlink;
        st.st_uid = e.uid;
        st.st_gid = e.gid;
        st.st_size = size as i64;
        st.st_blocks = (size as i64 + 511) / 512;
        st.st_blksize = 4096;
        st.st_rdev = block
            .device
            .map(|(maj, min)| gnu_makedev(maj, min))
            .unwrap_or(0);
        st.st_mtime = sec;
        st.st_mtime_nsec = nsec as i64;
        st.st_atime = sec;
        st.st_atime_nsec = nsec as i64;
        st.st_ctime = sec;
        st.st_ctime_nsec = nsec as i64;
        Ok(st)
    }

    /// p80 (§4br): staged-write size visibility. read(2) already shadows a
    /// dirty handle's staged content (vfs.rs read), so stat must agree on
    /// the SIZE: without writeback cache (the p76 knob) the guest's
    /// page-cache i_size is not authoritative, it revalidates via GETATTR,
    /// and mmap bounds-checks against the answer — the pre-fix WT-only
    /// answer broke django's multiprocessing-heap Arena (create → write →
    /// mmap read back size 0 → "mmap length is greater than file size";
    /// §4bq). Overlay the max staged length across this node's open handles
    /// (max only ever grows the answer; the committed WT size stays
    /// authoritative for shrinks). mtime is deliberately NOT overlaid
    /// (git-style consumers need exact committed values; staged mtime is a
    /// recorded non-goal). Side effect, accepted: the rollback shrink
    /// window's pre-swap sizes (vfs.rs restore path) now include pending
    /// staged lengths — strictly more protective against the p40 stale-view
    /// flush class, which is exactly the content the guest re-flushes after
    /// a restore. Takes handles_lock — callers must not hold it.
    fn attr_for(&self, node: &Node, need_nlink: bool) -> io::Result<stat64> {
        let handles = self.handles_lock();
        self.attr_for_with_handles(node, need_nlink, &handles)
    }

    /// `attr_for` with the handle table ALREADY held — the swap's final
    /// supplementary probe calls this inside its handles hold (taking the
    /// guard again would self-deadlock). The staged-size overlay is
    /// byte-identical to `attr_for`'s; `handles` must be the guard the
    /// caller holds.
    fn attr_for_with_handles(
        &self,
        node: &Node,
        need_nlink: bool,
        handles: &HandleTable,
    ) -> io::Result<stat64> {
        let mut st = self.attr_for_committed(node, need_nlink)?;
        if node.open_handles > 0 {
            let staged_max = handles
                .files
                .values()
                .filter(|fh| fh.node == node.id)
                .filter_map(|fh| fh.staged.as_ref().map(|s| s.len))
                .max();
            if let Some(len) = staged_max {
                if len > st.st_size as u64 {
                    st.st_size = len as i64;
                    st.st_blocks = len.div_ceil(512) as i64;
                }
            }
        }
        Ok(st)
    }

    fn attr_for_committed(&self, node: &Node, need_nlink: bool) -> io::Result<stat64> {
        if node.deleted {
            if let Some(e) = node.deleted_entry {
                return self.overlay_stat(node, &e, need_nlink);
            }
            return match node.backing {
                Backing::Base(ino) => self.base_stat(node, ino),
                Backing::Overlay => Err(io_err(libc::ESTALE)),
            };
        }
        match node.backing {
            Backing::Base(ino) => self.base_stat(node, ino),
            Backing::Overlay => {
                let Some(e) = self.wt.try_lookup(&node.path)? else {
                    // Phase 21 §7: a scratch-backed node whose path rolled
                    // back to a base-only root keeps serving the immutable
                    // base's attrs (the rafs_path anchor is root-independent)
                    // — the guest's S_DAX inode revalidates to the base size
                    // instead of going stale.
                    if node.scratch {
                        if let Ok(ino) = self.rafs_ino_at(&node.rafs_path) {
                            let i = map_rafs!(self.sb.get_inode(ino, false))?;
                            if i.is_reg() {
                                return self.base_stat(node, ino);
                            }
                        }
                    }
                    return Err(io_err(libc::ESTALE));
                };
                // A synthesized virtual ancestor dir falls through to the
                // base: serve the live RAFS attrs while the path exists
                // there — exactly the pre-commit behavior, when the path
                // had no WorkingTree entry and fell through to base_stat.
                if let Some(ino) = self.virtual_rafs_ino(node, &e)? {
                    return self.base_stat(node, ino);
                }
                self.overlay_stat(node, &e, need_nlink)
            }
        }
    }

    /// Whether a base-backed node carries the per-inode DAX mark: regular
    /// files whose rafs path lands under `dax_prefixes` (empty = all) and
    /// not under `dax_exclude_prefixes` (deny wins). The `copy_up` mutation
    /// guard keys on the same predicate — only a marked file can have
    /// S_DAX cached in the guest, so only its backing flip is unsafe.
    fn dax_marks_node(&self, rafs_path: &[u8]) -> bool {
        let under = |prefixes: &[String]| {
            prefixes.iter().any(|p| {
                let p = p.as_bytes();
                if p.last() == Some(&b'/') {
                    // Trailing-slash form ("/", "/etc/"): children append
                    // directly, no extra separator to check.
                    rafs_path.starts_with(p)
                } else {
                    rafs_path == p || (rafs_path.starts_with(p) && rafs_path.get(p.len()) == Some(&b'/'))
                }
            })
        };
        if !self.dax_prefixes.is_empty() && !under(&self.dax_prefixes) {
            return false;
        }
        !under(&self.dax_exclude_prefixes)
    }

    /// Whether a base file's chunk layout can actually ride the DAX window.
    /// The map pipeline (dax_map_node_range) expresses the whole-file range
    /// as ONE fd+offset run, so the file's chunks must sit in a single blob,
    /// contiguous in uncompressed-offset space — the exact rules
    /// `dax_chunks_for_range` enforces at SETUPMAPPING. Pack-build chunk
    /// dedup can point a file's chunk at an EARLIER blob offset (the p92
    /// fsdig8wr failure: fr_CA.utf8/LC_COLLATE shares a 1 MiB collation
    /// chunk with another locale), making the list non-contiguous. A marked
    /// but unmappable file turns guest read(2)s into ENOSYS — the guest
    /// commits to the DAX path at the mark, there is no per-read fallback —
    /// so the mark must imply mappable. Files that fail the layout check
    /// stay unmarked and read through the plain FUSE path (correct, merely
    /// not window-served). Runs per lookup/getattr; the walk is a handful of
    /// in-memory metadata reads at these chunk sizes.
    fn dax_layout_mappable(&self, rafs_path: &[u8]) -> bool {
        let Ok(ri) = self.rafs_ext_inode_by_path(rafs_path) else {
            return false;
        };
        if !ri.is_reg() {
            return false;
        }
        match self.dax_chunks_for_range(&*ri, 0, ri.size()) {
            Ok(_) => true,
            Err(_) => {
                crate::census::stage_gauge(crate::census::Stage::DaxUnmappable, 0);
                false
            }
        }
    }

    fn entry_for(&self, node: &Node) -> io::Result<Entry> {
        let attr = self.attr_for(node, true)?;
        // Per-inode DAX mark (honored on `-o dax=inode` mounts): base-backed
        // regular files under `dax_prefixes` whose chunk layout the window
        // map can express (dax_layout_mappable — a dedup-fragmented file
        // stays unmarked and reads plain, p92), OR scratch-backed overlay
        // nodes (Phase 21 §1: the mark never lapses — a copied-up marked
        // file keeps FUSE_ATTR_DAX for its whole lifetime, so the guest's
        // cached S_DAX stays valid). Fresh overlay files (never base) stay
        // unmarked on the plain FUSE read/write/mmap path.
        let attr_flags = if self.dax_enabled
            && (attr.st_mode & libc::S_IFMT) == libc::S_IFREG
            && (node.scratch
                || (matches!(node.backing, Backing::Base(_))
                    && self.dax_marks_node(&node.rafs_path)
                    && self.dax_layout_mappable(&node.rafs_path)))
        {
            FUSE_ATTR_DAX
        } else {
            0
        };
        let (entry_timeout, attr_timeout) = self.reply_timeouts();
        Ok(Entry {
            inode: node.id,
            generation: node.generation,
            attr,
            attr_flags,
            attr_timeout,
            entry_timeout,
        })
    }

    /// Reply construction for create-family ops (create/mkdir/mknod/
    /// symlink/link): built from the entry the op just wrote, NOT from a
    /// fresh tree lookup — a rollback landing between the upsert and the
    /// reply removes the path again (uncommitted delta), and the lookup
    /// would ESTALE. The op landed before the rollback boundary, so the
    /// reply reflects it; the kernel's generation revalidation drops the
    /// dentry afterwards (Gate 5 semantics). The store reads in
    /// overlay_stat are content-addressed and rollback-immune.
    fn reply_entry(&self, node: &Node, e: &WtEntry) -> io::Result<Entry> {
        let attr = self.overlay_stat(node, e, true)?;
        // The mark-never-lapses rule covers create-family replies too
        // (link() of a scratch-backed node answers with the group node):
        // every attr-bearing reply must agree with `entry_for` or the
        // guest's fuse_dax_dontcache flip fires (see attr_reply_flags).
        let attr_flags = if self.dax_enabled
            && node.scratch
            && (attr.st_mode & libc::S_IFMT) == libc::S_IFREG
        {
            FUSE_ATTR_DAX
        } else {
            0
        };
        let (entry_timeout, attr_timeout) = self.reply_timeouts();
        Ok(Entry {
            inode: node.id,
            generation: node.generation,
            attr,
            attr_flags,
            attr_timeout,
            entry_timeout,
        })
    }

    // -- copy-up -----------------------------------------------------------

    /// p123: restamp a directory's mtime/ctime after a child-LIST mutation
    /// (create/mkdir/mknod/symlink/link/unlink/rmdir/rename). The guest's
    /// FUSE readdir cache is mtime-keyed — FOPEN_CACHE_DIR is default-
    /// granted on no-opendir mounts and `fuse_readdir_cached` re-reads a
    /// directory only when its cached mtime/iversion changes — so a parent
    /// dir whose stamp never moves serves a stale listing indefinitely
    /// (the p123 live-view bug record: pip's rc=0 install stayed invisible
    /// to `ls site-packages` for minutes while the committed CAS content
    /// was correct; drop_caches healed it). The one stamp serves mtime,
    /// atime AND ctime by overlay_stat's existing single-stamp rule
    /// (vfs.rs:5246-5251), and the attrs-hash change reaches commits via
    /// the grandparent's dirty mark that wt.upsert hangs automatically
    /// (working_tree.rs:262-266 + 224-228).
    ///
    /// Best-effort in the notify_attr_update style: a parent that no longer
    /// resolves or whose attrs fail to persist just skips the restamp — the
    /// mutation itself has already landed, and the TTL backstop eventually
    /// heals a missed stamp. Monotonic guard: a restamp never moves the
    /// stamp backwards — a same-second hit (or a clock step behind the
    /// previous stamp) carries (ps, pn + 1), with 999_999_999 rolling into
    /// (ps + 1, 0).
    ///
    /// Lock discipline: copy_up takes its own identity section, so this
    /// must NEVER be called while holding `identity_lock()` — call sites
    /// run it after their identity section has published. The re-fetch of
    /// the node after copy_up mirrors setattr's (vfs.rs:7892-7896): copy_up
    /// flips backing and re-keys the node in place.
    fn restamp_dir(&self, ino: u64) -> io::Result<()> {
        let Some(node) = self.table.get(ino) else {
            return Ok(()); // gone with a concurrent swap: nothing to stamp
        };
        if node.deleted || !self.is_dir_node(&node)? {
            return Ok(()); // files/specials carry their own stamps
        }
        // The ROOT is skipped, deliberately: "/" is the tree itself, and
        // its attrs are unrepresentable in EVERY persistence surface — the
        // serializer drops a "/" entry (tree_serialize pass 1), committed
        // trees can never carry one, and the state blob (save_state) holds
        // only the committed root hash plus the verbatim inode table. A
        // root restamp would therefore be live-only state requiring carry
        // machinery in every swap/memsnap flow (the initial cut copied-up
        // the root and dangled it ESTALE across rollback/branch_select/
        // restore_state). The pre-p123 behavior for "/" (image stamp,
        // TTL-healed guest cache) is preserved; every REAL subdirectory —
        // the pip site-packages class — restamps fully.
        if node.path == b"/" {
            return Ok(());
        }
        self.copy_up(&node)?; // materializes a base-backed dir (idempotent)
        let node = match self.table.get(ino) {
            Some(n) => n,
            None => return Ok(()),
        };
        let Some(mut e) = self.wt.try_lookup(&node.path)? else {
            return Ok(());
        };
        let mut block = self.read_attrs_opt(&e)?;
        let (sec, nsec) = now_secs();
        let (sec, nsec) = match attrs_mtime(&block) {
            Some((ps, pn)) if (sec, nsec) <= (ps, pn) => {
                if pn == 999_999_999 {
                    (ps + 1, 0)
                } else {
                    (ps, pn + 1)
                }
            }
            _ => (sec, nsec),
        };
        set_attrs_mtime(&mut block, sec, nsec);
        e.attrs = self.write_attrs_opt(&block)?;
        self.wt.upsert(&node.path, e);
        Ok(())
    }

    /// Whole-file copy-up: read the full base content through `BlobDevice`
    /// (≤ CHUNK_SIZE: one bounded read; larger: streamed in CHUNK_SIZE
    /// slices straight into chunk records — Phase 8.5, no whole-file Vec at
    /// any point), persist it into the CAS, and upsert a WorkingTree entry
    /// at `node.path` (mode/uid/gid/xattrs from the RAFS inode, mtime
    /// stamped, link group NOT inherited — image hardlink identity ends at
    /// copy-up).
    /// The node's backing flips in place and it is re-keyed
    /// `Base(ino)` -> `Overlay(path)`; nodeid and lookup state are preserved.
    /// No-op when the node is already overlay, is deleted, or its path is
    /// already occupied in the WorkingTree (POSIX-unlinked semantics: writes
    /// through a stale nodeid must not recreate the path).
    ///
    /// A synthesized virtual ancestor dir (`ensure_ancestors`, marked
    /// `agentvfs.virtual`) materializes exactly like a base dir on the first
    /// metadata write against it — the write must produce a real entry
    /// (RAFS xattrs copied, marker dropped), or the virtual fall-through
    /// would keep serving live base values and silently drop the write.
    /// Both backings can name such a dir: a Base node survives in the inode
    /// table from before the ancestor synthesis.
    fn copy_up(&self, node: &Node) -> io::Result<()> {
        let rafs_ino = match node.backing {
            Backing::Base(ino) => ino,
            Backing::Overlay => {
                let Some(e) = self.wt.try_lookup(&node.path)? else {
                    return Ok(());
                };
                match self.virtual_rafs_ino(node, &e)? {
                    Some(ino) => ino,
                    None => return Ok(()), // already a real overlay entry
                }
            }
        };
        if node.deleted {
            return Ok(());
        }
        if let Some(existing) = self.wt.try_lookup_raw(&node.path)? {
            // POSIX-unlinked semantics: a real entry at the path must not be
            // recreated/overwritten through a stale nodeid. A virtual dir
            // entry is fair game: replacing it IS the materialization.
            let virtual_dir = existing.kind == EntryKind::Tree
                && attrs_virtual(&self.read_attrs_opt(&existing)?);
            if !virtual_dir {
                return Ok(());
            }
        }
        let inode = map_rafs!(self.sb.get_inode(rafs_ino, false))?;
        // Phase 21: a DAX-marked base regular file copies up like any other
        // (the v1 EACCES decline is gone), then gains scratch backing — the
        // mark never lapses (spec §1), the backing flip is safe because the
        // window keeps serving, now from the daemon-owned scratch. The flag
        // is set inside the identity section below (atomic with the flip),
        // the scratch file materialized after it.
        let dax_scratch_mark =
            self.dax_enabled && inode.is_reg() && self.dax_marks_node(&node.rafs_path);
        let mut attr = inode.get_attr();
        if !self.sb.meta.explicit_uidgid() {
            attr.uid = self.i_uid;
            attr.gid = self.i_gid;
        }
        if attr.mtime == 0 {
            attr.mtime = self.mount_time();
        }
        if attr.ino == self.root_rafs_ino {
            attr.mode = attr.mode & !0o777 | 0o755;
        }
        let (kind, hash) = if inode.is_reg() {
            let size = inode.size();
            if size <= CHUNK_SIZE as u64 {
                let data = self.read_base_content(inode.as_ref())?;
                (EntryKind::Blob, self.store.write_blob(&data).map_err(map_cas)?)
            } else {
                // Phase 8.5: stream the base file in CHUNK_SIZE slices →
                // chunk records + manifest. The whole-file blob hash is
                // computed inline (pass 1 — the content streams by here, so
                // no pack-side pass 2 is needed); the hash VALUE equals the
                // whole-blob path's by construction. Phase 23: on a v4 store
                // the entry names the manifest-body hash instead (the stream
                // hash is finalized but does not key the content).
                let mut hasher = blake3::Hasher::new();
                hasher.update(b"blob");
                hasher.update(&size.to_le_bytes());
                let mut chunk_hashes =
                    Vec::with_capacity(size.div_ceil(CHUNK_SIZE as u64) as usize);
                let mut off = 0u64;
                while off < size {
                    let n = std::cmp::min(CHUNK_SIZE as u64, size - off) as usize;
                    let mut buf = vec![0u8; n];
                    let mut w = SliceWriter::new(&mut buf);
                    let got = self.read_base(rafs_ino, &mut w, n as u32, off)?;
                    if got != n {
                        return Err(io_err(libc::EIO));
                    }
                    hasher.update(&buf);
                    chunk_hashes.push(self.store.write_chunk(&buf).map_err(map_cas)?);
                    off += n as u64;
                }
                let legacy = Hash(*hasher.finalize().as_bytes());
                let identity = self.store.manifest_identity(size, &chunk_hashes, legacy);
                self.store
                    .write_manifest(size, &chunk_hashes, &identity)
                    .map_err(map_cas)?;
                (EntryKind::Blob, identity)
            }
        } else if inode.is_symlink() {
            let target = map_rafs!(inode.get_symlink())?;
            (
                EntryKind::Symlink,
                self.store.write_blob(target.as_bytes()).map_err(map_cas)?,
            )
        } else if inode.is_dir() {
            (EntryKind::Tree, ZERO_HASH)
        } else if inode.is_fifo() {
            (EntryKind::Fifo, ZERO_HASH)
        } else if inode.is_sock() {
            (EntryKind::Socket, ZERO_HASH)
        } else if inode.is_chrdev() || inode.is_blkdev() {
            (EntryKind::Device, ZERO_HASH)
        } else {
            eprintln!("agentvfs: copy-up of unknown RAFS inode kind (ino {rafs_ino})");
            return Err(io_err(libc::EIO));
        };
        let mut block = empty_attrs();
        for name in map_rafs!(inode.get_xattrs())? {
            if is_reserved_xattr(&name) {
                continue;
            }
            if let Some(value) =
                map_rafs!(inode.get_xattr(std::ffi::OsStr::from_bytes(&name)))?
            {
                block.xattrs.push((name, value));
            }
        }
        if kind == EntryKind::Device {
            let rdev = inode.rdev() as u64;
            block.device = Some((gnu_dev_major(rdev), gnu_dev_minor(rdev)));
        }
        set_attrs_mtime(&mut block, attr.mtime as i64, attr.mtimensec);
        // Phase 14: mint the inode id BEFORE publishing — the derivation
        // inputs (copied content + the entry's current path) are frozen at
        // mint time, so the id is invariant under later renames.
        // ZERO_HASH kinds use the type-tagged special formula (the same one
        // mknod and ingest use — one derivation per logical creation).
        // Phase 14-followup: this is the BASE id. The live-collision probe
        // must run inside the identity section (a same-inputs id still held
        // by a renamed-away node re-derives salted), so the attrs block is
        // written there with the final id, not here.
        let base_id = match kind {
            EntryKind::Fifo | EntryKind::Socket | EntryKind::Device => {
                crate::attrs::derive_special_inode_id(attr.mode & libc::S_IFMT, &node.path)
            }
            _ => crate::attrs::derive_inode_id(&hash, &node.path),
        };
        let mut prior_id: Option<Hash> = None;
        {
            // Identity critical section (Phase 14): WorkingTree publish +
            // backing flip + re-key under the identity lock, so a racing
            // resolve linearizes wholly before (Base hit) or after
            // (Overlay(id) hit) — never a duplicate nodeid.
            let _g = self.identity_lock();
            // Re-check occupancy inside the section (the probe's verdict
            // may be stale): a real entry at the path must not be
            // recreated/overwritten through a stale nodeid. A virtual dir
            // entry is fair game: replacing it IS the materialization.
            if let Some(existing) = self.wt.try_lookup_raw(&node.path)? {
                let existing_block = self.read_attrs_opt(&existing)?;
                let virtual_dir =
                    existing.kind == EntryKind::Tree && attrs_virtual(&existing_block);
                if !virtual_dir {
                    return Ok(());
                }
                // p123: materializing a VIRTUAL dir must not orphan the
                // projection state that lives only in its attrs block.
                //  - agentvfs.base_prefix (rename_dir's anchor): the base
                //    children of a RENAMED dir keep resolving at the
                //    source's RAFS location through it — child_identity
                //    re-derives the node's rafs_path from it on every
                //    resolve. Dropping it re-projects the moved dir to its
                //    new path on the next resolve (get_or_alloc refreshes
                //    rafs_path on a key hit), and the base merge
                //    (merged_children's rafs_ino_at(node.rafs_path))
                //    resolves nothing: base-only children — the
                //    model_proptest tool-link — vanish from listings, and
                //    child lookups ENOENT.
                //  - the inode id: the virtual entry's id is already THIS
                //    node's key (synthesis mints it; rename_dir's anchor
                //    reuses it) — re-minting a content-derived id here
                //    retires a live identity and churns the key. Same
                //    reuse rule as base_entry_for_scratch: "the id is
                //    already this file's identity".
                if let Some(bp) = attrs_base_prefix(&existing_block) {
                    set_reserved(&mut block, XATTR_BASE_PREFIX, &bp);
                }
                prior_id = existing_block.inode_id;
            }
            // The node itself may have been severed since the probe.
            if self.table.get(node.id).map(|n| n.deleted).unwrap_or(true) {
                return Ok(());
            }
            // The materialized entry's identity: a prior virtual entry's id
            // IS this node's live key — reuse it verbatim (no probe: the id
            // is held by this very node, so the collision probe would only
            // salt it). A plain base materialization mints probed.
            let id = match prior_id {
                Some(id) => id,
                None => self.collision_free_id(base_id, &node.path, &|s| match kind {
                    EntryKind::Fifo | EntryKind::Socket | EntryKind::Device => {
                        crate::attrs::derive_special_inode_id_salted(
                            attr.mode & libc::S_IFMT,
                            &node.path,
                            s,
                        )
                    }
                    _ => crate::attrs::derive_inode_id_salted(&hash, &node.path, s),
                }),
            };
            block.inode_id = Some(id);
            let attrs = self.write_attrs_opt(&block)?;
            let entry = WtEntry {
                kind,
                hash,
                mode: attr.mode,
                uid: attr.uid,
                gid: attr.gid,
                attrs,
            };
            self.wt.upsert(&node.path, entry);
            self.table.set_backing(node.id, Backing::Overlay);
            self.table.rekey(node.id, NodeKey::Overlay(id));
            // Phase 21: the scratch flag flips atomically with the backing,
            // so a guest SETUPMAPPING racing this copy-up never sees an
            // unbacked overlay node (the gate13 v32 ENOSYS class).
            if dax_scratch_mark {
                self.table.set_scratch(node.id, true);
            }
        }
        // Chain-completeness: the copied-up entry must be reachable from
        // the root at commit time even when its ancestors are base dirs
        // with no WorkingTree entries yet. Outside the identity section: a
        // racing resolve of a not-yet-synthesized ancestor is a freshness
        // artifact (ENOENT or base fallback), never an aliasing hazard.
        self.ensure_ancestors(&node.path)?;
        if dax_scratch_mark {
            // Phase 21 §2: materialize the flat scratch (full base content
            // — the just-published overlay chunks equal it byte for byte),
            // 0600, fsync'd (file + dir) inside `dax_scratch_ensure`: the
            // scratch is the mutable data plane, its creation obeys the
            // same durability discipline as a staged write. Registered
            // clean: content equals the just-ingested overlay chunks. The
            // node is re-fetched (a racing unlink/rename may have landed
            // since the identity section); a severed node has nothing to
            // back and is skipped.
            if let Some(fresh) = self.table.get(node.id) {
                if !fresh.deleted {
                    self.dax_scratch_ensure(&fresh)?;
                }
            }
        }
        Ok(())
    }

    /// Full base-file content through the blob device (the `rafs_smoke.rs`
    /// recipe: `alloc_bio_vecs(.., user_io = true)` + `read_to`). Bounded
    /// use only: callers cap the size at CHUNK_SIZE (Phase 8.5); larger
    /// files stream through `read_base` slices.
    fn read_base_content(&self, inode: &dyn RafsInode) -> io::Result<Vec<u8>> {
        let size = inode.size();
        if size == 0 {
            return Ok(vec![]);
        }
        let mut writer = VecWriter::default();
        let mut io_vecs = map_rafs!(inode.alloc_bio_vecs(&self.device, 0, size as usize, true))?;
        for v in io_vecs.iter_mut() {
            self.device.read_to(&mut writer, v)?;
        }
        Ok(writer.0)
    }

    // -- staged writes (Phase 8.5: sparse chunked stage) --------------------

    /// Derive a handle's chunked stage from the current content source:
    /// live WorkingTree blob (a chunked blob hands its chunk hashes out as
    /// `Clean` — no I/O; a whole blob leaves `Inherited` chunks), else the
    /// RAFS base (immutable, so a deleted base node still reads), else the
    /// open-time fallback blob (deleted-but-open overlay file). Never a
    /// whole-file load: chunk content is materialized chunk-by-chunk on
    /// first touch.
    fn derive_stage(&self, node: &Node, fallback: Option<Hash>) -> io::Result<ChunkedStage> {
        if let Some(e) = self.wt.try_lookup(&node.path)? {
            return match e.kind {
                EntryKind::Blob => self.stage_from_blob(&e.hash),
                _ => Ok(ChunkedStage::empty()),
            };
        }
        match node.backing {
            Backing::Base(ino) => {
                let inode = map_rafs!(self.sb.get_inode(ino, false))?;
                if !inode.is_reg() {
                    return Ok(ChunkedStage::empty());
                }
                let len = inode.size();
                let mut stage = ChunkedStage::empty();
                stage.len = len;
                if len > 0 {
                    stage.source = Some(StageSource::Base(ino));
                    stage.source_len = len;
                    for i in 0..stage.chunk_count() {
                        stage.chunks.insert(i, StageChunk::Inherited);
                    }
                }
                Ok(stage)
            }
            Backing::Overlay => match fallback {
                Some(h) => self.stage_from_blob(&h),
                None => Ok(ChunkedStage::empty()),
            },
        }
    }

    /// The stage of a store blob: `Clean` chunks for a chunked (manifest)
    /// blob, `Inherited` chunks + ranged source for a whole blob.
    fn stage_from_blob(&self, hash: &Hash) -> io::Result<ChunkedStage> {
        let view = self.store.open_blob(hash).map_err(map_cas)?;
        let mut stage = ChunkedStage::empty();
        stage.len = view.payload_size;
        match view.chunks {
            Some(hashes) => {
                for (i, h) in hashes.iter().enumerate() {
                    stage.chunks.insert(i as u64, StageChunk::Clean(*h));
                }
            }
            None => {
                if view.payload_size > 0 {
                    stage.source = Some(StageSource::Blob(*hash));
                    stage.source_len = view.payload_size;
                    for i in 0..stage.chunk_count() {
                        stage.chunks.insert(i, StageChunk::Inherited);
                    }
                }
            }
        }
        Ok(stage)
    }

    /// Ranged read of inherited content at an absolute file offset from the
    /// stage's source (whole blob via `pread_blob`, RAFS base via
    /// `read_base`). Bounded by `buf.len()` (≤ one chunk).
    fn read_source_range(
        &self,
        stage: &ChunkedStage,
        offset: u64,
        buf: &mut [u8],
    ) -> io::Result<()> {
        match stage.source {
            Some(StageSource::Blob(h)) => {
                let view = self.store.open_blob(&h).map_err(map_cas)?;
                self.store.pread_blob(&view, offset, buf).map_err(map_cas)
            }
            Some(StageSource::Base(ino)) => {
                let len = buf.len();
                let mut w = SliceWriter::new(buf);
                let n = self.read_base(ino, &mut w, len as u32, offset)?;
                if n != len {
                    return Err(io_err(libc::EIO));
                }
                Ok(())
            }
            None => Err(io_err(libc::EIO)),
        }
    }

    /// Materialize chunk `i`'s complete current content into a Vec of its
    /// derived length: the prior state's bytes (Dirty zero-padded, Clean
    /// pread), the source's bytes for `Inherited` (bounded by
    /// `inherited_avail` — bytes past the source's end are zeros), zeros
    /// for holes. Bounded: ≤ CHUNK_SIZE.
    fn load_chunk(
        &self,
        stage: &ChunkedStage,
        i: u64,
        prior: Option<StageChunk>,
        derived: usize,
    ) -> io::Result<Vec<u8>> {
        match prior {
            Some(StageChunk::Dirty(b)) => {
                let mut v = b.into_vec();
                v.resize(derived, 0);
                Ok(v)
            }
            Some(StageChunk::Clean(h)) => {
                let mut v = vec![0u8; derived];
                let stored = self.store.chunk_len(&h).map_err(map_cas)? as usize;
                let n = std::cmp::min(stored, derived);
                self.store
                    .pread_chunk(&h, 0, &mut v[..n])
                    .map_err(map_cas)?;
                Ok(v)
            }
            Some(StageChunk::Inherited) => {
                let mut v = vec![0u8; derived];
                let n = std::cmp::min(stage.inherited_avail(i) as usize, derived);
                if n > 0 {
                    self.read_source_range(stage, i * CHUNK_SIZE as u64, &mut v[..n])?;
                }
                Ok(v)
            }
            None => Ok(vec![0u8; derived]), // hole: zeros
        }
    }

    /// Staged-view read (read precedence: the staged view shadows the tree):
    /// `Dirty` bytes from the resident buffer (logically zero-padded),
    /// `Clean`/`Inherited` ranged from the store/source, holes as zeros.
    /// `buf` is pre-zeroed and clamped to the staged length by the caller.
    fn stage_read(&self, stage: &ChunkedStage, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let i = pos / CHUNK_SIZE as u64;
            let coff = (pos % CHUNK_SIZE as u64) as usize;
            let n = std::cmp::min(stage.chunk_len(i) as usize - coff, buf.len() - done);
            match stage.chunks.get(&i) {
                Some(StageChunk::Dirty(b)) => {
                    let avail = b.len().saturating_sub(coff);
                    let k = std::cmp::min(avail, n);
                    buf[done..done + k].copy_from_slice(&b[coff..coff + k]);
                    // beyond b.len(): the logical zero padding (buf pre-zeroed)
                }
                Some(StageChunk::Clean(h)) => {
                    self.store
                        .pread_chunk(h, coff as u64, &mut buf[done..done + n])
                        .map_err(map_cas)?;
                }
                Some(StageChunk::Inherited) => {
                    // source bytes only up to the source's end; zeros beyond
                    let avail = stage.inherited_avail(i).saturating_sub(coff as u64) as usize;
                    let k = std::cmp::min(avail, n);
                    if k > 0 {
                        self.read_source_range(stage, pos, &mut buf[done..done + k])?;
                    }
                }
                None => {} // hole: zeros
            }
            done += n;
        }
        Ok(())
    }

    /// Apply one write to the stage: middle chunks overwritten wholesale
    /// become `Dirty` and spill as soon as they complete (append the chunk
    /// record, dedup-checked, → `Clean`); edge chunks are read-modify-written
    /// from the current content via RANGED reads — never a whole-file load.
    /// A single-chunk file (new_len ≤ CHUNK_SIZE) never produces chunk
    /// records: its one chunk stays Dirty and persists as a whole blob, so
    /// the small-file path is byte-identical to pre-Phase-8.5. Afterwards
    /// at most two dirty chunks remain (the open edges); any extra
    /// (random-write pattern) spills lowest-index first, so resident bytes
    /// per handle stay ≤ 2 × CHUNK_SIZE + the FUSE request.
    fn stage_write(
        &self,
        stage: &mut ChunkedStage,
        r: &mut dyn io::Read,
        size: u64,
        start: u64,
    ) -> io::Result<()> {
        let end = start + size; // overflow/EFBIG checked by the caller
        let new_len = std::cmp::max(stage.len, end);
        let chunked = new_len > CHUNK_SIZE as u64;
        // A gapped write (start beyond the current length) zero-extends a
        // short tail chunk first: it becomes old bytes ++ zeros at its new
        // derived length, so no Clean/Inherited chunk ever outgrows its
        // stored/source bytes silently.
        if start > stage.len && !stage.len.is_multiple_of(CHUNK_SIZE as u64) {
            let i = stage.len / CHUNK_SIZE as u64;
            let derived =
                std::cmp::min(CHUNK_SIZE as u64, new_len - i * CHUNK_SIZE as u64) as usize;
            let prior = stage.chunks.remove(&i);
            let buf = self.load_chunk(stage, i, prior, derived)?;
            // No inline spill here or in the edge path below: a patched
            // chunk's content is not final (more slices of the same write or
            // later writes may follow), and every premature full-length spill
            // is a dedup-missing garbage record (measured: a 1 MiB
            // modification arriving as 3 FUSE slices appended 3 chunk
            // records). Spilling stays with wholesale full-chunk overwrites
            // (content final), the >2 dirty displacement below, and persist.
            stage.chunks.insert(i, StageChunk::Dirty(buf.into_boxed_slice()));
        }
        let mut pos = start;
        while pos < end {
            let i = pos / CHUNK_SIZE as u64;
            let coff = (pos % CHUNK_SIZE as u64) as usize;
            let wend = std::cmp::min(end - i * CHUNK_SIZE as u64, CHUNK_SIZE as u64) as usize;
            let derived = std::cmp::min(CHUNK_SIZE as u64, new_len - i * CHUNK_SIZE as u64) as usize;
            if coff == 0 && wend == CHUNK_SIZE {
                // Whole-chunk overwrite: no read-modify-write. Middle chunks
                // spill as soon as they complete; a single-chunk file keeps
                // its one chunk Dirty (whole-blob persist).
                let mut buf = vec![0u8; CHUNK_SIZE];
                r.read_exact(&mut buf)?;
                if chunked {
                    let h = self.store.write_chunk(&buf).map_err(map_cas)?;
                    stage.chunks.insert(i, StageChunk::Clean(h));
                } else {
                    stage.chunks.insert(i, StageChunk::Dirty(buf.into_boxed_slice()));
                }
            } else {
                // Edge chunk: materialize current content, then patch. Stays
                // Dirty — no premature spill (see the gap path's comment).
                let prior = stage.chunks.remove(&i);
                let mut buf = self.load_chunk(stage, i, prior, derived)?;
                r.read_exact(&mut buf[coff..wend])?;
                stage.chunks.insert(i, StageChunk::Dirty(buf.into_boxed_slice()));
            }
            pos = i * CHUNK_SIZE as u64 + wend as u64;
        }
        stage.len = new_len;
        // Residency bound: at most two dirty chunks survive a write call.
        while stage.dirty_count() > 2 {
            let spill = stage
                .chunks
                .iter()
                .find(|(_, c)| matches!(c, StageChunk::Dirty(_)))
                .map(|(i, _)| *i)
                .ok_or_else(|| io_err(libc::EIO))?;
            self.spill_chunk(stage, spill)?;
        }
        Ok(())
    }

    /// Append a dirty chunk's record (dedup-checked) and mark it `Clean`.
    /// The resident buffer is zero-padded to the derived chunk length (the
    /// padding is logical only while staged).
    fn spill_chunk(&self, stage: &mut ChunkedStage, i: u64) -> io::Result<()> {
        let derived = stage.chunk_len(i) as usize;
        let Some(StageChunk::Dirty(b)) = stage.chunks.remove(&i) else {
            return Ok(());
        };
        let mut v = b.into_vec();
        v.resize(derived, 0);
        let h = self.store.write_chunk(&v).map_err(map_cas)?;
        stage.chunks.insert(i, StageChunk::Clean(h));
        Ok(())
    }

    /// setattr SIZE on the stage: extend zero-fills the boundary chunk's
    /// tail (the rest of the extension is holes, persisting as the
    /// deduplicated zero chunk); truncate drops tail chunks and
    /// read-modify-writes the new tail chunk short.
    fn stage_resize(&self, stage: &mut ChunkedStage, new_len: u64) -> io::Result<()> {
        let old_len = stage.len;
        if new_len == old_len {
            return Ok(());
        }
        if new_len > old_len {
            if !old_len.is_multiple_of(CHUNK_SIZE as u64) {
                let i = old_len / CHUNK_SIZE as u64;
                let derived =
                    std::cmp::min(CHUNK_SIZE as u64, new_len - i * CHUNK_SIZE as u64) as usize;
                let prior = stage.chunks.remove(&i);
                let buf = self.load_chunk(stage, i, prior, derived)?;
                stage.chunks.insert(i, StageChunk::Dirty(buf.into_boxed_slice()));
            }
            stage.len = new_len;
            return Ok(());
        }
        // Truncate: drop tail chunks and RMW the new tail chunk short.
        // Derived lengths are computed against the OLD length until the
        // boundary chunk is materialized.
        let i = new_len / CHUNK_SIZE as u64;
        let short = (new_len % CHUNK_SIZE as u64) as usize;
        let boundary = if new_len > 0 && short != 0 {
            let old_derived =
                std::cmp::min(CHUNK_SIZE as u64, old_len - i * CHUNK_SIZE as u64) as usize;
            let prior = stage.chunks.remove(&i);
            let mut buf = self.load_chunk(stage, i, prior, old_derived)?;
            buf.truncate(short);
            Some(buf)
        } else {
            None
        };
        stage.len = new_len;
        let keep = stage.chunk_count();
        stage.chunks.retain(|ci, _| *ci < keep);
        if let Some(buf) = boundary {
            stage.chunks.insert(i, StageChunk::Dirty(buf.into_boxed_slice()));
        }
        Ok(())
    }

    /// Persist content: killpriv clearing, mtime stamp, `write_blob`,
    /// WorkingTree upsert (or `update_link_group` propagation when the file
    /// is in a hardlink group), generation bump (all group nodes included).
    fn write_content(&self, node: &Node, data: &[u8]) -> io::Result<()> {
        let new_hash = self.store.write_blob(data).map_err(map_cas)?;
        self.commit_content_hash(node, new_hash, false)
    }

    /// The hash half of `write_content` (Phase 8.5): persist already-stored
    /// content by its blob hash — killpriv clearing, mtime stamp,
    /// WorkingTree upsert (or `update_link_group` propagation when the file
    /// is in a hardlink group), generation bump (all group nodes included).
    ///
    /// Mtime rule: whole-content writes (`from_stage = false`: O_TRUNC-in-
    /// open, create) stamp host-now. Staged-write commits (`from_stage =
    /// true`: flush/fsync/release of a dirty series) stamp host-now UNLESS
    /// the node's mtime is guest-owned (a SETATTR landed — the guest's
    /// file_update_time writeback arrives between the write and the flush):
    /// the guest cached exactly that value and recorded it (git's index), so
    /// a daemon re-stamp would surface as a phantom modification at the next
    /// TTL-expired revalidation — the gate14 stash/pop divergence. The guest
    /// clock lags the host after a snapshot/restore, so the skew reaches
    /// seconds there.
    fn commit_content_hash(
        &self,
        node: &Node,
        new_hash: Hash,
        from_stage: bool,
    ) -> io::Result<()> {
        let Some(mut e) = self.wt.try_lookup(&node.path)? else {
            // The path vanished between the caller's resolution and this
            // persist. With node.deleted == false that means a rollback
            // swapped the tree past it: the write is uncommitted delta and
            // is discarded silently (Gate 5's contract — the rollback wins;
            // POSIX-unlinked semantics, same as persist_stage's node.deleted
            // early-return). Stale-nodeid READS still fail ESTALE at
            // resolution; only the content persist discards.
            return Ok(());
        };
        if e.kind != EntryKind::Blob {
            return Err(io_err(libc::EIO));
        }
        let mut block = self.read_attrs_opt(&e)?;
        let (mode, _) = killpriv(e.mode, &mut block);
        e.mode = mode;
        let guest_mtime = from_stage && self.table.mtime_from_guest(node.id);
        if !guest_mtime {
            let (sec, nsec) = now_secs();
            set_attrs_mtime(&mut block, sec, nsec);
        }
        e.attrs = self.write_attrs_opt(&block)?;
        if attrs_shared(&block) {
            let g = block.inode_id.ok_or_else(|| io_err(libc::EIO))?;
            // Upsert the path first so the group write preserves the
            // freshly stamped attrs; the group write then propagates the
            // new content hash to every member. (Identity-preserving: the
            // id rides the untouched attrs record, so resolves revalidate
            // or re-probe without this path taking the identity lock.)
            self.wt.upsert(&node.path, e);
            update_link_group(&self.wt, &self.store, &node.path, new_hash)
                .map_err(map_cas)?;
            self.table
                .bump_generations(&|n| n.key == NodeKey::OverlayShared(g));
        } else {
            e.hash = new_hash;
            self.wt.upsert(&node.path, e);
            self.table.bump_generation(node.id);
        }
        Ok(())
    }

    /// flush/fsync/release persistence of a staged buffer (Phase 8.5):
    /// append every remaining dirty chunk, make every chunk pack-resident
    /// (inherited chunks read ranged and appended; holes become the
    /// deduplicated zero chunk), then pass 2 — the whole-file blob hash
    /// computed streaming over the pack-resident chunks — then append the
    /// manifest record. At ≤ CHUNK_SIZE the whole-blob record path is
    /// unchanged. Drains the stage in place (no whole-stage clone);
    /// unlinked-while-open content is discarded (POSIX-unlinked semantics)
    /// while still reporting success.
    fn persist_stage(&self, node: &Node, stage: &mut ChunkedStage) -> io::Result<()> {
        // Phase 17 census stage: payload = staged length (record-only).
        let _st = crate::census::stage_sized(crate::census::Stage::StorePersist, stage.len);
        if node.deleted {
            return Ok(());
        }
        if stage.len <= CHUNK_SIZE as u64 {
            // ≤ one chunk: today's whole-blob record path, unchanged — the
            // content is assembled in memory (≤ CHUNK_SIZE) and NO chunk
            // records are produced (the rootfs-common path is untouched).
            let derived = stage.len as usize;
            let prior = stage.chunks.remove(&0);
            let content = if derived == 0 {
                Vec::new()
            } else {
                self.load_chunk(stage, 0, prior, derived)?
            };
            let new_hash = self.store.write_blob(&content).map_err(map_cas)?;
            // the assembled buffer stays resident as the single chunk
            stage.chunks.clear();
            if derived > 0 {
                stage.chunks.insert(0, StageChunk::Dirty(content.into_boxed_slice()));
            }
            stage.source = None;
            stage.source_len = 0;
            return self.commit_content_hash(node, new_hash, true);
        }
        let count = stage.chunk_count();
        // Every chunk pack-resident. Invariant (write/resize maintain it):
        // a Clean chunk's stored length always equals its derived length,
        // and an Inherited chunk's derived length never exceeds its
        // `inherited_avail` — growth paths materialize the old tail first.
        for i in 0..count {
            let derived = stage.chunk_len(i) as usize;
            let prior = stage.chunks.remove(&i);
            match prior {
                Some(StageChunk::Dirty(b)) => {
                    let mut v = b.into_vec();
                    v.resize(derived, 0);
                    let h = self.store.write_chunk(&v).map_err(map_cas)?;
                    stage.chunks.insert(i, StageChunk::Clean(h));
                }
                Some(StageChunk::Clean(h)) => {
                    if self.store.object_exists(&h) {
                        stage.chunks.insert(i, StageChunk::Clean(h));
                    } else {
                        // An inherited chunk whose record this store lacks:
                        // read ranged from the source and append it.
                        let mut buf = vec![0u8; derived];
                        self.read_source_range(stage, i * CHUNK_SIZE as u64, &mut buf)?;
                        let nh = self.store.write_chunk(&buf).map_err(map_cas)?;
                        stage.chunks.insert(i, StageChunk::Clean(nh));
                    }
                }
                Some(StageChunk::Inherited) => {
                    let buf = self.load_chunk(stage, i, Some(StageChunk::Inherited), derived)?;
                    let h = self.store.write_chunk(&buf).map_err(map_cas)?;
                    stage.chunks.insert(i, StageChunk::Clean(h));
                }
                None => {
                    // Hole: the zero chunk (dedups to one record per length).
                    let buf = vec![0u8; derived];
                    let h = self.store.write_chunk(&buf).map_err(map_cas)?;
                    stage.chunks.insert(i, StageChunk::Clean(h));
                }
            }
        }
        stage.source = None;
        stage.source_len = 0;
        // Name the content: v3 derives the whole-file blob hash in pass 2
        // (a full re-read streaming over the pack-resident chunks — that
        // pass exists ONLY to derive the legacy key), then appends the
        // manifest keyed by it. Phase 23: on a v4 store the spliced chunk
        // list IS the key — pass 2 is skipped entirely (the staged commit
        // drops its full re-read), and the manifest-body hash names the
        // content.
        let mut hashes = Vec::with_capacity(count as usize);
        for i in 0..count {
            match stage.chunks.get(&i) {
                Some(StageChunk::Clean(h)) => hashes.push(*h),
                _ => return Err(io_err(libc::EIO)),
            }
        }
        let blob_hash = if self.store.identity_v4() {
            self.store
                .manifest_identity(stage.len, &hashes, ZERO_HASH)
        } else {
            self.store
                .blob_hash_from_chunks(stage.len, &hashes)
                .map_err(map_cas)?
        };
        self.store
            .write_manifest(stage.len, &hashes, &blob_hash)
            .map_err(map_cas)?;
        self.commit_content_hash(node, blob_hash, true)
    }

    /// Tier-2 entry point for the fsync-class ops: synchronous (the Phase 4
    /// contract) unless 17-F2 deferred mode is armed — then the op returns
    /// after the Tier-1 persist and the flusher thread covers the pack sync
    /// within <= defer_fsync_ms. The crash window widens by exactly that
    /// bound; Tier-3 commits are unaffected (`write_ref` self-syncs), and
    /// `destroy()` closes the window with a final synchronous fsync.
    fn maybe_tier2_fsync(&self) -> io::Result<()> {
        if self.defer_fsync_ms == 0 {
            return self.tier2_fsync();
        }
        Ok(())
    }

    /// Tier 2 — Durable bytes: fsync everything appended to the pack files
    /// so far (data before metadata, the pack ordering rule). Whole-pending
    /// by design: the pack fsync is whole-file anyway, so subset precision
    /// would save nothing (spec open question 2). Tier 2 orders bytes into
    /// the store; only a Tier 3 checkpoint makes the tree durable. Reached
    /// directly by the 17-F2 flusher; fsync-class ops go through
    /// `maybe_tier2_fsync`.
    fn tier2_fsync(&self) -> io::Result<()> {
        let _st = crate::census::stage(crate::census::Stage::StoreTier2);
        let pending: Vec<Hash> = self.store.pending_snapshot().into_iter().collect();
        crate::census::stage_gauge(
            crate::census::Stage::Tier2PendingObjs,
            pending.len() as u64,
        );
        if pending.is_empty() {
            // Nothing written since the last fsync/checkpoint: already durable.
            return Ok(());
        }
        self.store.fsync_pending(&pending).map_err(map_cas)
    }

    // -- tombstones and node severance -------------------------------------

    /// Hide `path`: a WorkingTree-aware remove when the path is not visible
    /// in the RAFS base (delta-only paths are hygienically erased, base-map
    /// paths tombstoned by the tree itself), an explicit whiteout otherwise
    /// (the tree's hygiene does not know about the RAFS base).
    fn hide_path(&self, path: &[u8], rafs_visible: bool) -> io::Result<()> {
        if rafs_visible {
            self.wt.upsert(path, tombstone_entry());
        } else {
            self.wt.try_remove(path)?;
        }
        Ok(())
    }

    /// Sever a node's path identity after the path was removed or replaced:
    /// group nodes (key `OverlayShared`) survive until the last member goes
    /// (generation bumped on the link-count change; path re-pointed to a
    /// surviving member; when exactly one member survives, its block loses
    /// the shared marker and the node demotes back to plain `Overlay` —
    /// later resolves and severs see a plain file again); every other node
    /// is marked deleted and retires its key. `snapshot` is the path's live
    /// WorkingTree entry from before the removal. Runs inside the caller's
    /// identity-lock section.
    fn sever_node(&self, node: &Node, snapshot: Option<WtEntry>) -> io::Result<()> {
        if let NodeKey::OverlayShared(g) = &node.key {
            let survivors = self.group_member_paths(*g)?;
            if !survivors.is_empty() {
                self.table.bump_generation(node.id);
                if !survivors.contains(&node.path) {
                    self.table.update_path(node.id, &survivors[0]);
                }
                if survivors.len() == 1 {
                    let se = self
                        .wt
                        .try_lookup(&survivors[0])?
                        .ok_or_else(|| io_err(libc::ESTALE))?;
                    let mut sb = self.read_attrs_opt(&se)?;
                    sb.xattrs.retain(|(n, _)| n.as_slice() != XATTR_SHARED);
                    let new_attrs = self.write_attrs_opt(&sb)?;
                    self.wt.upsert(
                        &survivors[0],
                        WtEntry {
                            attrs: new_attrs,
                            ..se
                        },
                    );
                    self.table.rekey(node.id, NodeKey::Overlay(*g));
                }
                return Ok(());
            }
        }
        self.table.mark_deleted(node.id, snapshot);
        Ok(())
    }

    /// All live WorkingTree paths carrying an inode id (O(tree), acceptable
    /// for Phase 3; a group index is a later optimization). Called only for
    /// `OverlayShared`-keyed nodes, so the id always names a group.
    fn group_member_paths(&self, group: Hash) -> io::Result<Vec<Vec<u8>>> {
        let mut members = Vec::new();
        let mut err = None;
        self.wt.try_for_each(&mut |p, e| {
            if err.is_some() {
                return;
            }
            match read_inode_id(&self.store, e) {
                Ok(Some(g)) if g == group => members.push(p.to_vec()),
                Ok(_) => {}
                Err(e) => err = Some(e),
            }
        })?;
        match err {
            Some(e) => Err(map_cas(e)),
            None => {
                members.sort();
                Ok(members)
            }
        }
    }

    // -- directory merging -------------------------------------------------

    /// Merged children of a directory node: WorkingTree children directly
    /// under the dir (delta additions/modifications minus tombstones, plus
    /// base-map entries) merged with RAFS children of the dir's base
    /// location; overlay shadows base by name, tombstones hide base
    /// children. Base children carry their RAFS inode so dirents alias image
    /// hardlinks to one node.
    fn merged_children(&self, node: &Node) -> io::Result<BTreeMap<Vec<u8>, ChildKind>> {
        let mut merged: BTreeMap<Vec<u8>, ChildKind> = BTreeMap::new();
        // Phase 7.5: subtree-bounded range seek, not a whole-tree scan. The
        // walker already filters to direct children; `direct_child_name`
        // re-derives the name and is guaranteed Some.
        self.wt.try_for_each_child_including_deleted(&node.path, &mut |p, e| {
            if let Some(name) = direct_child_name(&node.path, p) {
                match e.kind {
                    EntryKind::Deleted => {
                        merged.insert(name.to_vec(), ChildKind::Hidden);
                    }
                    _ => {
                        merged.insert(name.to_vec(), ChildKind::Overlay(*e));
                    }
                }
            }
        })?;
        // Tombstones stay in the map until the RAFS children are merged so
        // they keep shadowing their base namesakes; they are filtered at the
        // very end.
        if node.deleted || self.node_is_opaque(node)? {
            merged.retain(|_, v| !matches!(v, ChildKind::Hidden));
            return Ok(merged);
        }
        // RAFS children of the dir's base location. Base-backed nodes go by
        // inode (rename-proof); overlay dirs resolve their rafs_path (the
        // base-prefix rule keeps renamed dirs merged).
        let rafs_dir_ino = match node.backing {
            Backing::Base(ino) => Some(ino),
            Backing::Overlay => self.rafs_ino_at(&node.rafs_path).ok(),
        };
        if let Some(ino) = rafs_dir_ino {
            let dir = map_rafs!(self.sb.get_extended_inode(ino, false))?;
            if dir.is_dir() {
                // Phase 7.5: single-pass dirent walk — the previous
                // `for idx in 0..count { get_child_by_index(idx) }` loop was
                // O(n^2) per directory (each call rescans the dirent array
                // from index 0, direct_v6.rs `get_child_by_index`), measured
                // ~0.7 ms per 100-child dir and the dominant cost of the
                // sweep. The walk hands the same lightweight inode wrapper;
                // `get_attr` on it is cheap (~0.1 us/child, measured).
                let mut handler = |child: Option<Arc<dyn RafsInode>>,
                                   name: std::ffi::OsString,
                                   nid: u64,
                                   _offset: u64|
                 -> io::Result<RafsInodeWalkAction> {
                    let name_b = name.as_os_str().as_bytes();
                    if name_b != b"." && name_b != b".." {
                        // Phase 7.5: capture the mode from the walk's
                        // wrapper; `dir_snapshot` consumes it directly.
                        let mode = child.as_ref().map_or(0, |i| i.get_attr().mode);
                        merged
                            .entry(name_b.to_vec())
                            .or_insert(ChildKind::Base { ino: nid, mode });
                    }
                    Ok(RafsInodeWalkAction::Continue)
                };
                dir.walk_children_inodes(0, &mut handler)?;
            }
        }
        merged.retain(|_, v| !matches!(v, ChildKind::Hidden));
        Ok(merged)
    }

    /// `opendir` snapshot: merged children with nodeids get-or-allocated
    /// WITHOUT taking refs (plain readdir takes no refs; dirent nodeids are
    /// informational). Phase 14 probe/revalidation: the merge and the
    /// per-child attrs reads happen unlocked; the identity-lock pass then
    /// re-walks the WorkingTree child set at the (possibly re-pointed)
    /// parent path and allocates only if it still matches the probe —
    /// readdirplus and lookup can never disagree about a child's nodeid.
    /// Phase 17 opendir cache read side: the node's cached snapshot when the
    /// cache is armed AND the (dir_version, tree epoch) pair still matches.
    /// The entries are cloned out of the shared Arc — the handle owns its
    /// Vec, so the Phase 6 fork state blob shape is unchanged.
    /// Unconditional cache read (validity = the (dir_version, tree epoch)
    /// pair still matches). The p72 fh==0 readdir path is mandatory-cache;
    /// the 17-O opendir path reads it through the `opendir_cache` knob.
    fn dir_cache_lookup(&self, node: &Node) -> Option<Vec<DirSnapEntry>> {
        let slot = node.dir_cache.as_ref()?;
        if slot.version != node.dir_version
            || slot.epoch != self.tree_epoch.load(Ordering::Relaxed)
        {
            return None;
        }
        Some((*slot.entries).clone())
    }

    fn opendir_cache_entries(&self, node: &Node) -> Option<Vec<DirSnapEntry>> {
        if !self.opendir_cache {
            return None;
        }
        self.dir_cache_lookup(node)
    }

    /// p72 A2 (no_opendir): entry source for READDIR/READDIRPLUS arriving
    /// with fh==0 — the kernel negotiated no_opendir, so no opendir handle
    /// exists. Mandatory per-node snapshot cache (pins held by the slot
    /// itself): a hit revalidates (dir_version, tree epoch); a miss builds
    /// dir_snapshot and installs (cache_dir_snapshot fail-closes on a raced
    /// mutation — the fresh build is served uncached).
    fn dir_entries_fh0(&self, inode: u64) -> io::Result<Vec<DirSnapEntry>> {
        let node = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
        if !self.is_dir_node(&node)? {
            return Err(io_err(libc::ENOTDIR));
        }
        if let Some(cached) = self.dir_cache_lookup(&node) {
            crate::census::stage_gauge(crate::census::Stage::OpendirCacheHit, 0);
            self.dir_cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(cached);
        }
        crate::census::stage_gauge(crate::census::Stage::OpendirCacheMiss, 0);
        // p81: the miss carries the dir inode (first-touch vs
        // invalidation split — see census_detail::opendir_miss).
        crate::census_detail::opendir_miss(node.id);
        let built = self.dir_snapshot(&node)?;
        self.table.cache_dir_snapshot(
            node.id,
            node.dir_version,
            self.tree_epoch.load(Ordering::Relaxed),
            std::sync::Arc::new(built.clone()),
        );
        Ok(built)
    }

    fn dir_snapshot(&self, node: &Node) -> io::Result<Vec<DirSnapEntry>> {
        loop {
            // Re-fetch the node each attempt: a rename re-points it, and the
            // probe must read the current view.
            let node = self.table.get(node.id).ok_or_else(|| io_err(libc::ESTALE))?;
            // Probe (unlocked): merged children + per-child identity data
            // (all IO here — attrs blocks, the RAFS child walk).
            let merged = {
                let _st = crate::census::stage(crate::census::Stage::OpendirMerged);
                self.merged_children(&node)?
            };
            let _st_probe = crate::census::stage(crate::census::Stage::OpendirProbe);
            let mut probe: Vec<(Vec<u8>, DirProbe)> = Vec::with_capacity(merged.len());
            for (name, child) in &merged {
                match child {
                    ChildKind::Overlay(e) => {
                        let child_path = join_path(&node.path, name);
                        let child_rafs_path = join_path(&node.rafs_path, name);
                        let block = self.read_attrs_opt(e)?;
                        let (key, rafs_path, backing) =
                            self.child_identity(&child_path, &child_rafs_path, e, &block)?;
                        probe.push((
                            name.clone(),
                            DirProbe::Overlay {
                                e: *e,
                                key,
                                rafs_path,
                                backing,
                                mode: e.mode,
                            },
                        ));
                    }
                    ChildKind::Base { ino, mode } => {
                        probe.push((name.clone(), DirProbe::Base { ino: *ino, mode: *mode }));
                    }
                    ChildKind::Hidden => {
                        probe.push((name.clone(), DirProbe::Hidden));
                    }
                }
            }
            drop(_st_probe);
            let maybe: Option<Vec<DirSnapEntry>> = {
                let _st = crate::census::stage(crate::census::Stage::OpendirAlloc);
                let _g = self.identity_lock();
                let fresh = self.table.get(node.id).ok_or_else(|| io_err(libc::ESTALE))?;
                // Revalidate the WorkingTree child set at the fresh parent
                // path: identical names AND entries (tombstones included).
                let mut cur: BTreeMap<Vec<u8>, WtEntry> = BTreeMap::new();
                self.wt.try_for_each_child_including_deleted(&fresh.path, &mut |p, e| {
                    if let Some(name) = direct_child_name(&fresh.path, p) {
                        cur.insert(name.to_vec(), *e);
                    }
                })?;
                let probe_wt: Vec<(&[u8], &WtEntry)> = probe
                    .iter()
                    .filter_map(|(n, s)| match s {
                        DirProbe::Overlay { e, .. } => Some((n.as_slice(), e)),
                        _ => None,
                    })
                    .collect();
                // Revalidate the probe's OVERLAY child set against the fresh
                // walk: every probed overlay entry must still be present and
                // identical (a rename/unlink/copy-up of a child diverges and
                // forces a re-probe). Tombstones are EXCLUDED on purpose:
                // `merged_children` filters them from the probe, and their
                // churn is freshness, not aliasing — a Deleted-vs-Overlay
                // mismatch still fails the per-entry compare.
                let same = probe_wt.iter().all(|(pn, pe)| {
                    cur.get(*pn).map(|ce| *pe == ce).unwrap_or(false)
                });
                if !same {
                    None
                } else {
                    let mut out = Vec::with_capacity(probe.len());
                    for (name, snap) in &probe {
                        match snap {
                            DirProbe::Overlay {
                                key,
                                rafs_path,
                                backing,
                                mode,
                                ..
                            } => {
                                let child_path = join_path(&fresh.path, name);
                                let (n, _) = self.table.get_or_alloc(
                                    key.clone(),
                                    &child_path,
                                    rafs_path,
                                    *backing,
                                    false,
                                )?;
                                out.push(DirSnapEntry {
                                    name: name.clone(),
                                    nodeid: n.id,
                                    type_: dt_from_mode(*mode),
                                });
                            }
                            DirProbe::Base { ino, mode } => {
                                let child_path = join_path(&fresh.path, name);
                                let child_rafs_path = join_path(&fresh.rafs_path, name);
                                let (n, _) = self.table.get_or_alloc(
                                    NodeKey::Base(*ino),
                                    &child_path,
                                    &child_rafs_path,
                                    Backing::Base(*ino),
                                    false,
                                )?;
                                out.push(DirSnapEntry {
                                    name: name.clone(),
                                    nodeid: n.id,
                                    type_: dt_from_mode(*mode),
                                });
                            }
                            DirProbe::Hidden => {}
                        }
                    }
                    Some(out)
                }
            };
            if let Some(out) = maybe {
                return Ok(out);
            }
            // Diverged between probe and lock: loop and re-probe.
        }
    }

    // -- link groups -------------------------------------------------------

    /// `link()` group maintenance (Phase 14 propagation): after copy-up, the
    /// new member INHERITS the source's inode id (the derivation happened
    /// once, at the source's creation/copy-up). Both blocks gain the
    /// `agentvfs.shared` marker — existing members already carry it — so
    /// group join is O(1) attrs writes (the v2 content+membership
    /// re-derivation and its O(members) rewrite are gone). The source node
    /// re-keys `Overlay` -> `OverlayShared` (same id value); group nodes are
    /// generation-bumped (link-count change). Runs inside the caller's
    /// identity-lock section. Returns the group id and the entry written at
    /// `new_path`, so the caller can build its reply without a racy fresh
    /// tree lookup (see `reply_entry`).
    fn link_establish_group(&self, src: &Node, new_path: &[u8]) -> io::Result<(Hash, WtEntry)> {
        let e = self
            .wt
            .try_lookup(&src.path)?
            .ok_or_else(|| io_err(libc::ESTALE))?;
        let mut block = self.read_attrs_opt(&e)?;
        let gid = block.inode_id.ok_or_else(|| {
            eprintln!("agentvfs: link source without inode id: {}", String::from_utf8_lossy(&src.path));
            io_err(libc::EIO)
        })?;
        set_reserved(&mut block, XATTR_SHARED, b"");
        let shared_attrs = self.write_attrs_opt(&block)?;
        // Re-mark the source entry itself (idempotent on later link()s),
        // then write the new member with the same content and marked block.
        self.wt.upsert(
            &src.path,
            WtEntry {
                attrs: shared_attrs,
                ..e
            },
        );
        let member = WtEntry {
            attrs: shared_attrs,
            ..e
        };
        self.wt.upsert(new_path, member);
        self.table.rekey(src.id, NodeKey::OverlayShared(gid));
        self.table
            .bump_generations(&|n| n.key == NodeKey::OverlayShared(gid));
        Ok((gid, member))
    }

    // -- read paths --------------------------------------------------------

    /// Overlay read: `open_blob` (self-describing — whole or chunked) +
    /// `pread_blob` at `offset` into the guest writer. Bounded by the FUSE
    /// request size, for chunked blobs exactly as for whole ones.
    fn read_overlay(
        &self,
        hash: &Hash,
        w: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
    ) -> io::Result<usize> {
        let view = self.store.open_blob(hash).map_err(map_cas)?;
        if offset >= view.payload_size {
            return Ok(0);
        }
        let real = std::cmp::min(size as u64, view.payload_size - offset) as usize;
        let mut buf = vec![0u8; real];
        self.store.pread_blob(&view, offset, &mut buf).map_err(map_cas)?;
        w.write_all(&buf)?;
        // p90: sealed-delta (CAS) bytes served to the guest.
        crate::census::stage_gauge(crate::census::Stage::ReadOverlayBytes, real as u64);
        Ok(real)
    }

    /// Base read (rafs/src/fs.rs:678): clamp to the inode size, then
    /// `alloc_bio_vecs(.., user_io = true)` + `read_to` per vec. `user_io =
    /// true` is mandatory (the blob cache short-circuits internal IO).
    fn read_base(
        &self,
        rafs_ino: u64,
        w: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
    ) -> io::Result<usize> {
        if offset.checked_add(size as u64).is_none() {
            return Err(io_err(libc::EINVAL));
        }
        let inode = map_rafs!(self.sb.get_inode(rafs_ino, false))?;
        let inode_size = inode.size();
        if offset >= inode_size {
            return Ok(0);
        }
        let real_size = std::cmp::min(size as u64, inode_size - offset);
        let mut result = 0usize;
        let mut io_vecs =
            map_rafs!(inode.alloc_bio_vecs(&self.device, offset, real_size as usize, true))?;
        for v in io_vecs.iter_mut() {
            let r = self.device.read_to(w, v)?;
            result += r;
            if r as u64 != v.size() {
                break;
            }
        }
        // p90: base-image (RAFS blobcache) bytes served to the guest.
        crate::census::stage_gauge(crate::census::Stage::ReadBaseBytes, result as u64);
        Ok(result)
    }

    /// p73 B1: read for a compound-RO handle (fh 0). The guest's compound
    /// open fills the page cache with KEEP_CACHE and never opens a daemon
    /// handle, so FUSE_READ with fh 0 only arrives when the cache was
    /// evicted under pressure — serve straight from the tree/base exactly
    /// like the staged-less tail of `read` (compound handles are read-only;
    /// there is no staged view and no fallback snapshot — resolve live).
    /// p123-sig2: the exactly-one dirty staged sibling scan, serving the
    /// read from that sibling's ChunkedStage. `Ok(None)` = fall through to
    /// the committed view: ZERO dirty staged siblings (nothing unflushed),
    /// or MORE THAN ONE — concurrent unsynchronized writers on one file
    /// have no POSIX read ordering to honor, so no arbitration is invented;
    /// the reader sees committed bytes until a flush settles the tree.
    /// A sibling counts only when `dirty && staged.is_some()` (a CLEAN
    /// staged mirror equals committed content — nothing to divert to).
    /// Locking: the caller holds `handles_lock()` and `stage_read` runs
    /// under it — the own-handle staged path's existing precedent.
    /// The diverted length mirrors the owner-handle view exactly
    /// (`offset >= stage.len` → EOF; clamp + pre-zeroed buf + stage_read).
    fn read_via_dirty_sibling(
        &self,
        files: &HashMap<u64, FileHandle>,
        node: u64,
        exclude: u64,
        w: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
    ) -> io::Result<Option<usize>> {
        let mut sibling: Option<&ChunkedStage> = None;
        let mut count = 0usize;
        for (id, o) in files {
            // The reading handle is excluded explicitly. It is structurally
            // clean at both call sites (the owner arm runs only under
            // `staged.is_none()`, and the fh0 path has no handle at all),
            // but the rule is about DIRTY STAGED SIBLINGS — say so.
            if *id == exclude || o.node != node || !o.dirty {
                continue;
            }
            let Some(stage) = &o.staged else { continue };
            count += 1;
            if count > 1 {
                return Ok(None);
            }
            sibling = Some(stage);
        }
        let Some(stage) = sibling else { return Ok(None) };
        crate::census::stage_gauge(crate::census::Stage::ReadSiblingStageDivert, 1);
        self.read_sibling_diverts.fetch_add(1, Ordering::Relaxed);
        if offset >= stage.len {
            return Ok(Some(0));
        }
        let end = std::cmp::min(stage.len, offset + size as u64);
        let mut buf = vec![0u8; (end - offset) as usize];
        self.stage_read(stage, offset, &mut buf)?;
        w.write_all(&buf)?;
        Ok(Some(buf.len()))
    }

    fn relless_verdict(&self, node: &Node, flags: u32) -> bool {
        if flags as i32 & libc::O_ACCMODE != libc::O_RDONLY
            || flags as i32 & libc::O_TRUNC != 0
            || !self.relless_ro_on
            || !self.dax_enabled
            || !self.relless_negotiated.load(Ordering::Relaxed)
            || node.scratch
            || node.deleted
            || !matches!(node.backing, Backing::Base(_))
            || self.has_dirty_staged_handle(node.id)
            || !self.dax_marks_node(&node.rafs_path)
        {
            return false;
        }
        if self.dax_layout_mappable(&node.rafs_path) {
            true
        } else {
            crate::census::stage_gauge(crate::census::Stage::OpenRellessDecline, 1);
            false
        }
    }

    /// p123-sig2: whether ANY handle on `node` carries unflushed staged
    /// bytes — the compound-RO moving-target decline (the compound reply
    /// would land KEEP_CACHE folios built from a view that is about to be
    /// stale). Any count declines; the exactly-one question is `read`'s.
    fn has_dirty_staged_handle(&self, node: u64) -> bool {
        let handles = self.handles_lock();
        handles
            .files
            .values()
            .any(|o| o.node == node && o.dirty && o.staged.is_some())
    }

    fn read_fh0(
        &self,
        inode: u64,
        w: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
    ) -> io::Result<usize> {
        let node = self
            .table
            .get(inode)
            .ok_or_else(|| io_err(libc::ESTALE))?;
        // p123-sig2: the compound-evicted re-read diverts to the exactly-one
        // dirty staged sibling too — the guest's fh-0 handle has no stage of
        // its own to consult. No reading handle exists here, and handle ids
        // start at 1 (`HandleTable::alloc`, next seeded 1): `exclude` 0
        // excludes nothing by construction.
        {
            let handles = self.handles_lock();
            if let Some(n) =
                self.read_via_dirty_sibling(&handles.files, node.id, 0, w, size, offset)?
            {
                return Ok(n);
            }
        }
        if let Some(e) = self.wt.try_lookup(&node.path)? {
            if e.kind != EntryKind::Blob {
                return Err(io_err(libc::EIO));
            }
            return self.read_overlay(&e.hash, w, size, offset);
        }
        match node.backing {
            Backing::Base(ino) => self.read_base(ino, w, size, offset),
            Backing::Overlay => match node.deleted_entry {
                Some(e) if e.kind == EntryKind::Blob => {
                    self.read_overlay(&e.hash, w, size, offset)
                }
                _ => Ok(0),
            },
        }
    }

    fn base_xattr(&self, node: &Node, name: &[u8]) -> io::Result<Option<Vec<u8>>> {
        match node.backing {
            Backing::Base(ino) => {
                let i = map_rafs!(self.sb.get_inode(ino, false))?;
                let v = map_rafs!(i.get_xattr(std::ffi::OsStr::from_bytes(name)))?;
                Ok(v)
            }
            Backing::Overlay => Ok(None),
        }
    }

    fn base_xattr_names(&self, node: &Node) -> io::Result<Vec<Vec<u8>>> {
        match node.backing {
            Backing::Base(ino) => {
                let i = map_rafs!(self.sb.get_inode(ino, false))?;
                let names = map_rafs!(i.get_xattrs())?;
                Ok(names.into_iter().filter(|n| !is_reserved_xattr(n)).collect())
            }
            Backing::Overlay => Ok(vec![]),
        }
    }

    // -- rename ------------------------------------------------------------

    /// File rename: copy-up first if base-backed, sever the destination
    /// occupant, move the WorkingTree entry (hardlink-aware), whiteout the
    /// source if the base still resolves there, then re-point live nodes.
    /// Rename does not bump generations.
    fn rename_file(
        &self,
        olddir: u64,
        oldname: &[u8],
        newdir: u64,
        newname: &[u8],
        src: &Node,
        dst: Option<&Node>,
    ) -> io::Result<u32> {
        // copy_up first (its own identity section; content IO stays off the
        // lock): the source becomes an overlay entry carrying a minted id.
        self.copy_up(src)?;
        let to;
        let src_dtype;
        {
            // Identity critical section: parent paths refreshed, src/dst
            // revalidated, then the move + table path scan — atomically
            // w.r.t. all resolves.
            let _g = self.identity_lock();
            let oparent = self.table.get(olddir).ok_or_else(|| io_err(libc::ESTALE))?;
            let nparent = self.table.get(newdir).ok_or_else(|| io_err(libc::ESTALE))?;
            if oparent.deleted || nparent.deleted {
                return Err(io_err(libc::ENOENT));
            }
            let from = join_path(&oparent.path, oldname);
            to = join_path(&nparent.path, newname);
            let from_rafs = join_path(&oparent.rafs_path, oldname);
            let to_rafs = join_path(&nparent.rafs_path, newname);
            // The name must still name the resolved source — a rename
            // landing since the probe linearizes before this op (ENOENT).
            // p81: the rechecked entry's mode carries the moved child's
            // dtype for the parents' cache patch (immutable file-type bits,
            // copy-up-preserving).
            src_dtype = match self.recheck_node(src, &from, &from_rafs)? {
                Recheck::Overlay(e) => dt_from_mode(e.mode),
                Recheck::Base | Recheck::Gone => return Err(io_err(libc::ENOENT)),
            };
            if let Some(d) = dst {
                if !matches!(self.recheck_node(d, &to, &to_rafs)?, Recheck::Gone) {
                    let d_entry = self.wt.try_lookup(&to)?;
                    self.hide_path(&to, self.rafs_has(&to_rafs))?;
                    self.sever_node(d, d_entry)?;
                }
            }
            self.wt
                .rename_entry_with_store(&self.store, &from, &to)
                .map_err(map_cas)?;
            // rename_entry_with_store is RAFS-unaware: if the base still
            // resolves the source path it would reappear — whiteout it.
            if self.rafs_has(&from_rafs) {
                self.wt.upsert(&from, tombstone_entry());
            }
            self.table.rewrite_prefix(&from, &to);
        }
        // Chain-completeness for the destination: `to` may live under base
        // dirs with no WorkingTree entries yet. (`from`'s chain was already
        // completed by the copy-up above, or by the mutation that first
        // brought the entry into the tree.)
        self.ensure_ancestors(&to)?;
        // Phase 21 §10: a renamed-over scratch-backed destination whose
        // sever drained it immediately drops its scratch here; otherwise
        // the last forget/release does. The renamed SOURCE keeps its
        // scratch — identity is path-independent (Phase 14).
        if let Some(d) = dst {
            self.maybe_drop_scratch(d.id);
        }
        Ok(src_dtype)
    }

    /// Directory rename (the base-prefix rule — the subtlest semantic in the
    /// spec): `rename_dir` rewrites the WorkingTree subtree prefix; the
    /// renamed overlay dir records `base_prefix = source rafs_path` in its
    /// attrs block, and resolution under it falls back to RafsSuper at
    /// `base_prefix + rest`. This keeps rename O(shadow set), not O(subtree).
    /// Phase 14: the whole move — scan, anchor build, publish, table path
    /// rewrite — runs inside the identity-lock section (all metadata; the
    /// collected data is current by construction), and identity keys are
    /// never touched (inode ids are rename-invariant).
    fn rename_dir(
        &self,
        olddir: u64,
        oldname: &[u8],
        newdir: u64,
        newname: &[u8],
        src: &Node,
        dst: Option<&Node>,
    ) -> io::Result<()> {
        let to;
        let from;
        {
            let _g = self.identity_lock();
            let oparent = self.table.get(olddir).ok_or_else(|| io_err(libc::ESTALE))?;
            let nparent = self.table.get(newdir).ok_or_else(|| io_err(libc::ESTALE))?;
            if oparent.deleted || nparent.deleted {
                return Err(io_err(libc::ENOENT));
            }
            from = join_path(&oparent.path, oldname);
            to = join_path(&nparent.path, newname);
            let from_rafs = join_path(&oparent.rafs_path, oldname);
            let to_rafs = join_path(&nparent.rafs_path, newname);
            // src must still be named by `from` (else this op linearizes
            // after the rename that took it — ENOENT).
            if matches!(self.recheck_node(src, &from, &from_rafs)?, Recheck::Gone) {
                return Err(io_err(libc::ENOENT));
            }
            if let Some(d) = dst {
                if !matches!(self.recheck_node(d, &to, &to_rafs)?, Recheck::Gone) {
                    let d_entry = self.wt.try_lookup(&to)?;
                    self.hide_path(&to, self.rafs_has(&to_rafs))?;
                    self.sever_node(d, d_entry)?;
                }
            }
            // The base->base mapping: children of the renamed dir keep
            // resolving at the source's RAFS location.
            let base_prefix = if self.rafs_has(&src.rafs_path) {
                Some(src.rafs_path.clone())
            } else {
                None
            };
            // Collect whiteouts under `from` BEFORE the move: they hide RAFS
            // base entries, and WorkingTree hygiene (which knows only the CAS
            // base map, not the RAFS image) would erase them when rename_dir
            // "moves a whiteout" to a path that has no CAS-base entry. They are
            // re-materialized explicitly below wherever the base actually has
            // the namesake entry. Visibility is checked at each whiteout's
            // RAFS-side location, which follows the DEEPEST base_prefix anchor
            // above it (nested renamed dirs keep their own prefixes).
            let mut whiteouts: Vec<Vec<u8>> = Vec::new();
            let mut prefixes: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
            self.wt.try_for_each_including_deleted(&mut |p, e| {
                let under = p.len() > from.len()
                    && p.starts_with(from.as_slice())
                    && p.get(from.len()) == Some(&b'/');
                if e.kind == EntryKind::Deleted && under {
                    whiteouts.push(p.to_vec());
                } else if e.kind == EntryKind::Tree && (under || p == from.as_slice()) {
                    if let Some(h) = e.attrs {
                        if let Ok(block) = read_attrs_block(&self.store, &h) {
                            if let Some(bp) = attrs_base_prefix(&block) {
                                prefixes.push((p.to_vec(), bp));
                            }
                        }
                    }
                }
            })?;
            // The top-level anchor: the source's own RAFS-side location.
            prefixes.push((from.clone(), src.rafs_path.clone()));
            // Longest path first, so the deepest anchor wins.
            prefixes.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
            let rafs_side = |p: &[u8]| -> Vec<u8> {
                for (q, bp) in &prefixes {
                    let at_or_under = p == q
                        || (p.len() > q.len() && p.starts_with(q.as_slice()) && p.get(q.len()) == Some(&b'/'));
                    if at_or_under {
                        let mut out = bp.clone();
                        out.extend_from_slice(&p[q.len()..]);
                        return out;
                    }
                }
                p.to_vec()
            };
            self.wt.try_rename_dir(&from, &to)?;
            for p in &whiteouts {
                let rest = &p[from.len()..]; // leading '/' included
                let mut np = to.clone();
                np.extend_from_slice(rest);
                if self.rafs_has(&rafs_side(p)) {
                    self.wt.upsert(&np, tombstone_entry());
                }
            }
            // Ensure the overlay dir entry at `to` (a pure-base source dir has
            // no WorkingTree entry to move: build it from the image), then
            // anchor base_prefix in its attrs block.
            let mut e = match self.wt.try_lookup(&to)? {
                Some(e) if e.kind == EntryKind::Tree => e,
                _ => {
                    let rafs_ino = self.rafs_ino_at(&src.rafs_path)?;
                    let inode = map_rafs!(self.sb.get_inode(rafs_ino, false))?;
                    let attr = inode.get_attr();
                    WtEntry {
                        kind: EntryKind::Tree,
                        hash: ZERO_HASH,
                        mode: attr.mode,
                        uid: attr.uid,
                        gid: attr.gid,
                        attrs: None,
                    }
                }
            };
            let mut block = self.read_attrs_opt(&e)?;
            if let Some(bp) = &base_prefix {
                set_reserved(&mut block, XATTR_BASE_PREFIX, bp);
            }
            // Phase 14: the anchor entry needs an inode id — a moved entry
            // keeps its own (rename-invariant); a fresh anchor built from the
            // image mints one with `to` as its creation path.
            let anchor_id = match block.inode_id {
                Some(id) => id,
                None => {
                    // Tree entries carry ZERO_HASH by construction: mint by
                    // the dir-tagged derivation (same formula mkdir and
                    // ensure_ancestors use, so re-synthesis agrees).
                    // Phase 14-followup: probed for a live collision (a
                    // same-inputs id held at another path mints salted).
                    let id = if e.hash == ZERO_HASH {
                        self.collision_free_id(
                            crate::attrs::derive_dir_inode_id(&to),
                            &to,
                            &|s| crate::attrs::derive_dir_inode_id_salted(&to, s),
                        )
                    } else {
                        self.collision_free_id(
                            crate::attrs::derive_inode_id(&e.hash, &to),
                            &to,
                            &|s| crate::attrs::derive_inode_id_salted(&e.hash, &to, s),
                        )
                    };
                    block.inode_id = Some(id);
                    id
                }
            };
            let (sec, nsec) = now_secs();
            set_attrs_mtime(&mut block, sec, nsec);
            e.attrs = self.write_attrs_opt(&block)?;
            self.wt.upsert(&to, e);
            // Whiteout the source if the image still resolves it.
            if self.rafs_has(&src.rafs_path) {
                self.wt.upsert(&from, tombstone_entry());
            }
            // Node state: a pure-base source node flips to overlay keyed by
            // the anchor's id; its rafs_path stays — it IS the base_prefix.
            // Rename does not bump generations.
            if matches!(src.backing, Backing::Base(_)) {
                self.table.set_backing(src.id, Backing::Overlay);
                self.table.rekey(src.id, NodeKey::Overlay(anchor_id));
            }
            self.table.rewrite_prefix(&from, &to);
        }
        // Chain-completeness on both ends: the destination subtree and the
        // source whiteout must each be reachable from the root at commit
        // time, even under base dirs with no WorkingTree entries yet.
        self.ensure_ancestors(&to)?;
        self.ensure_ancestors(&from)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// DAX helpers
// ---------------------------------------------------------------------------

impl AgentVfs {
    /// Resolve a `RafsInodeExt` by walking `rafs_path` from the RAFS root.
    ///
    /// RAFS v6 direct mode's `get_extended_inode(ino)` only supports
    /// directories; regular files must be reached via `get_child_by_name` from
    /// their parent directory. This helper works for all RAFS versions/modes
    /// because it mirrors `RafsSuper::ino_from_path` but keeps the extended
    /// inode object instead of discarding it.
    fn rafs_ext_inode_by_path(&self, rafs_path: &[u8]) -> io::Result<Arc<dyn RafsInodeExt>> {
        let p = Path::new(std::ffi::OsStr::from_bytes(rafs_path));
        let root_ino = self.sb.superblock.root_ino();
        let mut parent = map_rafs!(self.sb.get_extended_inode(root_ino, false))?;
        for comp in p.components().skip(1) {
            match comp {
                std::path::Component::Normal(name) => {
                    parent = map_rafs!(parent.get_child_by_name(name))?;
                }
                _ => return Err(io_err(libc::EINVAL)),
            }
        }
        Ok(parent)
    }

    /// Gather the RAFS chunks covering the FILE-relative range
    /// `[start, start + len)` for a base regular file, each paired with its
    /// file-relative start offset (accumulated from uncompressed sizes — the
    /// `BlobChunkInfo` trait exposes no file offset for v6 chunks). Verifies
    /// that all chunks belong to the same blob and are contiguous in
    /// uncompressed (blob-offset) space — the precondition for a flat DAX
    /// mapping of the blobcache file. Returns the chunks in file order.
    fn dax_chunks_for_range(
        &self,
        inode: &dyn RafsInodeExt,
        start: u64,
        len: u64,
) -> io::Result<Vec<(u64, Arc<dyn BlobChunkInfo>)>> {
        let end = start + len;
        let chunk_count = inode.get_chunk_count();
        let mut chunks = Vec::new();
        let mut prev_end: Option<u64> = None;
        let mut blob_idx: Option<u32> = None;
        let mut file_pos: u64 = 0;

        for i in 0..chunk_count {
            let chunk = map_rafs!(inode.get_chunk_info(i))?;
            // Range filtering is in FILE-offset space — chunk
            // uncompressed_offset() is blob-absolute and the two coincide
            // only for the file that happens to start the blob.
            let fstart = file_pos;
            let fend = fstart + chunk.uncompressed_size() as u64;
            file_pos = fend;
            // Skip chunks wholly before the range.
            if fend <= start {
                continue;
            }
            // Stop once past the range.
            if fstart >= end {
                break;
            }
            // Same-blob check.
            match blob_idx {
                None => blob_idx = Some(chunk.blob_index()),
                Some(idx) if idx != chunk.blob_index() => {
                    warn!(
                        "agentvfs: DAX chunks not single-blob (ENOSYS): chunk {} blob {} != {}",
                        i,
                        chunk.blob_index(),
                        idx
                    );
                    return Err(io_err(libc::ENOSYS));
                }
                _ => {}
            }
            // Contiguity in blob (uncompressed-offset) space.
            let cstart = chunk.uncompressed_offset();
            let cend = cstart + chunk.uncompressed_size() as u64;
            if let Some(pe) = prev_end {
                if cstart != pe {
                    warn!(
                        "agentvfs: DAX chunks non-contiguous (ENOSYS): chunk {} starts at {} != {}",
                        i, cstart, pe
                    );
                    return Err(io_err(libc::ENOSYS));
                }
            }
            prev_end = Some(cend);
            chunks.push((fstart, chunk));
        }
        Ok(chunks)
    }

    /// Shared DAX map pipeline behind `setupmapping` and the restore-time
    /// re-map: resolve the base file's chunks for the rounded range,
    /// materialize them in the blobcache, then SHMEM_MAP the range at the
    /// guest-chosen window offset.
    fn dax_map_node_range(
        &self,
        node: &Node,
        foffset: u64,
        len: u64,
        flags: u64,
        moffset: u64,
        vu_req: &mut dyn fuse_backend_rs::transport::FsCacheReqHandler,
    ) -> io::Result<()> {
        // Phase 21 §3 branch order: scratch-backed nodes map the scratch fd
        // (flat: fd_offset == map_start), skipping chunk resolution; flags
        // pass through — READ maps RO, WRITE maps RW.
        if node.scratch {
            crate::census::stage_gauge(crate::census::Stage::DaxScratchMap, 0);
            return self.dax_map_scratch_range(node, foffset, len, flags, moffset, vu_req);
        }
        // Only base-backed regular files are DAX-mappable otherwise. Fresh
        // overlay files are never FUSE_ATTR_DAX-marked (entry_for), so the
        // guest keeps them on the plain FUSE path and this ENOSYS is
        // defensive.
        if matches!(node.backing, Backing::Overlay) {
            warn!(
                "agentvfs: DAX read mapping declined (ENOSYS): overlay-backed node, \
                 path {:?} foffset {} len {}",
                String::from_utf8_lossy(&node.rafs_path),
                foffset,
                len
            );
            return Err(io_err(libc::ENOSYS));
        }
        let rafs_inode = {
            let _st = crate::census::stage(crate::census::Stage::DaxMetaInode);
            self.rafs_ext_inode_by_path(&node.rafs_path)?
        };
        if !rafs_inode.is_reg() {
            warn!(
                "agentvfs: DAX read mapping declined (ENOSYS): not a regular file in the \
                 RAFS metadata, path {:?} foffset {} len {}",
                String::from_utf8_lossy(&node.rafs_path),
                foffset,
                len
            );
            return Err(io_err(libc::ENOSYS));
        }

        let file_size = rafs_inode.size();
        if foffset >= file_size {
            return Err(io_err(libc::EINVAL));
        }
        // The kernel rounds setupmapping ranges out to the 2 MiB mapping
        // unit, so foffset+len commonly overshoots EOF — clamp, don't
        // reject (the tail clamps below keep the map inside the materialized
        // chunk bytes).
        let len = std::cmp::min(len, file_size - foffset);
        if len == 0 {
            return Ok(());
        }

        const MAPPING_UNIT_SIZE: u64 = 0x200000;
        let map_start = round_down(foffset, MAPPING_UNIT_SIZE);
        let map_end = round_up(foffset + len, MAPPING_UNIT_SIZE);
        let map_len = map_end - map_start;

        // Resolve the chunks covering the rounded range (file-offset space)
        // and verify they are contiguous in uncompressed-offset space.
        let chunks = {
            let _st = crate::census::stage(crate::census::Stage::DaxMetaChunks);
            self.dax_chunks_for_range(&*rafs_inode, map_start, map_len)?
        };
        if chunks.is_empty() {
            return Err(io_err(libc::EINVAL));
        }
        let blob_index = chunks[0].1.blob_index();
        let blob_infos = self.sb.superblock.get_blob_infos();
        let blob_info = blob_infos
            .get(blob_index as usize)
            .ok_or_else(|| io_err(libc::EIO))?;
        let blob_id = blob_info.blob_id();

        // Blob-absolute offset of file byte `map_start`: chunks[0].0 is the
        // file-relative start of the first chunk covering the range.
        let fd_offset = chunks[0].1.uncompressed_offset() + (map_start - chunks[0].0);
        let last = chunks.last().expect("chunks non-empty");
        let fetch_end = last.1.uncompressed_offset() + last.1.uncompressed_size() as u64;

        // CRITICAL: materialize every chunk in the range before any SHMEM_MAP
        // call. A hole in the cache file would silently serve zeros through
        // DAX. fetch_range_synchronous blocks until the bytes are persisted.
        // The range is clamped to the covering chunks — the rounded map range
        // can run past the file's last chunk.
        //
        // p124 T1: the FIRST map of a file in this daemon lifetime fetches
        // the file's WHOLE chunk run instead of just the faulted range. The
        // p124 sizing census put the cold first-touch at 1–7 ms/map (77.7%
        // of pylint's map serve), serialized on the guest's fault, and the
        // p92 mark⇒mappable contract guarantees a DAX-marked file's chunks
        // are ONE contiguous run in one blob — so the whole run is a single
        // fetch span and the guest's next faults of the file run warm. The
        // warmed latch keeps every later map at today's cost (it never
        // re-checks the run), and the fetch strips already-ready chunks
        // internally, so a warm-ish first touch only fetches the missing
        // tail. The map geometry below is untouched (the run only widens
        // WHAT is materialized, never what is mapped); failure semantics
        // are the existing ones — the single fetch's failure fails the map
        // with EIO exactly as the range fetch it replaces, and a whole-run
        // resolution that declines (a layout the mark contract excludes)
        // falls back to the range fetch rather than inventing a new error.
        let first_touch = self.dax_run_prefetch_on
            && self.dax_run_warmed.lock().unwrap().insert(rafs_inode.ino());
        let prefetch = if first_touch {
            match self.dax_chunks_for_range(&*rafs_inode, 0, file_size) {
                Ok(run) if !run.is_empty() => {
                    let run_start = run[0].1.uncompressed_offset();
                    let run_last = run.last().expect("run chunks non-empty");
                    let run_end =
                        run_last.1.uncompressed_offset() + run_last.1.uncompressed_size() as u64;
                    self.dax_run_prefetches.fetch_add(1, Ordering::Relaxed);
                    crate::census::stage_gauge(
                        crate::census::Stage::DaxPrefetchRun,
                        run_end - run_start,
                    );
                    BlobPrefetchRequest {
                        blob_id: blob_id.to_string(),
                        offset: run_start,
                        len: run_end - run_start,
                    }
                }
                _ => BlobPrefetchRequest {
                    blob_id: blob_id.to_string(),
                    offset: fd_offset,
                    len: fetch_end - fd_offset,
                },
            }
        } else {
            BlobPrefetchRequest {
                blob_id: blob_id.to_string(),
                offset: fd_offset,
                len: fetch_end - fd_offset,
            }
        };
        {
            let _st = crate::census::stage(crate::census::Stage::DaxFetch);
            self.device
                .fetch_range_synchronous(&[prefetch])
                .map_err(|_| io_err(libc::EIO))?;
        }

        // Open the blobcache data file to obtain an fd for the VMM mapping.
        let data_path = self
            .blobcache_work_dir
            .join(format!("{}{}", blob_id, nydus_storage::cache::BLOB_DATA_FILE_SUFFIX));
        let data_file = {
            let _st = crate::census::stage(crate::census::Stage::DaxFdOpen);
            std::fs::OpenOptions::new()
                .read(true)
                .open(&data_path)
                .map_err(|e| {
                    warn!("agentvfs: cannot open blobcache data file {:?}: {}", data_path, e);
                    io_err(libc::EIO)
                })?
        };

        // The blobcache stores raw bytes at their uncompressed blob offsets.
        // The guest memory offset corresponding to map_start is moffset
        // adjusted by the same delta.
        let mem_offset = moffset
            .checked_sub(foffset - map_start)
            .ok_or_else(|| io_err(libc::EINVAL))?;

        // Never map pages wholly beyond the materialized range: for a file at
        // the end of the blob those pages would lie past the cache file's
        // end, and a guest touch would SIGBUS the VMM. The kernel zero-fills
        // the final partial page of an mmap'd file, so rounding the end UP to
        // the next page is safe. Coverage of the guest-requested
        // [foffset, foffset+len) is unaffected — it is chunk-backed.
        let page_end = round_up(fetch_end, 4096);
        let map_len = std::cmp::min(map_len, page_end.saturating_sub(fd_offset));

        // One SHMEM_MAP covers the whole range (page granularity is the only
        // host-side constraint; the guest's own 2 MiB dmapping units are
        // guest-internal).
        {
            let _st = crate::census::stage(crate::census::Stage::DaxVuMap);
            vu_req.map(fd_offset, mem_offset, map_len, flags, data_file.as_raw_fd())?;
        }
        Ok(())
    }

    /// Content source for scratch (re)materialization (Phase 21 §7): the
    /// WorkingTree overlay entry when it still names this file, else the
    /// immutable RAFS base — a rollback can take the path back to a
    /// base-only root, and base content is root-independent. `None` when
    /// the path is absent from the resolved tree entirely (a whiteout or a
    /// non-reg base) or an overlay entry names a DIFFERENT file (a
    /// recreated path): the caller applies the zeroing rule (rollback) or
    /// fails EIO (on-demand materialization).
    fn dax_scratch_source(&self, node: &Node) -> io::Result<Option<ScratchSource>> {
        if node.deleted {
            // Deleted-but-mapped (unlinked with a live window): the last
            // live entry snapshot is the content source, mirroring the
            // read path's deleted_entry fallback.
            return Ok(node
                .deleted_entry
                .filter(|e| e.kind == EntryKind::Blob)
                .map(|e| ScratchSource::Cas(e.hash)));
        }
        match self.wt.try_lookup_raw(&node.path)? {
            Some(e) if e.kind == EntryKind::Blob => {
                // Identity check: the overlay entry must name THIS file.
                let matches = match &node.key {
                    NodeKey::Overlay(id) | NodeKey::OverlayShared(id) => {
                        read_inode_id(&self.store, &e).map_err(map_cas)?.as_ref() == Some(id)
                    }
                    NodeKey::Base(_) => false,
                };
                Ok(matches.then_some(ScratchSource::Cas(e.hash)))
            }
            // A whiteout (the resolved tree deletes the path) or a non-blob
            // entry: absent as far as this file is concerned.
            Some(_) => Ok(None),
            None => match self.rafs_ext_inode_by_path(&node.rafs_path) {
                Ok(ri) if ri.is_reg() => Ok(Some(ScratchSource::Base(ri.ino(), ri.size()))),
                Ok(_) => Ok(None),
                Err(e) if e.raw_os_error() == Some(libc::EIO) => Err(e),
                Err(_) => Ok(None),
            },
        }
    }

    /// Stream a source's content into `file` at offset 0 in CHUNK_SIZE
    /// slices (pwrite — in place, so MAP_SHARED window pages see the swap).
    /// Returns the content length. `buf` is a scratch pad of CHUNK_SIZE.
    fn dax_scratch_write_source(
        &self,
        file: &std::fs::File,
        src: &ScratchSource,
        buf: &mut [u8],
    ) -> io::Result<u64> {
        match src {
            ScratchSource::Cas(h) => {
                let view = self.store.open_blob(h).map_err(map_cas)?;
                let mut off = 0u64;
                while off < view.payload_size {
                    let n = std::cmp::min(CHUNK_SIZE as u64, view.payload_size - off) as usize;
                    self.store
                        .pread_blob(&view, off, &mut buf[..n])
                        .map_err(map_cas)?;
                    file.write_all_at(&buf[..n], off)?;
                    off += n as u64;
                }
                Ok(view.payload_size)
            }
            ScratchSource::Base(ino, size) => {
                // Same streaming base-read shape as copy_up's chunked branch.
                let mut off = 0u64;
                while off < *size {
                    let n = std::cmp::min(CHUNK_SIZE as u64, size - off) as usize;
                    let mut w = SliceWriter::new(&mut buf[..n]);
                    let got = self.read_base(*ino, &mut w, n as u32, off)?;
                    if got != n {
                        return Err(io_err(libc::EIO));
                    }
                    file.write_all_at(&buf[..n], off)?;
                    off += n as u64;
                }
                Ok(*size)
            }
        }
    }

    /// Phase 21 §2: return the node's scratch file, materializing it from
    /// the WorkingTree entry's CAS content when missing (first use after
    /// copy-up, after a mount wiped `dax-scratch/`, or after a restore).
    /// Created 0600 and fsync'd (file + dir) before registration — the
    /// scratch is the mutable data plane; its creation obeys the same
    /// durability discipline as a staged write. Registered CLEAN: the
    /// materialized content equals the tree entry's. Content is streamed in
    /// CHUNK_SIZE slices (no whole-file Vec). The registry lock is held
    /// across the materialization, serializing concurrent creators.
    fn dax_scratch_ensure(&self, node: &Node) -> io::Result<PathBuf> {
        let mut reg = self.dax_scratch.lock().unwrap();
        if let Some(rec) = reg.get(&node.id) {
            return Ok(rec.path.clone());
        }
        let src = self
            .dax_scratch_source(node)?
            .ok_or_else(|| io_err(libc::EIO))?;
        let dir = self.store_root.join(DAX_SCRATCH_DIR);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(node.id.to_string());
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        let mut buf = vec![0u8; CHUNK_SIZE];
        self.dax_scratch_write_source(&file, &src, &mut buf)?;
        file.sync_all()?;
        std::fs::File::open(&dir)?.sync_all()?;
        reg.insert(
            node.id,
            ScratchRec {
                path: path.clone(),
                dirty: false,
                fuse_dirty: false,
                live_write: false,
                defer_truncate_to: None,
            },
        );
        Ok(path)
    }

    /// Phase 21 §3 scratch branch of the map pipeline: the scratch is flat
    /// (file offset == guest foffset), so the whole chunk-resolution and
    /// materialization pipeline is skipped; the EOF clamp, 2 MiB rounding,
    /// page-end clamp, and SHMEM_MAP tail are shared with the base path's
    /// shape. Flags pass through: READ requests map RO, WRITE requests RW.
    fn dax_map_scratch_range(
        &self,
        node: &Node,
        foffset: u64,
        len: u64,
        flags: u64,
        moffset: u64,
        vu_req: &mut dyn fuse_backend_rs::transport::FsCacheReqHandler,
    ) -> io::Result<()> {
        let path = self.dax_scratch_ensure(node)?;
        let file_size = std::fs::metadata(&path)?.len();
        if foffset >= file_size {
            return Err(io_err(libc::EINVAL));
        }
        // Same overshoot-at-EOF clamp as the base path (the kernel rounds
        // ranges out to the 2 MiB mapping unit).
        let len = std::cmp::min(len, file_size - foffset);
        if len == 0 {
            return Ok(());
        }

        const MAPPING_UNIT_SIZE: u64 = 0x200000;
        let map_start = round_down(foffset, MAPPING_UNIT_SIZE);
        let map_end = round_up(foffset + len, MAPPING_UNIT_SIZE);
        let map_len = map_end - map_start;

        // Flat scratch: the fd offset IS the file offset of map_start.
        let fd_offset = map_start;
        let data_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| {
                warn!("agentvfs: cannot open scratch file {:?}: {}", path, e);
                io_err(libc::EIO)
            })?;
        let mem_offset = moffset
            .checked_sub(foffset - map_start)
            .ok_or_else(|| io_err(libc::EINVAL))?;

        // Same SIGBUS guard as the base path: never map pages wholly beyond
        // the scratch's end (a guest touch there would SIGBUS the VMM); the
        // kernel zero-fills the final partial page, so rounding UP is safe.
        let page_end = round_up(file_size, 4096);
        let map_len = std::cmp::min(map_len, page_end.saturating_sub(fd_offset));

        vu_req.map(fd_offset, mem_offset, map_len, flags, data_file.as_raw_fd())?;
        Ok(())
    }

    /// Phase 21 §10: mirror a guest truncate into the scratch (ftruncate;
    /// the guest's truncate path invalidates its own dmappings and
    /// re-faults) and set the conservative dirty bit (§4). `new_len == 0`
    /// covers O_TRUNC-in-open and create-over. A guest truncate
    /// re-establishes file-length authority: any rollback-deferred truncate
    /// is discarded.
    fn dax_scratch_truncate(&self, node: &Node, new_len: u64) -> io::Result<()> {
        let _merge_back = self.dax_merge_back.try_read().map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "agentvfs: scratch truncate conflicts with merge-back",
            )
        })?;
        let path = self.dax_scratch_ensure(node)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)?;
        file.set_len(new_len)?;
        if let Some(rec) = self.dax_scratch.lock().unwrap().get_mut(&node.id) {
            rec.dirty = true;
            rec.fuse_dirty = true;
            rec.defer_truncate_to = None;
        }
        Ok(())
    }

    /// p96: mirror a FUSE-path write into the node's DAX scratch — the
    /// scratch IS the data plane the guest's DAX window serves without
    /// asking again, so it must carry the staged bytes the moment they land
    /// (the v29 gate's pylint orig-98 failure: an O_TRUNC rewrite left the
    /// scratch at 0 bytes — the next read's setupmapping answered EINVAL —
    /// and a plain append silently served pre-write bytes through the
    /// window). The span is read back from the stage (the source of truth
    /// post-mutation, rewound-reconstruction shapes included). Sets
    /// fuse_dirty so the next commit ingests the scratch whole-file (same
    /// bytes the staged drain lands — idempotent).
    fn dax_scratch_mirror_write(
        &self,
        node: &Node,
        stage: &ChunkedStage,
        start: u64,
        len: u64,
    ) -> io::Result<()> {
        let _merge_back = self.dax_merge_back.try_read().map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "agentvfs: scratch write conflicts with merge-back",
            )
        })?;
        let path = self.dax_scratch_ensure(node)?;
        let mut buf = vec![0u8; len as usize];
        self.stage_read(stage, start, &mut buf)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)?;
        file.write_all_at(&buf, start)?;
        if let Some(rec) = self.dax_scratch.lock().unwrap().get_mut(&node.id) {
            rec.dirty = true;
            rec.fuse_dirty = true;
        }
        Ok(())
    }

    /// Phase 21 §4: set the conservative dirty bit for FUSE-side mutations
    /// of a scratch-backed node that do not change its length (utimens).
    fn dax_scratch_set_dirty(&self, node_id: u64) -> io::Result<()> {
        let _merge_back = self.dax_merge_back.try_read().map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "agentvfs: scratch metadata update conflicts with merge-back",
            )
        })?;
        if let Some(rec) = self.dax_scratch.lock().unwrap().get_mut(&node_id) {
            rec.dirty = true;
            rec.fuse_dirty = true;
        }
        Ok(())
    }

    /// Phase 21 §10 lifecycle: once the node is gone from the inode table
    /// (last forget/release drained the zombie), drop its mapping records
    /// (the guest's dmapping teardown precedes forget — any record left is
    /// a straggler; the VMM's already-established window keeps the
    /// unlinked pages, the POSIX-unlinked-fd semantic extended to the
    /// window), then remove the scratch file and registry entry.
    fn maybe_drop_scratch(&self, node_id: u64) {
        if !self.dax_enabled {
            return;
        }
        if self.table.get(node_id).is_some() {
            return; // live or zombie: the scratch outlives it
        }
        self.dax_maps
            .lock()
            .unwrap()
            .retain(|_, r| r.node != node_id);
        let rec = self.dax_scratch.lock().unwrap().remove(&node_id);
        if let Some(rec) = rec {
            // Best-effort: a stale file is reclaimed by the mount-time wipe.
            let _ = std::fs::remove_file(&rec.path);
        }
    }

    /// Phase 21 §7: re-materialize every scratch from the just-swapped-in
    /// tree, IN PLACE (pwrite — window pages are MAP_SHARED, so the swap is
    /// immediately guest-visible and the VMM's established mappings pin no
    /// stale inode). The content source is the overlay entry when it still
    /// names this file, else the immutable RAFS base (a rollback can take
    /// the path back to a base-only root — `dax_scratch_source`). A shrink
    /// under a live mapping zero-fills the tail instead of truncating (a
    /// guest touch past EOF would SIGBUS the VMM); the truncate is deferred
    /// to the last REMOVEMAPPING/forget (`defer_truncate_to`). A node
    /// absent from the resolved tree gets its scratch zeroed; its
    /// generation bump (in swap_tree) makes path lookups fail naturally
    /// while live mappings keep the zeroed pages. Dirty afterwards =
    /// `live_write`: a still-granted WRITE mapping means potential
    /// un-ingested writes (§4); otherwise the re-materialized content
    /// equals the tree's (clean).
    fn dax_rollback_scratches(&self) -> io::Result<()> {
        if !self.dax_enabled {
            return Ok(());
        }
        let node_ids: Vec<u64> = self.dax_scratch.lock().unwrap().keys().copied().collect();
        if node_ids.is_empty() {
            return Ok(());
        }
        let mut buf = vec![0u8; CHUNK_SIZE];
        // Bounded zero-fills (a scratch can exceed CHUNK_SIZE).
        let zeros = vec![0u8; CHUNK_SIZE];
        let pwrite_zeros = |file: &std::fs::File, mut off: u64, mut len: u64| -> io::Result<()> {
            while len > 0 {
                let n = std::cmp::min(zeros.len() as u64, len) as usize;
                file.write_all_at(&zeros[..n], off)?;
                off += n as u64;
                len -= n as u64;
            }
            Ok(())
        };
        for node_id in node_ids {
            let Some(node) = self.table.get(node_id) else {
                continue;
            };
            let source = self.dax_scratch_source(&node)?;
            let (rec_path, live_write) = {
                let reg = self.dax_scratch.lock().unwrap();
                let r = reg.get(&node_id).ok_or_else(|| io_err(libc::EIO))?;
                (r.path.clone(), r.live_write)
            };
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&rec_path)?;
            let cur_len = file.metadata()?.len();
            let live_mapping = self
                .dax_maps
                .lock()
                .unwrap()
                .values()
                .any(|r| r.node == node_id);
            let mut defer = None;
            match source {
                Some(src) => {
                    let new_len = self.dax_scratch_write_source(&file, &src, &mut buf)?;
                    if new_len < cur_len {
                        if live_mapping {
                            // Shrink under a live mapping: zero the tail,
                            // defer the truncate (§7).
                            pwrite_zeros(&file, new_len, cur_len - new_len)?;
                            defer = Some(new_len);
                        } else {
                            file.set_len(new_len)?;
                        }
                    }
                }
                None => {
                    // Node absent in the resolved tree: zero the scratch;
                    // live mappings keep the zeroed pages until the guest
                    // drops them. With no mapping there is no observer —
                    // truncate right away.
                    if live_mapping {
                        pwrite_zeros(&file, 0, cur_len)?;
                        defer = Some(0);
                    } else {
                        file.set_len(0)?;
                    }
                }
            }
            file.sync_all()?;
            if let Some(rec) = self.dax_scratch.lock().unwrap().get_mut(&node_id) {
                rec.defer_truncate_to = defer;
                rec.dirty = live_write;
                // The scratch was just re-materialized from CAS content:
                // clean relative to the target tree. Only future window
                // writes (bitmap-tracked) or FUSE mutations can dirty it.
                rec.fuse_dirty = false;
            }
        }
        Ok(())
    }

    /// Re-establish DAX mappings after a state restore (Phase 13): the
    /// daemon calls this once both the state blob and the backend-req
    /// channel have arrived (either order). Every record re-runs the full
    /// map pipeline — re-resolve, re-materialize, re-map at the recorded
    /// window offset. Phase 21: a writable record (or any record naming a
    /// scratch-backed node) first re-materializes the node's scratch from
    /// the just-restored tree or the immutable base — content equals the
    /// capture's (save_state force-ingests dirty scratches before
    /// serializing) — then re-maps RW; a re-granted WRITE mapping sets the
    /// conservative dirty bit like a fresh grant (§4). A record that fails
    /// is logged loudly and skipped, never aborts the loop: a missed
    /// re-map would serve the restored guest zeros, and the summary line
    /// (emitted whenever records were processed, N possibly < records) is
    /// what the gate greps. Returns the number re-mapped.
    pub fn restore_dax_mappings(
        &self,
        vu_req: &mut dyn fuse_backend_rs::transport::FsCacheReqHandler,
    ) -> io::Result<usize> {
        let _merge_back = self.dax_merge_back.read().expect("DAX merge-back lock poisoned");
        let pending = std::mem::take(&mut *self.pending_dax_restore.lock().unwrap());
        let mut done = 0usize;
        let mut writable = 0usize;
        for rec in &pending {
            let result = self.restore_one_dax_mapping(rec, vu_req);
            match result {
                Ok(()) => {
                    done += 1;
                    writable += usize::from(rec.writable);
                }
                Err(e) => {
                    warn!(
                        "agentvfs: DAX re-map failed for node {} moffset {:#x}: {} — \
                         the guest re-faults and re-requests the mapping",
                        rec.node, rec.moffset, e
                    );
                }
            }
        }
        if !pending.is_empty() {
            log::info!(
                "agentvfs: re-established {done} DAX mappings ({writable} writable) post-restore"
            );
        }
        Ok(done)
    }

    /// One record of `restore_dax_mappings`.
    fn restore_one_dax_mapping(
        &self,
        rec: &DaxMapRec,
        vu_req: &mut dyn fuse_backend_rs::transport::FsCacheReqHandler,
    ) -> io::Result<()> {
        let node = self
            .table
            .get(rec.node)
            .ok_or_else(|| io_err(libc::ESTALE))?;
        if rec.writable || node.scratch {
            self.dax_scratch_ensure(&node)?;
        }
        let flags = if rec.writable {
            SetupmappingFlags::WRITE.bits()
        } else {
            0
        };
        self.dax_map_node_range(&node, rec.foffset, rec.len, flags, rec.moffset, vu_req)?;
        self.dax_maps.lock().unwrap().insert(rec.moffset, *rec);
        if rec.writable {
            if let Some(r) = self.dax_scratch.lock().unwrap().get_mut(&rec.node) {
                r.dirty = true;
                r.live_write = true;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// FileSystem implementation
// ---------------------------------------------------------------------------

impl Drop for AgentVfs {
    fn drop(&mut self) {
        // Tests (and crashed-daemon restarts) drop without destroy(); the
        // auto-checkpoint thread must not outlive the filesystem.
        self.stop_checkpoint_thread();
        // The deferred flusher holds an Arc<ObjectStore>; leaving it running
        // would retain the store's writer lock after the filesystem drops.
        self.stop_defer_flusher();
        // p120: same rule for the attr-update flusher — it holds the
        // coalescer and the sink, nothing that outliving the mount would
        // corrupt, but a 2 ms poller past the drop is still a leak.
        self.stop_attr_flusher();
    }
}

impl FileSystem for AgentVfs {
    type Inode = u64;
    type Handle = u64;

    fn init(&self, capable: FsOptions) -> io::Result<FsOptions> {
        // Advertised per spec; explicitly NOT: WRITEBACK_CACHE (Phase 4),
        // ZERO_MESSAGE_OPEN/OPENDIR (optimization), EXPORT_SUPPORT (no NFS).
        let mut opts = FsOptions::ASYNC_READ
            | FsOptions::PARALLEL_DIROPS
            | FsOptions::BIG_WRITES
            | FsOptions::ATOMIC_O_TRUNC
            | FsOptions::HANDLE_KILLPRIV
            | FsOptions::CACHE_SYMLINKS;
        if self.dax_enabled {
            opts |= FsOptions::MAP_ALIGNMENT;
            // Per-inode DAX negotiation: INIT_EXT so the kernel parses
            // flags2 (PERFILE_DAX is bit 33), PERFILE_DAX so the guest
            // honors FUSE_ATTR_DAX on lookup/getattr when mounted
            // `-o dax=inode`. Only base-backed regular files carry the
            // mark (see entry_for); overlay files stay on the FUSE path.
            opts |= FsOptions::INIT_EXT | FsOptions::PERFILE_DAX;
        }
        if self.compound_ro_on {
            // p73 B1: the vendor bit lives in flags2 (bit 40), so INIT_EXT
            // rides along. A stock guest kernel ignores unknown flags2
            // bits; the patched one compounds RO small-file opens.
            opts |= FsOptions::INIT_EXT | FsOptions::AGENTVFS_COMPOUND_RO;
        }
        if self.dax_enabled && self.relless_ro_on {
            opts |= FsOptions::INIT_EXT | FsOptions::AGENTVFS_RELLESS;
        }
        self.relless_negotiated.store(
            self.dax_enabled
                && self.relless_ro_on
                && capable.contains(FsOptions::AGENTVFS_RELLESS),
            Ordering::Relaxed,
        );
        if self.notify_on {
            // p118: the notify-channel bit (flags2 bit 41), same shape.
            // The patched guest posts its LISTEN pool on the hiprio queue
            // only when it sees this bit back; a stock guest ignores it.
            opts |= FsOptions::INIT_EXT | FsOptions::AGENTVFS_NOTIFY;
            if self.notify_lazy_on {
                // p126: the lazy-invalidation bit (flags2 bit 42). Only
                // the notify2lazy* guests ever offer it, so the default-ON
                // advertise is inert everywhere else; the guest seeing it
                // back swaps the INVALIDATE_ALL apply from shrink_dcache_sb
                // to the stock fc->epoch bump.
                opts |= FsOptions::AGENTVFS_NOTIFY_LAZY;
            }
        }
        Ok(opts)
    }

    // === AGENTVFS LOCAL CHANGE BEGIN: virtio-fs DAX map_alignment ===
    fn map_alignment(&self) -> io::Result<u16> {
        if self.dax_enabled {
            // 2 MiB alignment: log2(2 * 1024 * 1024) == 21.
            Ok(21)
        } else {
            Ok(0)
        }
    }
    // === AGENTVFS LOCAL CHANGE END ===

    fn destroy(&self) {
        self.stop_checkpoint_thread();
        // 17-F2: stop the flusher, then close the deferred window with one
        // final synchronous pack fsync (clean-unmount durability).
        self.stop_defer_flusher();
        let _ = self.tier2_fsync();
        // p120: the coalescer flusher goes with the mount. The channel's
        // DESTROY drain (daemon side) has already dropped the live flag,
        // so no new offers can land past this point.
        self.stop_attr_flusher();
        let mut handles = self.handles_lock();
        handles.files.clear();
        handles.dirs.clear();
        drop(handles);
        self.table.clear();
    }

    fn lookup(&self, _ctx: &Context, parent: Self::Inode, name: &CStr) -> io::Result<Entry> {
        let _op_t = crate::census::time(crate::census::Op::Lookup);
        let name_b = name.to_bytes();
        // The synthetic rollback pack: served from the side buffer, never
        // through the inode table (the reserved id would ESTALE there).
        // Root-level only — the name resolves nowhere else.
        if parent == crate::inode_table::ROOT_ID && name_b == RB_PACK_NAME {
            let (attr, gen) = match self.rb_pack_stat() {
                Some(v) => v,
                None => {
                    // No pack served: an internal probe, not a genuine miss.
                    crate::census::stage_gauge(crate::census::Stage::LookupEnoentProbe, 0);
                    return Err(io_err(libc::ENOENT));
                }
            };
            return Ok(Entry {
                inode: RB_PACK_INO,
                generation: gen,
                attr,
                attr_flags: 0,
                // Zero timeouts: the next rollback can replace or withdraw
                // the pack; the guest re-resolves per apply anyway.
                attr_timeout: Duration::ZERO,
                entry_timeout: Duration::ZERO,
            });
        }
        // Defensive: the VFS resolves dot entries itself and never sends
        // them; answer cheaply if one ever arrives (".." without parent
        // tracking is unanswerable — root's ".." is root itself).
        if name_b == b"." || name_b == b".." {
            let node = self.table.get(parent).ok_or_else(|| io_err(libc::ESTALE))?;
            if name_b == b".." && node.id != crate::inode_table::ROOT_ID {
                crate::census::stage_gauge(crate::census::Stage::LookupEnoentProbe, 0);
                return Err(io_err(libc::ENOENT));
            }
            self.table.add_lookup(node.id);
            let node = self.table.get(node.id).ok_or_else(|| io_err(libc::ESTALE))?;
            return self.entry_for(&node);
        }
        // Census: the ENOENT exits here (tombstoned parent, absent-still,
        // rare integrity escapes) are the genuine misses a negative-dentry
        // cache would absorb; other errors pass through ungauged.
        let node = match self.resolve_node(parent, name_b, true) {
            Ok(n) => n,
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                crate::census::stage_gauge(crate::census::Stage::LookupEnoentMiss, 0);
                crate::census_detail::lookup_name(parent, name_b, true);
                if p124_debug() {
                    if let Some(pn) = self.table.get(parent) {
                        if pn.path == b"/tmp" || pn.path.starts_with(b"/tmp/") {
                            warn!(
                                "[P124DEBUG] lookup NEGATIVE parent_path={} parent_nodeid={} name={} gen={} err={}",
                                String::from_utf8_lossy(&pn.path),
                                parent,
                                String::from_utf8_lossy(name_b),
                                pn.generation,
                                e
                            );
                        }
                    }
                }
                if self.neg_entry_cache {
                    // A negative dentry carries no inode, so rollback/branch
                    // invalidation (generation bumps) cannot reach it — the
                    // entry_timeout is its coherence mechanism against
                    // daemon-side changes. DARK channel: the configured
                    // timeout, never exceeded (the Gate-5 staleness
                    // envelope; 0 leaves the miss cached for no time at
                    // all). LIVE channel: the lift rides `reply_timeouts`
                    // like every reply — out-of-band changes at the name
                    // now push INVAL_ENTRY (the p118 swap-path batch),
                    // so the push carries the freshness and the lifted
                    // TTL is the floor, same inversion as the positive
                    // entries (p120 §2).
                    let (entry_timeout, _attr_timeout) = self.reply_timeouts();
                    return Ok(Entry {
                        inode: 0,
                        entry_timeout,
                        ..Default::default()
                    });
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        match self.entry_for(&node) {
            Ok(e) => {
                if p124_debug()
                    && (node.path == b"/tmp" || node.path.starts_with(b"/tmp/"))
                {
                    warn!(
                        "[P124DEBUG] lookup OK path={} nodeid={} gen={} ino_reply={} entry_timeout={:?} attr_timeout={:?}",
                        String::from_utf8_lossy(&node.path),
                        node.id,
                        node.generation,
                        e.inode,
                        e.entry_timeout,
                        e.attr_timeout
                    );
                }
                crate::census_detail::lookup_ok(parent, e.inode);
                crate::census_detail::lookup_name(parent, name_b, false);
                Ok(e)
            }
            Err(e) => {
                // The ref is owed only for a successful reply.
                self.table.forget(node.id, 1);
                Err(e)
            }
        }
    }

    fn forget(&self, _ctx: &Context, inode: Self::Inode, count: u64) {
        let _op_t = crate::census::time(crate::census::Op::Forget);
        if inode == RB_PACK_INO {
            return; // synthetic: no table ref, no scratch
        }
        crate::census_detail::forget(inode);
        self.table.forget(inode, count);
        // Phase 21 §10: a drained scratch-backed node drops its scratch.
        self.maybe_drop_scratch(inode);
    }

    fn batch_forget(&self, _ctx: &Context, requests: Vec<(Self::Inode, u64)>) {
        let _op_t = crate::census::time(crate::census::Op::BatchForget);
        for (inode, count) in requests {
            if inode == RB_PACK_INO {
                continue; // synthetic: no table ref, no scratch
            }
            crate::census_detail::forget(inode);
            self.table.forget(inode, count);
            self.maybe_drop_scratch(inode);
        }
    }

    fn getattr(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Option<Self::Handle>,
    ) -> io::Result<(stat64, Duration)> {
        let _op_t = crate::census::time(crate::census::Op::Getattr);
        if inode == RB_PACK_INO {
            let (attr, _gen) = match self.rb_pack_stat() {
                Some(v) => v,
                None => {
                    crate::census::stage_gauge(crate::census::Stage::GetattrEnoentProbe, 0);
                    return Err(io_err(libc::ENOENT));
                }
            };
            // Zero timeout: size follows the current pack (see lookup).
            return Ok((attr, Duration::ZERO));
        }
        let node = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
        let st = self.attr_for(&node, true)?;
        // p75b: the mode rides the repetition line (dir-vs-file storm
        // attribution — §4bi follow-up).
        crate::census_detail::getattr_req(inode, st.st_mode);
        let (_entry_timeout, attr_timeout) = self.reply_timeouts();
        Ok((st, attr_timeout))
    }

    fn setattr(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        attr: stat64,
        handle: Option<Self::Handle>,
        valid: SetattrValid,
    ) -> io::Result<(stat64, Duration)> {
        let _op_t = crate::census::time(crate::census::Op::Setattr);
        if inode == RB_PACK_INO {
            return Err(io_err(libc::EROFS)); // synthetic, read-only
        }
        let node = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
        if valid.contains(SetattrValid::SIZE) && attr.st_size > MAX_FILE_SIZE as i64 {
            return Err(io_err(libc::EFBIG));
        }
        if node.deleted {
            // Only size changes through an open handle are meaningful on a
            // deleted node; the content is discarded at release regardless.
            if valid.contains(SetattrValid::SIZE) {
                if let Some(h) = handle {
                    let fallback = {
                        let handles = self.handles_lock();
                        handles.files.get(&h).map(|f| f.fallback_blob)
                    };
                    let mut stage = self.derive_stage(&node, fallback.flatten())?;
                    self.stage_resize(&mut stage, attr.st_size.max(0) as u64)?;
                    let mut handles = self.handles_lock();
                    if let Some(fh) = handles.files.get_mut(&h) {
                        fh.staged = Some(stage);
                        fh.dirty = true;
                    }
                }
            }
            let st = self.attr_for(&node, true)?;
            let (_entry_timeout, attr_timeout) = self.reply_timeouts();
            return Ok((st, attr_timeout));
        }

        // Copy-up triggers on any setattr against a base node. Re-fetch the
        // node afterwards: copy-up flips its backing and re-keys it in the
        // table, so the local snapshot is stale.
        self.copy_up(&node)?;
        let node = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;

        // SIZE resizes the chunked stage (extend = zero chunks, which dedup
        // to one record; truncate = drop tail chunks + tail RMW) and
        // persists immediately (killpriv on size change is applied by
        // commit_content_hash, which also bumps the generation).
        if valid.contains(SetattrValid::SIZE) {
            let mut stage = {
                let handles = self.handles_lock();
                match handle.and_then(|h| handles.files.get(&h)) {
                    Some(fh) => match &fh.staged {
                        Some(s) => s.clone(),
                        None => self.derive_stage(&node, fh.fallback_blob)?,
                    },
                    None => self.derive_stage(&node, None)?,
                }
            };
            self.stage_resize(&mut stage, attr.st_size.max(0) as u64)?;
            self.persist_stage(&node, &mut stage)?;
            // Mirror the persisted stage back into the handle, clean.
            if let Some(h) = handle {
                let mut handles = self.handles_lock();
                if let Some(fh) = handles.files.get_mut(&h) {
                    fh.staged = Some(stage);
                    fh.dirty = false;
                }
            }
        }

        // Phase 21: a scratch-backed node's truncate mirrors into the
        // scratch (ftruncate in place, §10 — the guest's truncate path
        // invalidates its own dmappings and re-faults); utimens sets the
        // conservative dirty bit (§4).
        if node.scratch {
            if valid.contains(SetattrValid::SIZE) {
                self.dax_scratch_truncate(&node, attr.st_size.max(0) as u64)?;
            } else if valid.intersects(SetattrValid::MTIME | SetattrValid::MTIME_NOW) {
                self.dax_scratch_set_dirty(node.id)?;
            }
        }

        let mut e = self
            .wt
            .try_lookup(&node.path)?
            .ok_or_else(|| io_err(libc::ESTALE))?;
        let mut block = self.read_attrs_opt(&e)?;
        let mut changed = false;
        let mut guest_mtime = false;

        if valid.contains(SetattrValid::MODE) {
            e.mode = (e.mode & libc::S_IFMT) | (attr.st_mode & !libc::S_IFMT);
            changed = true;
        }
        if valid.contains(SetattrValid::UID) {
            e.uid = attr.st_uid;
            changed = true;
        }
        if valid.contains(SetattrValid::GID) {
            e.gid = attr.st_gid;
            changed = true;
        }
        if valid.intersects(SetattrValid::UID | SetattrValid::GID) {
            // HANDLE_KILLPRIV: owner change clears suid/sgid + capability.
            let (mode, _) = killpriv(e.mode, &mut block);
            e.mode = mode;
        }
        if valid.contains(SetattrValid::MTIME) {
            set_attrs_mtime(&mut block, attr.st_mtime, attr.st_mtime_nsec.max(0) as u32);
            changed = true;
            guest_mtime = true;
        }
        if valid.contains(SetattrValid::MTIME_NOW) {
            let (sec, nsec) = now_secs();
            set_attrs_mtime(&mut block, sec, nsec);
            changed = true;
            // The reply carries the value, so the guest caches it: it counts
            // as guest-owned for the commit mtime rule.
            guest_mtime = true;
        }
        if valid.contains(SetattrValid::KILL_SUIDGID) {
            let (mode, _) = killpriv(e.mode, &mut block);
            e.mode = mode;
            changed = true;
        }
        // ATIME / ATIME_NOW: v1 reports atime == mtime; nothing to store.

        if changed {
            if !valid.intersects(SetattrValid::MTIME | SetattrValid::MTIME_NOW) {
                let (sec, nsec) = now_secs();
                set_attrs_mtime(&mut block, sec, nsec);
            }
            e.attrs = self.write_attrs_opt(&block)?;
            self.wt.upsert(&node.path, e);
            if guest_mtime {
                self.table.set_mtime_from_guest(node.id);
            }
            self.table.bump_generation(node.id);
        }
        let st = self.attr_for(&node, true)?;
        let (_entry_timeout, attr_timeout) = self.reply_timeouts();
        Ok((st, attr_timeout))
    }

    fn readlink(&self, _ctx: &Context, inode: Self::Inode) -> io::Result<Vec<u8>> {
        let _op_t = crate::census::time(crate::census::Op::Readlink);
        let node = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
        if node.deleted {
            if let Some(e) = node.deleted_entry {
                if e.kind == EntryKind::Symlink {
                    return self.store.read_blob(&e.hash).map_err(map_cas);
                }
            }
        } else if let Some(e) = self.wt.try_lookup(&node.path)? {
            if e.kind == EntryKind::Symlink {
                return self.store.read_blob(&e.hash).map_err(map_cas);
            }
            return Err(io_err(libc::EINVAL));
        }
        match node.backing {
            Backing::Base(ino) => {
                let i = map_rafs!(self.sb.get_inode(ino, false))?;
                if !i.is_symlink() {
                    return Err(io_err(libc::EINVAL));
                }
                Ok(map_rafs!(i.get_symlink())?.into_vec())
            }
            Backing::Overlay => Err(io_err(libc::ESTALE)),
        }
    }

    fn symlink(
        &self,
        ctx: &Context,
        linkname: &CStr,
        parent: Self::Inode,
        name: &CStr,
    ) -> io::Result<Entry> {
        let _op_t = crate::census::time(crate::census::Op::Symlink);
        let name_b = name.to_bytes();
        check_name(name_b)?;
        if self.resolve_node(parent, name_b, false).is_ok() {
            return Err(io_err(libc::EEXIST));
        }
        let path;
        let (node, entry);
        {
            // Identity critical section: refresh the parent path, re-check
            // occupancy, then mint + publish + allocate atomically.
            let _g = self.identity_lock();
            let pnode = self.table.get(parent).ok_or_else(|| io_err(libc::ESTALE))?;
            if pnode.deleted {
                return Err(io_err(libc::ENOENT));
            }
            path = join_path(&pnode.path, name_b);
            let rafs_path = join_path(&pnode.rafs_path, name_b);
            if self
                .wt
                .try_lookup_raw(&path)?
                .map(|e| e.kind != EntryKind::Deleted)
                .unwrap_or(false)
            {
                return Err(io_err(libc::EEXIST));
            }
            // v2 symlink storage: the target is a blob (ingest convention).
            let hash = self
                .store
                .write_blob(linkname.to_bytes())
                .map_err(map_cas)?;
            // Phase 14-followup: probed for a live collision (same-target
            // symlink at a path whose first mint was renamed away).
            let id = self.collision_free_id(
                crate::attrs::derive_inode_id(&hash, &path),
                &path,
                &|s| crate::attrs::derive_inode_id_salted(&hash, &path, s),
            );
            let mut block = empty_attrs();
            block.inode_id = Some(id);
            let (sec, nsec) = now_secs();
            set_attrs_mtime(&mut block, sec, nsec);
            let attrs = self.write_attrs_opt(&block)?;
            let e = WtEntry {
                kind: EntryKind::Symlink,
                hash,
                mode: libc::S_IFLNK | 0o777,
                uid: ctx.uid,
                gid: ctx.gid,
                attrs,
            };
            self.wt.upsert(&path, e);
            let (n, _) = self.table.get_or_alloc(
                NodeKey::Overlay(id),
                &path,
                &rafs_path,
                Backing::Overlay,
                true,
            )?;
            // p81: patch the parent's cached child list instead of dropping
            // it (the Phase 17 bump) — the next fh0 readdir hits, exact.
            self.table.bump_and_patch(
                pnode.id,
                &[DirCacheDelta::Insert {
                    name: name_b.to_vec(),
                    nodeid: n.id,
                    dtype: dt_from_mode(e.mode),
                }],
            );
            node = n;
            entry = e;
        }
        // p123: the child set changed — restamp the parent before the
        // notify offer (which must carry the moved stamp).
        let _ = self.restamp_dir(parent);
        self.ensure_ancestors(&path)?;
        // p120: the child-LIST mutation changed the parent dir's attrs —
        // offer the fresh attr to the coalescer (one atomic load when
        // dark; same call at every mutator's landed point below).
        self.notify_attr_update(parent);
        self.reply_entry(&node, &entry)
    }

    fn mknod(
        &self,
        ctx: &Context,
        inode: Self::Inode,
        name: &CStr,
        mode: u32,
        rdev: u32,
        umask: u32,
    ) -> io::Result<Entry> {
        let _op_t = crate::census::time(crate::census::Op::Mknod);
        let name_b = name.to_bytes();
        check_name(name_b)?;
        if self.resolve_node(inode, name_b, false).is_ok() {
            return Err(io_err(libc::EEXIST));
        }
        let path;
        let (node, entry);
        {
            // Identity critical section (same shape as symlink).
            let _g = self.identity_lock();
            let pnode = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
            if pnode.deleted {
                return Err(io_err(libc::ENOENT));
            }
            path = join_path(&pnode.path, name_b);
            let rafs_path = join_path(&pnode.rafs_path, name_b);
            if self
                .wt
                .try_lookup_raw(&path)?
                .map(|e| e.kind != EntryKind::Deleted)
                .unwrap_or(false)
            {
                return Err(io_err(libc::EEXIST));
            }
            let mut block = empty_attrs();
            let (kind, hash) = match mode & libc::S_IFMT {
                libc::S_IFREG => (
                    EntryKind::Blob,
                    self.store.write_blob(b"").map_err(map_cas)?,
                ),
                libc::S_IFCHR | libc::S_IFBLK => {
                    block.device = Some((gnu_dev_major(rdev as u64), gnu_dev_minor(rdev as u64)));
                    (EntryKind::Device, ZERO_HASH)
                }
                libc::S_IFIFO => (EntryKind::Fifo, ZERO_HASH),
                libc::S_IFSOCK => (EntryKind::Socket, ZERO_HASH),
                _ => return Err(io_err(libc::EINVAL)),
            };
            let id = match kind {
                EntryKind::Blob => self.collision_free_id(
                    crate::attrs::derive_inode_id(&hash, &path),
                    &path,
                    &|s| crate::attrs::derive_inode_id_salted(&hash, &path, s),
                ),
                // Specials carry ZERO_HASH: the type-tagged derivation keeps
                // a same-path dir/special (or special/special-of-other-type)
                // mint from aliasing one identity key (the proptest-found
                // Phase 14 hole, fixed here). Phase 14-followup: also probed
                // for a same-kind live collision (renamed-away first mint).
                _ => self.collision_free_id(
                    crate::attrs::derive_special_inode_id(mode & libc::S_IFMT, &path),
                    &path,
                    &|s| crate::attrs::derive_special_inode_id_salted(mode & libc::S_IFMT, &path, s),
                ),
            };
            block.inode_id = Some(id);
            let (sec, nsec) = now_secs();
            set_attrs_mtime(&mut block, sec, nsec);
            let attrs = self.write_attrs_opt(&block)?;
            let e = WtEntry {
                kind,
                hash,
                mode: (mode & libc::S_IFMT) | (mode & !umask & 0o7777),
                uid: ctx.uid,
                gid: ctx.gid,
                attrs,
            };
            self.wt.upsert(&path, e);
            let (n, _) = self.table.get_or_alloc(
                NodeKey::Overlay(id),
                &path,
                &rafs_path,
                Backing::Overlay,
                true,
            )?;
            // p81: patch the parent's cached child list instead of dropping
            // it (the Phase 17 bump) — the next fh0 readdir hits, exact.
            self.table.bump_and_patch(
                pnode.id,
                &[DirCacheDelta::Insert {
                    name: name_b.to_vec(),
                    nodeid: n.id,
                    dtype: dt_from_mode(e.mode),
                }],
            );
            node = n;
            entry = e;
        }
        // p123: parent restamp (see symlink's call site note).
        let _ = self.restamp_dir(inode);
        self.ensure_ancestors(&path)?;
        // p120: parent-dir attr refresh after the mknod landed.
        self.notify_attr_update(inode);
        self.reply_entry(&node, &entry)
    }

    fn mkdir(
        &self,
        ctx: &Context,
        parent: Self::Inode,
        name: &CStr,
        mode: u32,
        umask: u32,
    ) -> io::Result<Entry> {
        let _op_t = crate::census::time(crate::census::Op::Mkdir);
        let name_b = name.to_bytes();
        check_name(name_b)?;
        if self.resolve_node(parent, name_b, false).is_ok() {
            return Err(io_err(libc::EEXIST));
        }
        let path;
        let (node, entry);
        {
            // Identity critical section (same shape as symlink/mknod).
            let _g = self.identity_lock();
            let pnode = self.table.get(parent).ok_or_else(|| io_err(libc::ESTALE))?;
            if pnode.deleted {
                return Err(io_err(libc::ENOENT));
            }
            path = join_path(&pnode.path, name_b);
            let rafs_path = join_path(&pnode.rafs_path, name_b);
            if self
                .wt
                .try_lookup_raw(&path)?
                .map(|e| e.kind != EntryKind::Deleted)
                .unwrap_or(false)
            {
                return Err(io_err(libc::EEXIST));
            }
            let mut block = empty_attrs();
            // Opaque-dir rule: mkdir over a base-visible path (a tombstoned
            // base dir, or a path still visible in the image) must not merge
            // the image's children into the new empty dir.
            if self.rafs_has(&rafs_path) {
                set_reserved(&mut block, XATTR_OPAQUE, b"");
            }
            // Phase 14-followup: probed for a live collision — mkdir at a
            // path whose first same-kind mint was renamed away (mkdir /d;
            // rename /d /c; mkdir /d) must not alias the surviving node.
            let id = self.collision_free_id(
                crate::attrs::derive_dir_inode_id(&path),
                &path,
                &|s| crate::attrs::derive_dir_inode_id_salted(&path, s),
            );
            block.inode_id = Some(id);
            let (sec, nsec) = now_secs();
            set_attrs_mtime(&mut block, sec, nsec);
            let attrs = self.write_attrs_opt(&block)?;
            let e = WtEntry {
                kind: EntryKind::Tree,
                hash: ZERO_HASH,
                mode: libc::S_IFDIR | (mode & !umask & 0o7777),
                uid: ctx.uid,
                gid: ctx.gid,
                attrs,
            };
            self.wt.upsert(&path, e);
            let (n, _) = self.table.get_or_alloc(
                NodeKey::Overlay(id),
                &path,
                &rafs_path,
                Backing::Overlay,
                true,
            )?;
            // p81: patch the parent's cached child list instead of dropping
            // it (the Phase 17 bump) — the next fh0 readdir hits, exact.
            self.table.bump_and_patch(
                pnode.id,
                &[DirCacheDelta::Insert {
                    name: name_b.to_vec(),
                    nodeid: n.id,
                    dtype: dt_from_mode(e.mode),
                }],
            );
            node = n;
            entry = e;
        }
        // p123: parent restamp (see symlink's call site note).
        let _ = self.restamp_dir(parent);
        self.ensure_ancestors(&path)?;
        // p120: parent-dir attr refresh after the mkdir landed.
        self.notify_attr_update(parent);
        self.reply_entry(&node, &entry)
    }

    fn unlink(&self, _ctx: &Context, parent: Self::Inode, name: &CStr) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Unlink);
        let name_b = name.to_bytes();
        check_name(name_b)?;
        let node = self.resolve_node(parent, name_b, false)?;
        if self.is_dir_node(&node)? {
            return Err(io_err(libc::EISDIR));
        }
        let path;
        {
            // Identity critical section: refresh the parent path under the
            // lock (a parent rename re-points it), revalidate the resolution
            // (a rename of the child since the probe means the name no
            // longer names this file — the op linearizes after it, ENOENT),
            // then hide + sever atomically w.r.t. all resolves.
            let _g = self.identity_lock();
            let pnode = self.table.get(parent).ok_or_else(|| io_err(libc::ESTALE))?;
            if pnode.deleted {
                return Err(io_err(libc::ENOENT));
            }
            path = join_path(&pnode.path, name_b);
            let rafs_path = join_path(&pnode.rafs_path, name_b);
            let snapshot = match self.recheck_node(&node, &path, &rafs_path)? {
                Recheck::Base => None,
                Recheck::Overlay(e) => Some(e),
                Recheck::Gone => return Err(io_err(libc::ENOENT)),
            };
            self.hide_path(&path, self.rafs_has(&rafs_path))?;
            // p81: patch the parent's cached child list instead of dropping
            // it (the Phase 17 bump) — the next fh0 readdir hits, exact.
            self.table.bump_and_patch(
                pnode.id,
                &[DirCacheDelta::Remove {
                    name: name_b.to_vec(),
                }],
            );
            self.sever_node(&node, snapshot)?;
        }
        // p123: parent restamp (see symlink's call site note) — placed
        // before the ensure_ancestors early-error return so a published
        // whiteout never leaves an unrestamped parent.
        let _ = self.restamp_dir(parent);
        // A whiteout under a base dir must be reachable from the root at
        // commit time, or the unlinked file would reappear on restart.
        self.ensure_ancestors(&path)?;
        // Phase 21 §10: if the sever drained the node immediately (no refs),
        // its scratch goes with it; otherwise the last forget/release does.
        self.maybe_drop_scratch(node.id);
        // p120: parent-dir attr refresh after the unlink landed.
        self.notify_attr_update(parent);
        if p128_matches(name_b) {
            warn!(
                "[P128DEBUG] unlink parent={} name={} -> ok path={}",
                parent,
                String::from_utf8_lossy(name_b),
                String::from_utf8_lossy(&path)
            );
        }
        Ok(())
    }

    fn rmdir(&self, _ctx: &Context, parent: Self::Inode, name: &CStr) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Rmdir);
        let name_b = name.to_bytes();
        check_name(name_b)?;
        let node = self.resolve_node(parent, name_b, false)?;
        if !self.is_dir_node(&node)? {
            return Err(io_err(libc::ENOTDIR));
        }
        // Emptiness is evaluated over the merged view: a dir whose children
        // are all tombstoned is empty; one with unshadowed base children is
        // not.
        if !self.merged_children(&node)?.is_empty() {
            return Err(io_err(libc::ENOTEMPTY));
        }
        let path;
        {
            // Identity critical section (same shape as unlink): refresh the
            // parent path, revalidate the resolution, then hide + sever
            // atomically w.r.t. all resolves.
            let _g = self.identity_lock();
            let pnode = self.table.get(parent).ok_or_else(|| io_err(libc::ESTALE))?;
            if pnode.deleted {
                return Err(io_err(libc::ENOENT));
            }
            path = join_path(&pnode.path, name_b);
            let rafs_path = join_path(&pnode.rafs_path, name_b);
            let snapshot = match self.recheck_node(&node, &path, &rafs_path)? {
                Recheck::Base => None,
                Recheck::Overlay(e) => Some(e),
                Recheck::Gone => return Err(io_err(libc::ENOENT)),
            };
            self.hide_path(&path, self.rafs_has(&rafs_path))?;
            // p81: patch the parent's cached child list instead of dropping
            // it (the Phase 17 bump) — the next fh0 readdir hits, exact.
            self.table.bump_and_patch(
                pnode.id,
                &[DirCacheDelta::Remove {
                    name: name_b.to_vec(),
                }],
            );
            self.sever_node(&node, snapshot)?;
        }
        // p123: parent restamp (see symlink's call site note; before the
        // ensure_ancestors early-error return, same as unlink).
        let _ = self.restamp_dir(parent);
        // Same whiteout chain-completeness rule as unlink.
        self.ensure_ancestors(&path)?;
        // p120: parent-dir attr refresh after the rmdir landed.
        self.notify_attr_update(parent);
        Ok(())
    }

    fn rename(
        &self,
        _ctx: &Context,
        olddir: Self::Inode,
        oldname: &CStr,
        newdir: Self::Inode,
        newname: &CStr,
        flags: u32,
    ) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Rename);
        if flags & libc::RENAME_EXCHANGE != 0 {
            return Err(io_err(libc::ENOSYS));
        }
        let old_b = oldname.to_bytes();
        let new_b = newname.to_bytes();
        check_name(old_b)?;
        check_name(new_b)?;
        let oparent = self.table.get(olddir).ok_or_else(|| io_err(libc::ESTALE))?;
        let nparent = self.table.get(newdir).ok_or_else(|| io_err(libc::ESTALE))?;
        let from = join_path(&oparent.path, old_b);
        let to = join_path(&nparent.path, new_b);
        if from == to {
            return Ok(());
        }
        // A directory cannot be renamed into its own subtree.
        if to.len() > from.len() && to.starts_with(&from) && to.get(from.len()) == Some(&b'/') {
            return Err(io_err(libc::EINVAL));
        }
        let src = self.resolve_node(olddir, old_b, false)?;
        let src_is_dir = self.is_dir_node(&src)?;
        let dst = self.resolve_node(newdir, new_b, false).ok();
        if flags & libc::RENAME_NOREPLACE != 0 && dst.is_some() {
            return Err(io_err(libc::EEXIST));
        }
        if let Some(d) = &dst {
            let d_is_dir = self.is_dir_node(d)?;
            if src_is_dir && !d_is_dir {
                return Err(io_err(libc::ENOTDIR));
            }
            if !src_is_dir && d_is_dir {
                return Err(io_err(libc::EISDIR));
            }
            if d_is_dir && !self.merged_children(d)?.is_empty() {
                return Err(io_err(libc::ENOTEMPTY));
            }
        }

        let src_dtype = if src_is_dir {
            self.rename_dir(olddir, old_b, newdir, new_b, &src, dst.as_ref())?;
            libc::DT_DIR as u32
        } else {
            self.rename_file(olddir, old_b, newdir, new_b, &src, dst.as_ref())?
        };
        // p81: patch BOTH parents' cached child lists instead of dropping
        // them (the Phase 17 bump). The moved child keeps its nodeid —
        // identity keys are rename-invariant (Phase 14), copy-up flips
        // backing in place; only a rename-over's DST is severed, and its
        // entry is replaced in place (the pin moves to the src nodeid).
        // The renamed dir's own listing rides along unchanged (its node and
        // subtree re-point, rename-stable), so it needs no bump.
        let remove = DirCacheDelta::Remove {
            name: old_b.to_vec(),
        };
        let insert = DirCacheDelta::Insert {
            name: new_b.to_vec(),
            nodeid: src.id,
            dtype: src_dtype,
        };
        if oparent.id == nparent.id {
            // One bump: no window where the child lists under neither name.
            self.table.bump_and_patch(oparent.id, &[remove, insert]);
        } else {
            self.table.bump_and_patch(oparent.id, &[remove]);
            self.table.bump_and_patch(nparent.id, &[insert]);
        }
        // p123: the child set changed in EVERY parent involved — restamp
        // both when they differ, once when the move stayed within one dir.
        let _ = self.restamp_dir(olddir);
        if nparent.id != oparent.id {
            let _ = self.restamp_dir(newdir);
        }
        // p120: BOTH parents' attrs changed (the removal side always; the
        // insert side too) — offer each; the coalescer dedups when the
        // rename stayed within one dir.
        self.notify_attr_update(olddir);
        if nparent.id != oparent.id {
            self.notify_attr_update(newdir);
        }
        Ok(())
    }

    fn link(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        newparent: Self::Inode,
        newname: &CStr,
    ) -> io::Result<Entry> {
        let _op_t = crate::census::time(crate::census::Op::Link);
        let name_b = newname.to_bytes();
        check_name(name_b)?;
        let src = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
        if src.deleted {
            return Err(io_err(libc::ENOENT));
        }
        if self.is_dir_node(&src)? {
            return Err(io_err(libc::EPERM));
        }
        if self.resolve_node(newparent, name_b, false).is_ok() {
            return Err(io_err(libc::EEXIST));
        }
        // Copy-up first: link() of a base node materializes it (the image
        // hardlink group is NOT inherited).
        self.copy_up(&src)?;
        let new_path;
        let (entry, node);
        {
            // Identity critical section: refresh both paths, re-check
            // occupancy at the destination (a create landing since the probe
            // wins — EEXIST), then propagate the id and re-key atomically.
            let _g = self.identity_lock();
            let src = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
            if src.deleted {
                return Err(io_err(libc::ENOENT));
            }
            let nparent = self
                .table
                .get(newparent)
                .ok_or_else(|| io_err(libc::ESTALE))?;
            if nparent.deleted {
                return Err(io_err(libc::ENOENT));
            }
            new_path = join_path(&nparent.path, name_b);
            let new_rafs = join_path(&nparent.rafs_path, name_b);
            if self
                .wt
                .try_lookup_raw(&new_path)?
                .map(|e| e.kind != EntryKind::Deleted)
                .unwrap_or(false)
                || self.rafs_has(&new_rafs)
            {
                return Err(io_err(libc::EEXIST));
            }
            let (g, e) = self.link_establish_group(&src, &new_path)?;
            // The reply node is the group node: get-or-allocate by the shared
            // key returns the (re-keyed) source node — hardlink aliasing by
            // nodeid.
            let (n, _) = self.table.get_or_alloc(
                NodeKey::OverlayShared(g),
                &new_path,
                &new_rafs,
                Backing::Overlay,
                true,
            )?;
            // p81: patch the destination parent's cached child list instead
            // of dropping it (the Phase 17 bump). The source parent's did
            // not change — link adds no name.
            self.table.bump_and_patch(
                nparent.id,
                &[DirCacheDelta::Insert {
                    name: name_b.to_vec(),
                    nodeid: n.id,
                    dtype: dt_from_mode(e.mode),
                }],
            );
            entry = e;
            node = n;
        }
        // p123: restamp the DESTINATION parent (see symlink's call site
        // note) — placed before the ensure_ancestors early-error return.
        let _ = self.restamp_dir(newparent);
        self.ensure_ancestors(&new_path)?;
        // p120: parent-dir attr refresh after the link landed (the new
        // member bumps the destination dir's mtime/ctime — and its nlink
        // accounting rides the group).
        self.notify_attr_update(newparent);
        // The new member's attrs are identical to the source member's
        // post-update block (same content, same hash), so this stats the
        // same values entry_for would have.
        self.reply_entry(&node, &entry)
    }

    fn open(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        flags: u32,
        _fuse_flags: u32,
    ) -> io::Result<(Option<Self::Handle>, OpenOptions, Option<u32>)> {
        let _op_t = crate::census::time(crate::census::Op::Open);
        if inode == RB_PACK_INO {
            // The synthetic pack: a reserved handle, no handle-map entry.
            // Read-only — any write access is refused outright (the pack is
            // a host-assembled side buffer).
            if flags as i32 & libc::O_ACCMODE != libc::O_RDONLY {
                return Err(io_err(libc::EROFS));
            }
            if self.rb_pack.lock().expect("rb_pack mutex poisoned").is_none() {
                return Err(io_err(libc::ENOENT));
            }
            return Ok((Some(RB_PACK_HANDLE), OpenOptions::empty(), None));
        }
        let node = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
        if flags as i32 & libc::O_PATH != 0 {
            return Ok((None, OpenOptions::empty(), None));
        }
        if self.is_dir_node(&node)? {
            return Err(io_err(libc::EISDIR));
        }
        // Only regular files have readable/writable content; symlinks and
        // special kinds are pure metadata this phase.
        let kind_err = match self.wt.try_lookup(&node.path)? {
            Some(e) => match e.kind {
                EntryKind::Blob => None,
                EntryKind::Symlink => Some(libc::ELOOP),
                _ => Some(libc::ENXIO),
            },
            None => match node.backing {
                Backing::Base(ino) => {
                    let i = map_rafs!(self.sb.get_inode(ino, false))?;
                    if i.is_reg() {
                        None
                    } else if i.is_symlink() {
                        Some(libc::ELOOP)
                    } else {
                        Some(libc::ENXIO)
                    }
                }
                Backing::Overlay => match node.deleted_entry {
                    Some(e) if e.kind == EntryKind::Blob => None,
                    _ => Some(libc::ENXIO),
                },
            },
        };
        if let Some(errno) = kind_err {
            return Err(io_err(errno));
        }
        let accmode = flags as i32 & libc::O_ACCMODE;
        let writable = accmode != libc::O_RDONLY;
        if self.relless_verdict(&node, flags) {
            crate::census::stage_gauge(crate::census::Stage::OpenRelless, 1);
            crate::census::stage_gauge(crate::census::Stage::OpenNoflush, 1);
            return Ok((
                None,
                OpenOptions::KEEP_CACHE | OpenOptions::NOFLUSH | OpenOptions::AGENTVFS_RELLESS,
                None,
            ));
        }
        let mut staged = None;
        if writable {
            self.copy_up(&node)?;
            if flags as i32 & libc::O_TRUNC != 0 && !node.deleted {
                // ATOMIC_O_TRUNC is advertised: truncate in open (persists,
                // killpriv-clears, and bumps the generation).
                self.write_content(&node, b"")?;
                staged = Some(ChunkedStage::empty());
                // Phase 21 §10: mirror the truncate into the scratch (the
                // copy-up above may have just created it).
                if let Some(fresh) = self.table.get(node.id) {
                    if fresh.scratch {
                        self.dax_scratch_truncate(&fresh, 0)?;
                    }
                }
            }
        }
        let fallback_blob = self
            .wt
            .try_lookup(&node.path)?
            .filter(|e| e.kind == EntryKind::Blob)
            .map(|e| e.hash)
            .or(node
                .deleted_entry
                .filter(|e| e.kind == EntryKind::Blob)
                .map(|e| e.hash));
        // p72 A1 (knob-gated): a RO handle can never dirty, so its
        // close-time FLUSH is a pure round trip — answer NOFLUSH and the
        // guest skips it. RELEASE still arrives (handle lifecycle
        // unchanged). p76 (knob-gated): the no_writeback bundle extends
        // NOFLUSH to writable handles — the kernel honors the flag only
        // without writeback, and the staged-write drain moves from FLUSH
        // to RELEASE (both at close; fsync semantics unchanged).
        let noflush = (!writable && self.noflush_ro) || self.no_writeback;
        let id = {
            let mut handles = self.handles_lock();
            let id = handles.alloc();
            handles.files.insert(
                id,
                FileHandle {
                    node: node.id,
                    writable,
                    append: flags as i32 & libc::O_APPEND != 0,
                    sync: flags_are_sync(flags),
                    staged,
                    dirty: false,
                    noflush,
                    fallback_blob,
                },
            );
            id
        };
        self.table.open_handle(node.id);
        crate::census::stage_gauge(
            if writable {
                crate::census::Stage::OpenRw
            } else {
                crate::census::Stage::OpenRo
            },
            1,
        );
        crate::census_detail::open(id, !writable, matches!(&node.backing, Backing::Base(_)));
        // No KEEP_CACHE: overlay content changes underneath the page cache.
        let opts = if noflush {
            OpenOptions::NOFLUSH
        } else {
            OpenOptions::empty()
        };
        if opts.contains(OpenOptions::NOFLUSH) {
            crate::census::stage_gauge(crate::census::Stage::OpenNoflush, 1);
        }
        Ok((Some(id), opts, None))
    }

    #[allow(clippy::type_complexity)]
    fn create(
        &self,
        ctx: &Context,
        parent: Self::Inode,
        name: &CStr,
        args: CreateIn,
    ) -> io::Result<(Entry, Option<Self::Handle>, OpenOptions, Option<u32>)> {
        let _op_t = crate::census::time(crate::census::Op::Create);
        let name_b = name.to_bytes();
        check_name(name_b)?;
        // Probe/retry loop (Phase 14): occupancy resolution and entry
        // construction happen unlocked; the publish runs inside the identity
        // section after revalidating the verdict (a create/unlink/rename
        // landing between probe and lock forces a re-probe).
        let (node, entry, path, fresh) = loop {
            let existing = self.resolve_node(parent, name_b, false).ok();
            if args.flags as i32 & libc::O_EXCL != 0 && existing.is_some() {
                return Err(io_err(libc::EEXIST));
            }
            if let Some(ex) = &existing {
                if self.is_dir_node(ex)? {
                    return Err(io_err(libc::EISDIR));
                }
            }
            let hash = self.store.write_blob(b"").map_err(map_cas)?;
            // Create over an existing group member must preserve the group
            // (inode id + shared marker) and truncate every member
            // (hardlink semantics).
            let existing_block = match &existing {
                Some(ex) if matches!(ex.backing, Backing::Overlay) => {
                    match self.wt.try_lookup(&ex.path)? {
                        Some(e0) => Some(self.read_attrs_opt(&e0)?),
                        None => None,
                    }
                }
                _ => None,
            };
            let mut block = empty_attrs();
            if let Some(eb) = &existing_block {
                block.inode_id = eb.inode_id;
                if attrs_shared(eb) {
                    set_reserved(&mut block, XATTR_SHARED, b"");
                }
            }
            let (sec, nsec) = now_secs();
            set_attrs_mtime(&mut block, sec, nsec);
            let (node, entry, path, fresh) = {
                let _g = self.identity_lock();
                let pnode = self.table.get(parent).ok_or_else(|| io_err(libc::ESTALE))?;
                if pnode.deleted {
                    return Err(io_err(libc::ENOENT));
                }
                let path = join_path(&pnode.path, name_b);
                let rafs_path = join_path(&pnode.rafs_path, name_b);
                // Revalidate the probe's occupancy verdict.
                let diverged = match &existing {
                    None => !self.absent_still(&pnode, &path, &rafs_path)?,
                    Some(ex) => matches!(self.recheck_node(ex, &path, &rafs_path)?, Recheck::Gone),
                };
                if diverged {
                    continue;
                }
                // p123: the restamp arm — a create over an existing name
                // (overlay occupant truncated in place, or a base name
                // replaced under the same listing) does not change the
                // parent's child set, and POSIX leaves the dir's mtime
                // alone; only a genuinely NEW child restamps.
                let fresh = existing.is_none();
                // A genuinely new file (or a base occupant's replacement —
                // image content is immutable, so the path now names a
                // different file) mints a fresh id; a create over an overlay
                // occupant keeps the occupant's id (O_TRUNC semantics).
                let id = match &existing {
                    Some(ex) if matches!(ex.backing, Backing::Overlay) => block
                        .inode_id
                        .ok_or_else(|| io_err(libc::EIO))?,
                    _ => {
                        // Phase 14-followup: probed for a live collision
                        // (same-content create at a path whose first mint
                        // was renamed away).
                        let id = self.collision_free_id(
                            crate::attrs::derive_inode_id(&hash, &path),
                            &path,
                            &|s| crate::attrs::derive_inode_id_salted(&hash, &path, s),
                        );
                        block.inode_id = Some(id);
                        id
                    }
                };
                let attrs = self.write_attrs_opt(&block)?;
                let entry = WtEntry {
                    kind: EntryKind::Blob,
                    hash,
                    mode: libc::S_IFREG | (args.mode & !args.umask & 0o7777),
                    uid: ctx.uid,
                    gid: ctx.gid,
                    attrs,
                };
                self.wt.upsert(&path, entry);
                if attrs_shared(&block) {
                    if let Some(g) = block.inode_id {
                        update_link_group(&self.wt, &self.store, &path, hash)
                            .map_err(map_cas)?;
                        self.table
                            .bump_generations(&|n| n.key == NodeKey::OverlayShared(g));
                    }
                }
                // Identity transitions: an overlay occupant keeps its
                // identity with a generation bump (content change); a base
                // occupant's identity is retired.
                let node = match &existing {
                    Some(ex) if matches!(ex.backing, Backing::Overlay) => {
                        if !attrs_shared(&block) {
                            self.table.bump_generation(ex.id);
                        }
                        self.table
                            .get_or_alloc(ex.key.clone(), &path, &rafs_path, Backing::Overlay, true)?
                            .0
                    }
                    Some(ex) => {
                        self.sever_node(ex, Some(entry))?;
                        self.table
                            .get_or_alloc(
                                NodeKey::Overlay(id),
                                &path,
                                &rafs_path,
                                Backing::Overlay,
                                true,
                            )?
                            .0
                    }
                    None => {
                        self.table
                            .get_or_alloc(
                                NodeKey::Overlay(id),
                                &path,
                                &rafs_path,
                                Backing::Overlay,
                                true,
                            )?
                            .0
                    }
                };
                // p81: patch the parent's cached child list instead of
                // dropping it (the Phase 17 bump). A create-over REPLACES
                // the same-name entry in place: an overlay occupant keeps
                // its nodeid (net-zero pin), a base occupant's pin moves to
                // the fresh node — the patch covers the retired identity.
                self.table.bump_and_patch(
                    pnode.id,
                    &[DirCacheDelta::Insert {
                        name: name_b.to_vec(),
                        nodeid: node.id,
                        dtype: libc::DT_REG as u32,
                    }],
                );
                (node, entry, path, fresh)
            };
            break (node, entry, path, fresh);
        };
        // p123: parent restamp for a NEW child only (see the arm note inside
        // the loop); placed before the scratch/ensure_ancestors early-error
        // returns so a published child never leaves an unrestamped parent.
        if fresh {
            let _ = self.restamp_dir(parent);
        }
        // Phase 21 §10: create-over truncated a scratch-backed occupant's
        // tree entry (identity preserved) — mirror the truncate into the
        // scratch. A fresh create has no scratch (new node); the flag is
        // the discriminator.
        if node.scratch {
            self.dax_scratch_truncate(&node, 0)?;
        }
        self.ensure_ancestors(&path)?;
        // p120: parent-dir attr refresh after the create landed (before
        // the handle table work — nothing is held here).
        self.notify_attr_update(parent);

        let hid = {
            let mut handles = self.handles_lock();
            let hid = handles.alloc();
            // The handle is opened with its (empty) content staged. The
            // staged blob is already persisted by create itself, so the
            // handle starts CLEAN, not dirty: persisting on release would
            // apply killpriv to a file that was never written (documented
            // deviation from the spec's "staged-dirty" wording; flush stays
            // idempotent).
            handles.files.insert(
                hid,
                FileHandle {
                    node: node.id,
                    writable: true,
                    append: args.flags as i32 & libc::O_APPEND != 0,
                    sync: flags_are_sync(args.flags),
                    staged: Some(ChunkedStage::empty()),
                    dirty: false,
                    noflush: self.no_writeback,
                    fallback_blob: Some(entry.hash),
                },
            );
            hid
        };
        self.table.open_handle(node.id);
        let entry_reply = self.reply_entry(&node, &entry)?;
        // p76: the no_writeback bundle NOFLUSHes creates too (the handle is
        // always writable; the staged drain rides release, as for open).
        let opts = if self.no_writeback {
            crate::census::stage_gauge(crate::census::Stage::OpenNoflush, 1);
            OpenOptions::NOFLUSH
        } else {
            OpenOptions::empty()
        };
        if p128_matches(name_b) {
            warn!(
                "[P128DEBUG] create parent={} name={} -> nodeid={} gen={} fresh={} path={}",
                parent,
                String::from_utf8_lossy(name_b),
                node.id,
                node.generation,
                fresh,
                String::from_utf8_lossy(&path)
            );
        }
        Ok((entry_reply, Some(hid), opts, None))
    }

    /// p73 B1: the compound read-only open (vendor opcode, patched guest
    /// kernel). One round trip replaces an RO small-file
    /// open + read(s) + flush + release chain: the reply carries the whole
    /// file, which the guest writes into its page cache under an fh-0
    /// handle (KEEP_CACHE — the guest ORs the flag in itself). A per-file
    /// decline is an EMPTY reply (content_size 0; the guest requires an
    /// exact fill of its i_size, which is always > 0 on this path, so it
    /// falls back to the stock open). Declined: anything but a live,
    /// non-deleted, regular, non-empty file within the cap — scratch-backed
    /// nodes in particular (the DAX window may hold guest writes the FUSE
    /// path cannot see).
    fn compound_ro(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        max_size: u64,
    ) -> io::Result<(CompoundRoOut, Vec<u8>)> {
        let _op_t = crate::census::time(crate::census::Op::CompoundRo);
        if !self.compound_ro_on {
            return Err(io_err(libc::ENOSYS));
        }
        let decline = || -> io::Result<(CompoundRoOut, Vec<u8>)> {
            crate::census::stage_gauge(crate::census::Stage::CompoundRoDecline, 1);
            Ok((CompoundRoOut::default(), Vec::new()))
        };
        let node = self
            .table
            .get(inode)
            .ok_or_else(|| io_err(libc::ESTALE))?;
        if node.scratch || node.deleted {
            return decline();
        }
        // p123-sig2: a dirty staged writer is a MOVING TARGET — the
        // compound reply lands KEEP_CACHE folios the guest will never
        // re-validate, so filling from a staged view (or from the committed
        // bytes about to be shadowed by a flush) poisons the cache either
        // way. Decline: the guest's stock open then reads through `read`,
        // whose sibling divert serves the staged bytes. ANY dirty staged
        // handle declines — the compound path has no exactly-one question.
        if self.has_dirty_staged_handle(node.id) {
            return decline();
        }
        // p91: a DAX-marked inode must never take the compound path — the
        // guest's compound fill attaches PAGE-CACHE folios, and an inode
        // holding both page-cache folios and DAX exceptional entries trips
        // fs/dax.c's get_next_unlocked_entry WARN_ON_ONCE(!xa_is_value) and
        // the DAX fault errors (the p91 sweep's guest SIGBUS on the
        // compound kernel + dax=inode mount combination; vmlinuz-dax never
        // offered the opcode, so the mix is new with the p91 kernel rewire).
        // Compound serves the unmarked rest; marked files ride the window.
        if self.dax_enabled
            && matches!(node.backing, Backing::Base(_))
            && self.dax_marks_node(&node.rafs_path)
        {
            return decline();
        }
        let attr = self.attr_for(&node, true)?;
        let size = attr.st_size;
        if (attr.st_mode & libc::S_IFMT) != libc::S_IFREG
            || size <= 0
            || size as u64 > COMPOUND_RO_CAP.min(max_size)
        {
            return decline();
        }
        // The same dispatch as `read`'s staged-less tail (whole file,
        // offset 0). No handle exists, so there is no staged view to
        // shadow — and a RO compound never has one to begin with.
        let mut w = VecWriter::default();
        let n = if let Some(e) = self.wt.try_lookup(&node.path)? {
            if e.kind != EntryKind::Blob {
                return decline();
            }
            self.read_overlay(&e.hash, &mut w, size as u32, 0)?
        } else {
            match node.backing {
                Backing::Base(ino) => self.read_base(ino, &mut w, size as u32, 0)?,
                Backing::Overlay => match node.deleted_entry {
                    Some(e) if e.kind == EntryKind::Blob => {
                        self.read_overlay(&e.hash, &mut w, size as u32, 0)?
                    }
                    _ => return decline(),
                },
            }
        };
        let content = w.0;
        // Exact fill or decline: a short read would poison the guest's
        // page cache (it attaches the folios as uptodate).
        if n as u64 != size as u64 || content.len() as u64 != size as u64 {
            return decline();
        }
        let out = CompoundRoOut {
            open: Default::default(), // fh 0, no flags
            content_size: content.len() as u64,
        };
        Ok((out, content))
    }

    #[allow(clippy::too_many_arguments)]
    fn read(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        handle: Self::Handle,
        w: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
        _lock_owner: Option<u64>,
        _flags: u32,
    ) -> io::Result<usize> {
        let _op_t = crate::census::time_sized(crate::census::Op::Read, size as u64);
        if size == 0 {
            return Ok(0);
        }
        if handle == 0 {
            // p73 B1: a compound-RO handle — the guest's page cache was
            // evicted under it; serve straight from the tree/base.
            return self.read_fh0(inode, w, size, offset);
        }
        if handle == RB_PACK_HANDLE {
            // The synthetic pack: slice the CURRENT side buffer directly —
            // no handle-map, stage, or tree involvement. Snapshot the Arc
            // and serve outside the lock.
            let data = self
                .rb_pack
                .lock()
                .expect("rb_pack mutex poisoned")
                .as_ref()
                .map(|p| p.data.clone())
                .ok_or_else(|| io_err(libc::EBADF))?;
            if offset >= data.len() as u64 {
                return Ok(0);
            }
            let end = std::cmp::min(data.len() as u64, offset.saturating_add(size as u64));
            w.write_all(
                data.get(offset as usize..end as usize)
                    .ok_or_else(|| io_err(libc::EINVAL))?,
            )?;
            return Ok((end - offset) as usize);
        }
        crate::census_detail::read(handle, size as u64);
        let (node_id, fallback) = {
            let handles = self.handles_lock();
            let fh = handles.files.get(&handle).ok_or_else(|| io_err(libc::EBADF))?;
            if let Some(stage) = &fh.staged {
                // The staged view shadows the tree: Dirty chunks from their
                // resident buffer, Clean chunks ranged from the store,
                // inherited chunks ranged from the source, holes as zeros
                // (today's resize-to-zero semantics).
                if offset >= stage.len {
                    return Ok(0);
                }
                let end = std::cmp::min(stage.len, offset + size as u64);
                let mut buf = vec![0u8; (end - offset) as usize];
                self.stage_read(stage, offset, &mut buf)?;
                w.write_all(&buf)?;
                return Ok(buf.len());
            }
            // p123-sig2: read-your-writes across fds — under the default
            // no_writeback posture a write(2) lands in the WRITER's
            // per-handle ChunkedStage only, so a fresh handle's read served
            // committed (empty) bytes while GETATTR advertised the staged
            // size (the p80 overlay). Serve from the ONE dirty staged
            // sibling; zero or many → committed (the helper documents the
            // no-arbitration rule). stage_read under handles_lock is the
            // own-handle precedent directly above.
            if let Some(n) =
                self.read_via_dirty_sibling(&handles.files, fh.node, handle, w, size, offset)?
            {
                return Ok(n);
            }
            (fh.node, fh.fallback_blob)
        };
        let node = self
            .table
            .get(node_id)
            .ok_or_else(|| io_err(libc::ESTALE))?;
        // Live WorkingTree blob first (the same shadowing rule as lookup).
        if let Some(e) = self.wt.try_lookup(&node.path)? {
            if e.kind != EntryKind::Blob {
                return Err(io_err(libc::EIO));
            }
            return self.read_overlay(&e.hash, w, size, offset);
        }
        match node.backing {
            Backing::Base(ino) => self.read_base(ino, w, size, offset),
            Backing::Overlay => match fallback {
                Some(h) => self.read_overlay(&h, w, size, offset),
                None => Ok(0),
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        handle: Self::Handle,
        r: &mut dyn ZeroCopyReader,
        size: u32,
        offset: u64,
        _lock_owner: Option<u64>,
        _delayed_write: bool,
        _flags: u32,
        _fuse_flags: u32,
    ) -> io::Result<usize> {
        let _op_t = crate::census::time_sized(crate::census::Op::Write, size as u64);
        let mut handles = self.handles_lock();
        let fh = handles
            .files
            .get_mut(&handle)
            .ok_or_else(|| io_err(libc::EBADF))?;
        if !fh.writable {
            return Err(io_err(libc::EBADF));
        }
        crate::census_detail::write_req(handle, size as u64);
        let node = self
            .table
            .get(fh.node)
            .ok_or_else(|| io_err(libc::ESTALE))?;
        // First write derives the chunked stage from the current content
        // (Clean chunk hashes when the source blob is chunked, inherited
        // chunks otherwise — materialized chunk-by-chunk on first touch,
        // never a whole-file load); later writes patch it. Memory bound:
        // ≤ 2 × CHUNK_SIZE + the FUSE request per dirty handle.
        if fh.staged.is_none() {
            fh.staged = Some(self.derive_stage(&node, fh.fallback_blob)?);
        }
        // O_APPEND emulation: the guest kernel positions every write itself
        // (O_APPEND is resolved client-side to i_size), so the request
        // offset is authoritative EXCEPT when it points past the staged end
        // (guest i_size ahead of the stage — collapse the gap to the end,
        // the historical behavior). The same collapse covers the Phase 39
        // shrink window: for the revalidation envelope after a swap that
        // SHRANK this file, a past-end offset derives from pre-swap guest
        // state (cached i_size, a stale f_pos), never from sparse intent —
        // zero-extending it would write the rewound-log NUL hole (p40).
        // Writes inside the staged length are
        // writeback re-flushes of already-staged content (full-page flush at
        // offset 0) and MUST stay positional: appending them re-adds bytes
        // the file already has (the agentvfs-fc uffd ticker-verify vals=0,0
        // corruption), and after a checkpoint/restore the guest legitimately
        // re-flushes completions that were in the memory image, so the flush
        // has to be idempotent.
        let staged_len = fh.staged.as_ref().ok_or_else(|| io_err(libc::EIO))?.len;
        let rewound = self.shrink_window_rewound(fh.node);
        let start = if (fh.append || rewound.is_some()) && offset > staged_len {
            staged_len
        } else {
            offset
        };
        let end = start
            .checked_add(size as u64)
            .ok_or_else(|| io_err(libc::EFBIG))?;
        if end > MAX_FILE_SIZE {
            return Err(io_err(libc::EFBIG));
        }
        let stage = fh.staged.as_mut().ok_or_else(|| io_err(libc::EIO))?;
        // Phase 39 stale-view flush reconstruction (the writeback half of
        // the shrink window): on this mount the guest flushes dirty pages
        // WHOLE — a post-swap full-file flush arrives as (offset 0, len =
        // the guest's STALE i_size), its payload the rewound prefix, a zero
        // run (the page cache's sparse middle), then the post-swap appends.
        // There is no past-end offset to collapse, and the zero run lands
        // as the rewound-log NUL hole (p40's bash-ticker shape). Within the
        // window, when the payload's first rewound-size bytes match the
        // stage's rewound prefix (the lineage check, capped at 64 KiB), the
        // flush is a stale VIEW, not new content: strip the zero run and
        // land the nonzero suffix contiguously. Idempotent — the guest's
        // view only grows, so each reconstruction re-states every tick; a
        // suffix that is ALL zeros loses nothing (zeros are a hole's free
        // content); the kept-open-fd resurrection class is untouched (its
        // suffix starts nonzero AT the prefix — nothing to strip; the
        // recorded fs-arm residual). The recorded ambiguity price: a
        // DELIBERATE rewrite carrying real zeros past the prefix of a
        // just-shrunk file inside the window gets them stripped (the
        // Gate-5-envelope class — bounded, named, measured).
        let mut done = false;
        if let Some(rewound) = rewound {
            if offset == 0 && size > 0 && end > staged_len && rewound <= staged_len {
                let mut incoming = vec![0u8; size as usize];
                r.read_exact(&mut incoming)?;
                let probe = std::cmp::min(rewound as usize, 65536);
                let mut prefix = vec![0u8; probe];
                self.stage_read(stage, 0, &mut prefix)?;
                if prefix == incoming[..probe] {
                    let suffix_at = incoming[rewound as usize..]
                        .iter()
                        .position(|&b| b != 0)
                        .map(|p| rewound as usize + p);
                    self.stage_resize(stage, rewound)?;
                    if let Some(k) = suffix_at {
                        self.stage_write(
                            stage,
                            &mut &incoming[k..],
                            (incoming.len() - k) as u64,
                            rewound,
                        )?;
                    }
                    done = true;
                    // p122: the drain's leak gauge — a stale VIEW
                    // reconstructed post-swap means guest-dirty bytes
                    // crossed the swap point. 0 under a completed drain
                    // (the spike asserts); nonzero = the drain leaked.
                    crate::census::stage_gauge(
                        crate::census::Stage::SwapStaleViewReconstructed,
                        1,
                    );
                } else {
                    // not the rewound lineage — plain positional semantics
                    self.stage_write(stage, &mut &incoming[..], size as u64, start)?;
                    done = true;
                }
            }
        }
        if !done {
            self.stage_write(stage, r, size as u64, start)?;
        }
        // p96: a scratch-backed node's DAX data plane must stay coherent
        // with the staged content — the guest reads the scratch file through
        // the DAX window WITHOUT asking again. Pre-fix, FUSE writes only
        // touched the stage: an O_TRUNC rewrite left the scratch at 0 bytes
        // (the next read's setupmapping answered EINVAL — the v29 gate's
        // pylint orig-98 failure) and a plain append silently served
        // pre-write bytes through the window. Mirror the just-written span
        // (read back from the stage: the rewound-reconstruction path's
        // resize+suffix shape lands correctly too). Rare class — writes to
        // marked files — so the extra pwrite is never hot.
        if node.scratch {
            self.dax_scratch_mirror_write(&node, fh.staged.as_ref().ok_or_else(|| io_err(libc::EIO))?, start, size as u64)?;
        }
        fh.dirty = true;
        if !fh.sync {
            return Ok(size as usize);
        }
        // O_SYNC/O_DSYNC (Tier 2 on every write): persist the stage and
        // fsync the pack files before replying (same documented
        // last-flush-wins narrowing for concurrent writers on one handle).
        // 17-F2: deferred mode returns after the persist; the flusher
        // covers the pack sync within the armed window.
        let stage = fh.staged.as_mut().ok_or_else(|| io_err(libc::EIO))?;
        self.persist_stage(&node, stage)?;
        self.maybe_tier2_fsync()?;
        fh.dirty = false;
        Ok(size as usize)
    }

    fn flush(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        handle: Self::Handle,
        _lock_owner: u64,
    ) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Flush);
        if handle == RB_PACK_HANDLE {
            return Ok(()); // synthetic: nothing to persist
        }
        if handle == 0 {
            // p73 B1: a compound-RO handle is read-only — never dirty,
            // nothing to persist (the guest patch skips FLUSH itself; this
            // is the defensive tail).
            return Ok(());
        }
        let mut handles = self.handles_lock();
        let fh = handles
            .files
            .get_mut(&handle)
            .ok_or_else(|| io_err(libc::EBADF))?;
        // p72 sizing: NOFLUSH's removable set is the RO share (never dirty).
        crate::census::stage_gauge(
            if fh.writable {
                crate::census::Stage::FlushRw
            } else {
                crate::census::Stage::FlushRo
            },
            1,
        );
        if fh.noflush {
            // p72 A1 / p76 debug: the guest flushed a NOFLUSH'd handle —
            // the flag was ignored somewhere past the daemon (RO under A1;
            // any handle under the p76 no_writeback bundle).
            crate::census::stage_gauge(crate::census::Stage::FlushRoNoflush, 1);
        }
        if fh.dirty {
            let node = self
                .table
                .get(fh.node)
                .ok_or_else(|| io_err(libc::ESTALE))?;
            if let Some(stage) = fh.staged.as_mut() {
                // In place: the chunked stage drains chunk-by-chunk (no
                // whole-stage clone); a clean handle stays a no-op.
                self.persist_stage(&node, stage)?;
            }
            fh.dirty = false;
        }
        Ok(())
    }

    fn fsync(
        &self,
        ctx: &Context,
        inode: Self::Inode,
        _datasync: bool,
        handle: Self::Handle,
    ) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Fsync);
        if handle == 0 {
            // p73 B1: a compound-RO handle has nothing staged and must not
            // drag a pack fsync along — a RO fsync is a no-op.
            return Ok(());
        }
        // Phase 21 §8: a scratch-backed node fsyncs its scratch fd (metadata
        // + data) first — guest writes through the DAX window are durable at
        // this fsync exactly like FUSE-path staged writes.
        if self.dax_enabled {
            if let Some(node) = self.table.get(inode) {
                if node.scratch {
                    let path = self
                        .dax_scratch
                        .lock()
                        .unwrap()
                        .get(&inode)
                        .map(|r| r.path.clone());
                    if let Some(path) = path {
                        std::fs::File::open(&path)?.sync_all()?;
                    }
                }
            }
        }
        // Tier 2 (fsync and fdatasync alike): persist the staged buffer
        // (Tier 1 mechanics), then fsync the pack files. The bytes are
        // durable as pack records; the file joins the tree only at the next
        // Tier 3 checkpoint — fsync orders bytes into the store, only a
        // checkpoint makes the filesystem durable. 17-F2: deferred mode
        // returns after the persist (the flusher covers the pack sync).
        self.flush(ctx, inode, handle, 0)?;
        self.maybe_tier2_fsync()
    }

    // === AGENTVFS LOCAL CHANGE BEGIN: virtio-fs DAX backend mappings ===
    #[allow(clippy::too_many_arguments)]
    fn setupmapping(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Self::Handle,
        foffset: u64,
        len: u64,
        flags: u64,
        moffset: u64,
        vu_req: &mut dyn fuse_backend_rs::transport::FsCacheReqHandler,
    ) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Setupmapping);
        if !self.dax_enabled {
            return Err(io_err(libc::ENOSYS));
        }
        let _merge_back = self.dax_merge_back.read().expect("DAX merge-back lock poisoned");

        let writable = (flags & SetupmappingFlags::WRITE.bits()) != 0;
        let node = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
        // Phase 21: WRITE mappings are accepted exactly when the node has
        // scratch backing (a copied-up marked file). The loud EACCES stays
        // for a WRITE request against a node with no scratch (a base file
        // never opened with write intent — unreachable in the harness;
        // fail-fast). The gate greps for this line.
        if writable && !node.scratch {
            warn!(
                "agentvfs: DAX write mapping declined (EACCES): inode {} foffset {} len {} — \
                 node has no scratch backing (never-copied-up base file under dax=inode)",
                inode, foffset, len
            );
            return Err(io_err(libc::EACCES));
        }

        self.dax_map_node_range(&node, foffset, len, flags, moffset, vu_req)?;
        if len > 0 {
            let _st = crate::census::stage(crate::census::Stage::DaxReg);
            // Record for the device-state blob — the window is not part of
            // the RAM image, so a restored daemon must re-establish every
            // live mapping before the guest resumes.
            self.dax_maps.lock().unwrap().insert(
                moffset,
                DaxMapRec {
                    node: inode,
                    foffset,
                    len,
                    moffset,
                    writable,
                },
            );
            // p124 T3: a hit in the removed-ranges memo is a reclaim-churn
            // re-map (the guest dropped the window, the fault came back).
            if self.dax_churn.lock().unwrap().remove(&(inode, foffset)) {
                self.dax_churn_remaps.fetch_add(1, Ordering::Relaxed);
                crate::census::stage_gauge(crate::census::Stage::DaxRemap, 0);
            }
            if writable {
                // §4: dirty from the moment a WRITE mapping is granted.
                let mut reg = self.dax_scratch.lock().unwrap();
                if let Some(rec) = reg.get_mut(&inode) {
                    rec.dirty = true;
                    rec.live_write = true;
                }
            }
        }
        Ok(())
    }

    fn removemapping(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        requests: Vec<RemovemappingOne>,
        vu_req: &mut dyn fuse_backend_rs::transport::FsCacheReqHandler,
    ) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Removemapping);
        if !self.dax_enabled {
            return Err(io_err(libc::ENOSYS));
        }
        let _merge_back = self.dax_merge_back.read().expect("DAX merge-back lock poisoned");
        // p98 hazard injection (debug only — see ENV_DEBUG_RM_HOLD_FILE):
        // hold this reply so an FC pause can land mid-flight, reproducing
        // the consumed-not-replied restore loss deterministically.
        if let Some(f) = &self.debug_rm_hold_file {
            if f.exists() {
                let _ = std::fs::remove_file(f);
                warn!(
                    "agentvfs: RM-HOLD engaged, holding removemapping reply {}ms (p98 injection)",
                    self.debug_rm_hold_ms
                );
                std::thread::sleep(std::time::Duration::from_millis(self.debug_rm_hold_ms));
                warn!("agentvfs: RM-HOLD released");
            }
        }
        let result = vu_req.unmap(requests.clone());
        // The guest has dropped these dmappings regardless of forwarding
        // success — keep the registry mirroring the guest's table (a stale
        // record would re-map a reused window offset at restore).
        let mut affected: Vec<u64> = Vec::new();
        let mut churned: Vec<(u64, u64)> = Vec::new();
        {
            let mut maps = self.dax_maps.lock().unwrap();
            for r in &requests {
                let doomed: Vec<u64> = maps
                    .range(r.moffset..r.moffset.saturating_add(r.len))
                    .map(|(k, _)| *k)
                    .collect();
                for k in doomed {
                    if let Some(rec) = maps.remove(&k) {
                        affected.push(rec.node);
                        churned.push((rec.node, rec.foffset));
                    }
                }
            }
        }
        // p124 T3: remember the removed (file, range-start) pairs so the
        // next setupmapping of one counts a reclaim-churn re-map — the
        // guest-side LRU patch's sizing input. Gauge input, not state: the
        // 64k clear-on-full bound only under-counts a storm.
        if !churned.is_empty() {
            let mut churn = self.dax_churn.lock().unwrap();
            if churn.len() >= 65_536 {
                churn.clear();
            }
            for key in churned {
                churn.insert(key);
            }
        }
        // Phase 21 bookkeeping per affected node: recompute live_write, and
        // when the node's LAST mapping drops, apply the rollback-deferred
        // truncate (§7) — the scratch is cut to the tree-authoritative
        // length now that no live mapping can SIGBUS on the tail.
        for node_id in affected {
            let (any_left, any_writable) = {
                let maps = self.dax_maps.lock().unwrap();
                (
                    maps.values().any(|r| r.node == node_id),
                    maps.values().any(|r| r.node == node_id && r.writable),
                )
            };
            if any_writable {
                continue;
            }
            let mut reg = self.dax_scratch.lock().unwrap();
            let Some(rec) = reg.get_mut(&node_id) else {
                continue;
            };
            rec.live_write = false;
            if !any_left {
                if let Some(len) = rec.defer_truncate_to.take() {
                    if let Err(e) = std::fs::OpenOptions::new()
                        .write(true)
                        .open(&rec.path)
                        .and_then(|f| f.set_len(len))
                    {
                        warn!(
                            "agentvfs: deferred scratch truncate failed for {:?}: {}",
                            rec.path, e
                        );
                    }
                }
            }
        }
        result
    }

    /// The per-inode DAX mark for GETATTR/SETATTR replies. Must agree with
    /// `entry_for` on every attr-bearing reply: the guest kernel's
    /// fuse_dax_dontcache flips the dentry when an attr reply lacks the
    /// flag on an S_DAX inode, and the resulting eviction can fire inside a
    /// request-completion worker — deadlocking the fuse_dax removemapping
    /// path (guest-side, structural).
    fn attr_reply_flags(&self, _ctx: &Context, inode: Self::Inode) -> u32 {
        if !self.dax_enabled {
            return 0;
        }
        let Some(node) = self.table.get(inode) else {
            return 0;
        };
        // Phase 21 §1: the mark never lapses for a scratch-backed node —
        // the reply bit must stay stable per inode across the copy-up flip.
        if node.scratch {
            let reg = if node.deleted {
                node.deleted_entry
                    .map(|e| e.kind == EntryKind::Blob)
                    .unwrap_or(false)
            } else {
                match self.wt.try_lookup(&node.path) {
                    Ok(Some(e)) => e.kind == EntryKind::Blob,
                    // Rolled back to a base-only root: the base fallback —
                    // the same rule attr_for serves.
                    Ok(None) => self
                        .rafs_ino_at(&node.rafs_path)
                        .ok()
                        .and_then(|ino| self.sb.get_inode(ino, false).ok())
                        .map(|i| i.is_reg())
                        .unwrap_or(false),
                    Err(_) => false,
                }
            };
            return if reg { FUSE_ATTR_DAX } else { 0 };
        }
        if !matches!(node.backing, Backing::Base(_)) {
            return 0;
        }
        if !self.dax_marks_node(&node.rafs_path) {
            return 0;
        }
        // Same mark contract as entry_for (p92): the chunk layout must be
        // window-mappable, else the file stays unmarked (a marked-but-
        // unmappable file reads back ENOSYS in the guest).
        if self.dax_layout_mappable(&node.rafs_path) {
            FUSE_ATTR_DAX
        } else {
            0
        }
    }
    // === AGENTVFS LOCAL CHANGE END ===

    #[allow(clippy::too_many_arguments)]
    fn release(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _flags: u32,
        handle: Self::Handle,
        _flush: bool,
        _flock_release: bool,
        _lock_owner: Option<u64>,
    ) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Release);
        if handle == RB_PACK_HANDLE {
            return Ok(()); // synthetic: no handle-map entry, no node ref
        }
        crate::census_detail::release(handle, inode);
        let taken = {
            let mut handles = self.handles_lock();
            handles.files.remove(&handle)
        };
        if let Some(mut fh) = taken {
            if fh.dirty {
                if let Some(stage) = fh.staged.as_mut() {
                    let node = self
                        .table
                        .get(fh.node)
                        .ok_or_else(|| io_err(libc::ESTALE))?;
                    self.persist_stage(&node, stage)?;
                }
            }
            self.table.close_handle(fh.node);
            // Phase 21 §10: the last close may drain a deleted
            // scratch-backed node — drop its scratch.
            self.maybe_drop_scratch(fh.node);
        }
        Ok(())
    }

    fn statfs(&self, _ctx: &Context, _inode: Self::Inode) -> io::Result<statvfs64> {
        let _op_t = crate::census::time(crate::census::Op::Statfs);
        // statvfs of the store root (pack layout); faked only where statvfs
        // is meaningless (namemax 255).
        let mut out: statvfs64 = unsafe { std::mem::zeroed() };
        out.f_namemax = 255;
        let c_path = CString::new(self.store_root.as_os_str().as_bytes())
            .map_err(|_| io_err(libc::EINVAL))?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        out.f_bsize = st.f_bsize;
        out.f_frsize = st.f_frsize;
        out.f_blocks = st.f_blocks;
        out.f_bfree = st.f_bfree;
        out.f_bavail = st.f_bavail;
        out.f_files = st.f_files;
        out.f_ffree = st.f_ffree;
        Ok(out)
    }

    fn setxattr(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        name: &CStr,
        value: &[u8],
        flags: u32,
    ) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Setxattr);
        let name_b = name.to_bytes();
        // Phase 16 census step-marker channel (armed mode only): the guest
        // driver pokes begin/end step markers as this xattr on the root —
        // logged in-band, replied success, never enters the tree.
        if inode == crate::inode_table::ROOT_ID && crate::census::marker(name_b, value) {
            return Ok(());
        }
        if is_reserved_xattr(name_b) {
            return Err(io_err(libc::EPERM));
        }
        let node = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
        if node.deleted {
            return Err(io_err(libc::ESTALE));
        }
        // Base xattrs are read-only until copy-up; an xattr write triggers it.
        self.copy_up(&node)?;
        let mut e = self
            .wt
            .try_lookup(&node.path)?
            .ok_or_else(|| io_err(libc::ESTALE))?;
        let mut block = self.read_attrs_opt(&e)?;
        let exists = block.xattrs.iter().any(|(n, _)| n.as_slice() == name_b);
        match flags as i32 {
            libc::XATTR_CREATE if exists => return Err(io_err(libc::EEXIST)),
            libc::XATTR_REPLACE if !exists => return Err(io_err(libc::ENODATA)),
            _ => {}
        }
        if let Some(slot) = block.xattrs.iter_mut().find(|(n, _)| n.as_slice() == name_b) {
            slot.1 = value.to_vec();
        } else {
            block.xattrs.push((name_b.to_vec(), value.to_vec()));
        }
        e.attrs = self.write_attrs_opt(&block)?;
        self.wt.upsert(&node.path, e);
        self.table.bump_generation(node.id);
        Ok(())
    }

    fn getxattr(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        name: &CStr,
        size: u32,
    ) -> io::Result<GetxattrReply> {
        let _op_t = crate::census::time(crate::census::Op::Getxattr);
        let name_b = name.to_bytes();
        if is_reserved_xattr(name_b) {
            return Err(io_err(libc::ENODATA));
        }
        let node = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
        let value: Option<Vec<u8>> = if !node.deleted {
            if let Some(e) = self.wt.try_lookup(&node.path)? {
                // A synthesized virtual ancestor dir serves xattrs from the
                // base (the same fall-through as getattr).
                if let Some(ino) = self.virtual_rafs_ino(&node, &e)? {
                    let i = map_rafs!(self.sb.get_inode(ino, false))?;
                    map_rafs!(i.get_xattr(std::ffi::OsStr::from_bytes(name_b)))?
                } else {
                    let block = self.read_attrs_opt(&e)?;
                    block
                        .xattrs
                        .into_iter()
                        .find(|(n, _)| n.as_slice() == name_b)
                        .map(|(_, v)| v)
                }
            } else {
                self.base_xattr(&node, name_b)?
            }
        } else if let Some(e) = node.deleted_entry {
            let block = self.read_attrs_opt(&e)?;
            block
                .xattrs
                .into_iter()
                .find(|(n, _)| n.as_slice() == name_b)
                .map(|(_, v)| v)
        } else {
            self.base_xattr(&node, name_b)?
        };
        match value {
            None => Err(io_err(libc::ENODATA)),
            Some(v) => match size {
                0 => Ok(GetxattrReply::Count(v.len() as u32)),
                x if (x as usize) < v.len() => Err(io_err(libc::ERANGE)),
                _ => Ok(GetxattrReply::Value(v)),
            },
        }
    }

    fn listxattr(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        size: u32,
    ) -> io::Result<ListxattrReply> {
        let _op_t = crate::census::time(crate::census::Op::Listxattr);
        let node = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
        let names: Vec<Vec<u8>> = if !node.deleted {
            if let Some(e) = self.wt.try_lookup(&node.path)? {
                // Virtual ancestor dir: base xattr names (getattr parity).
                if let Some(ino) = self.virtual_rafs_ino(&node, &e)? {
                    let i = map_rafs!(self.sb.get_inode(ino, false))?;
                    map_rafs!(i.get_xattrs())?
                        .into_iter()
                        .filter(|n| !is_reserved_xattr(n))
                        .collect()
                } else {
                    let block = self.read_attrs_opt(&e)?;
                    block
                        .xattrs
                        .into_iter()
                        .map(|(n, _)| n)
                        .filter(|n| !is_reserved_xattr(n))
                        .collect()
                }
            } else {
                self.base_xattr_names(&node)?
            }
        } else if let Some(e) = node.deleted_entry {
            let block = self.read_attrs_opt(&e)?;
            block
                .xattrs
                .into_iter()
                .map(|(n, _)| n)
                .filter(|n| !is_reserved_xattr(n))
                .collect()
        } else {
            self.base_xattr_names(&node)?
        };
        let mut count = 0usize;
        let mut buf = Vec::new();
        for name in &names {
            count += name.len() + 1;
            if size != 0 {
                buf.extend_from_slice(name);
                buf.push(0);
            }
        }
        match size {
            0 => Ok(ListxattrReply::Count(count as u32)),
            x if (x as usize) < count => Err(io_err(libc::ERANGE)),
            _ => Ok(ListxattrReply::Names(buf)),
        }
    }

    fn removexattr(&self, _ctx: &Context, inode: Self::Inode, name: &CStr) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Removexattr);
        let name_b = name.to_bytes();
        if is_reserved_xattr(name_b) {
            return Err(io_err(libc::ENODATA));
        }
        let node = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
        if node.deleted {
            return Err(io_err(libc::ESTALE));
        }
        self.copy_up(&node)?;
        let mut e = self
            .wt
            .try_lookup(&node.path)?
            .ok_or_else(|| io_err(libc::ESTALE))?;
        let mut block = self.read_attrs_opt(&e)?;
        let before = block.xattrs.len();
        block.xattrs.retain(|(n, _)| n.as_slice() != name_b);
        if block.xattrs.len() == before {
            return Err(io_err(libc::ENODATA));
        }
        e.attrs = self.write_attrs_opt(&block)?;
        self.wt.upsert(&node.path, e);
        self.table.bump_generation(node.id);
        Ok(())
    }

    fn opendir(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _flags: u32,
    ) -> io::Result<(Option<Self::Handle>, OpenOptions)> {
        let _op_t = crate::census::time(crate::census::Op::Opendir);
        let node = self.table.get(inode).ok_or_else(|| io_err(libc::ESTALE))?;
        if !self.is_dir_node(&node)? {
            return Err(io_err(libc::ENOTDIR));
        }
        // Merge-at-opendir: the child list is built once into the handle;
        // cookies are indices into this snapshot. A snapshot that outlives a
        // mutation serves stale directory contents — standard FUSE directory
        // semantics, bounded by revalidation on the next opendir.
        // Phase 17: optional per-dir snapshot cache (AGENTVFS_OPENDIR_CACHE=1).
        // Hit = the node's cached (dir_version, tree epoch) pair still
        // matches; miss builds via dir_snapshot and conditionally installs
        // (cache_dir_snapshot re-checks the version under the table lock —
        // a raced mutation discards the build, fail-closed). The cache holds
        // no pins: live nodes are never evicted (evict_if_drained), so a
        // cached nodeid always resolves; the per-handle pins below are
        // unchanged. Staleness is the sanctioned class above, extended
        // across opendirs but bounded by the version check at every reuse —
        // a mutation between opendirs always bumps (the funnel rule).
        let entries: Vec<DirSnapEntry> = match self.opendir_cache_entries(&node) {
            Some(cached) => {
                crate::census::stage_gauge(crate::census::Stage::OpendirCacheHit, 0);
                self.dir_cache_hits.fetch_add(1, Ordering::Relaxed);
                cached
            }
            None => {
                crate::census::stage_gauge(crate::census::Stage::OpendirCacheMiss, 0);
                let built = self.dir_snapshot(&node)?;
                if self.opendir_cache {
                    self.table.cache_dir_snapshot(
                        node.id,
                        node.dir_version,
                        self.tree_epoch.load(Ordering::Relaxed),
                        std::sync::Arc::new(built.clone()),
                    );
                }
                built
            }
        };
        // Pin every snapshot nodeid for the handle's lifetime. The snapshot
        // is consulted across arbitrarily many paginated readdir/readdirplus
        // calls, and readdirplus's buffer-full path forgets the transient
        // lookup ref it took on the unconsumed entry — for a snapshot-only
        // node (no kernel refs) that forget drains nlookup to 0 and evicts
        // it, and the resumed call silently skips the dead nodeid: one entry
        // lost per page boundary. The pins are open-handle refs, not lookup
        // refs, so the kernel's forget accounting is untouched; releasedir
        // drops them. Duplicate nodeids (hardlinks in one dir) pin once per
        // entry and unpin once per entry — balanced.
        {
            let _st = crate::census::stage(crate::census::Stage::OpendirPin);
            self.table.open_handles(entries.iter().map(|e| &e.nodeid));
        }
        let id = {
            let mut handles = self.handles_lock();
            let id = handles.alloc();
            handles.dirs.insert(id, DirHandle { node: node.id, entries });
            id
        };
        self.table.open_handle(node.id);
        Ok((Some(id), OpenOptions::empty()))
    }

    fn readdir(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        handle: Self::Handle,
        _size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry) -> io::Result<usize>,
    ) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Readdir);
        if handle == 0 {
            // p72 A2 (no_opendir negotiated): serve from the per-node
            // snapshot cache — same offset-as-index cookie semantics as the
            // handle path.
            let entries = self.dir_entries_fh0(inode)?;
            for (idx, e) in entries.iter().enumerate().skip(offset as usize) {
                let r = add_entry(DirEntry {
                    ino: e.nodeid,
                    offset: (idx + 1) as u64,
                    type_: e.type_,
                    name: &e.name,
                })?;
                if r == 0 {
                    break;
                }
            }
            return Ok(());
        }
        let handles = self.handles_lock();
        let dh = handles.dirs.get(&handle).ok_or_else(|| io_err(libc::EBADF))?;
        for (idx, e) in dh.entries.iter().enumerate().skip(offset as usize) {
            let r = add_entry(DirEntry {
                ino: e.nodeid,
                offset: (idx + 1) as u64,
                type_: e.type_,
                name: &e.name,
            })?;
            if r == 0 {
                break;
            }
        }
        Ok(())
    }

    fn readdirplus(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        handle: Self::Handle,
        _size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry, Entry) -> io::Result<usize>,
    ) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Readdirplus);
        let entries: Vec<(u64, u64, Vec<u8>, u32)> = if handle == 0 {
            // p72 A2 (no_opendir): same source as fh0 readdir.
            self.dir_entries_fh0(inode)?
                .iter()
                .enumerate()
                .skip(offset as usize)
                .map(|(i, e)| ((i + 1) as u64, e.nodeid, e.name.clone(), e.type_))
                .collect()
        } else {
            let handles = self.handles_lock();
            let dh = handles.dirs.get(&handle).ok_or_else(|| io_err(libc::EBADF))?;
            dh.entries
                .iter()
                .enumerate()
                .skip(offset as usize)
                .map(|(i, e)| ((i + 1) as u64, e.nodeid, e.name.clone(), e.type_))
                .collect()
        };
        for (cookie, nodeid, name, type_) in entries {
            // By-nodeid fast path (Phase 7.5): the opendir snapshot already
            // allocated this child's node — take the plus-entry ref on it
            // directly instead of re-resolving the name (a full
            // resolve_node per child measured ~7 us native / ~19 us
            // in-guest and was Gate 7's remaining C1 cost; the guest kernel
            // serves getdents via READDIRPLUS, never plain READDIR). One
            // ref per returned plus entry — the kernel owes a forget per
            // plus entry, unchanged. Staleness contract unchanged: the
            // snapshot is stale by design (bounded by revalidation on the
            // next opendir); children deleted since are skipped via the
            // node flag, and a renamed child reports its attr under the
            // old name — same class of staleness the design already
            // sanctions.
            let Some(node) = self.table.get(nodeid) else {
                continue;
            };
            if node.deleted {
                continue;
            }
            self.table.add_lookup(node.id);
            let entry = match self.entry_for(&node) {
                Ok(e) => e,
                Err(_) => {
                    self.table.forget(node.id, 1);
                    continue;
                }
            };
            let r = add_entry(
                DirEntry {
                    ino: node.id,
                    offset: cookie,
                    type_,
                    name: &name,
                },
                entry,
            )?;
            if r == 0 {
                // Not consumed by the kernel: drop the ref we just took.
                self.table.forget(node.id, 1);
                break;
            }
        }
        Ok(())
    }

    fn fsyncdir(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _datasync: bool,
        _handle: Self::Handle,
    ) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Fsyncdir);
        // WorkingTree mutations are immediate, so directory metadata is
        // already persisted; Tier 2 makes the bytes durable (attrs blocks,
        // blobs) by fsyncing the pack files. 17-F2: deferred mode returns
        // immediately (the flusher covers the pack sync).
        self.maybe_tier2_fsync()
    }

    fn releasedir(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _flags: u32,
        handle: Self::Handle,
    ) -> io::Result<()> {
        let _op_t = crate::census::time(crate::census::Op::Releasedir);
        let taken = {
            let mut handles = self.handles_lock();
            handles.dirs.remove(&handle)
        };
        if let Some(dh) = taken {
            // Drop the snapshot pins taken at opendir (one per entry), then
            // the handle's own ref on the dir node.
            self.table.close_handles(dh.entries.iter().map(|e| &e.nodeid));
            self.table.close_handle(dh.node);
        }
        Ok(())
    }
}


impl fuse_backend_rs::api::BackendFileSystem for AgentVfs {
    /// Root entry for the `Vfs` mount, plus the largest nodeid this backend
    /// can hand out. The root node is pinned in the inode table with its
    /// initial `nlookup = 1`, which is exactly the mount-time reference, so
    /// no ref is taken here (mirrors how the kernel never forgets the root
    /// before unmount). `VFS_MAX_INO` matches PassthroughFs/OverlayFs: the
    /// table's monotonic u64 counter is bounded by the fuse-backend-rs VFS
    /// limit, never by the RAFS image's ino space.
    fn mount(&self) -> io::Result<(Entry, u64)> {
        let node = self
            .table
            .get(crate::inode_table::ROOT_ID)
            .ok_or_else(|| io_err(libc::ESTALE))?;
        Ok((self.entry_for(&node)?, fuse_backend_rs::api::VFS_MAX_INO))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---------------------------------------------------------------------------
// Phase 14 tests: v3 store migration
// ---------------------------------------------------------------------------

#[cfg(test)]
mod phase14_migration_tests {
    use super::*;

    /// Minting + group marking + marker file + idempotent re-run, over a
    /// tree carrying every pre-v3 shape: attrs-less v1 entries and a legacy
    /// hand-crafted tag-3 link-group block.
    #[test]
    fn migrate_mints_ids_and_marks_groups() {
        let d = tempfile::tempdir().unwrap();
        let store = Arc::new(ObjectStore::new_pack(d.path()));
        store.init_layout().unwrap();
        let wt = WorkingTree::new();
        let h = store.write_blob(b"content").unwrap();
        // /a: v1-style entry, no attrs block at all.
        wt.upsert(
            b"/a",
            WtEntry {
                kind: EntryKind::Blob,
                hash: h,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
        // /b + /c: legacy tag-3 link group (hand-crafted body; the v3
        // encoder never emits tag 3, so build it by hand).
        let gid = crate::hash::object_hash(b"linkgroup", b"g");
        let mut body = b"AVAT".to_vec();
        body.extend_from_slice(&1u32.to_le_bytes());
        body.push(3);
        body.extend_from_slice(&32u32.to_le_bytes());
        body.extend_from_slice(&gid.0);
        let legacy_attrs = store.write_attrs(&body).unwrap();
        for p in [b"/b", b"/c"] {
            wt.upsert(
                p,
                WtEntry {
                    kind: EntryKind::Blob,
                    hash: h,
                    mode: 0o100644,
                    uid: 0,
                    gid: 0,
                    attrs: Some(legacy_attrs),
                },
            );
        }

        migrate_store_v3(&store, &wt, d.path()).unwrap();

        // /a minted the deterministic id (content + creation path).
        let ea = wt.lookup(b"/a").unwrap();
        let id_a = read_inode_id(&store, &ea).unwrap().expect("id minted");
        assert_eq!(id_a, crate::attrs::derive_inode_id(&h, b"/a"));
        let block_a = read_attrs_block(&store, &ea.attrs.unwrap()).unwrap();
        assert!(!attrs_shared(&block_a), "plain file must stay unmarked");
        // /b,/c keep the legacy gid (decode aliases tag 3 into inode_id) and
        // gain the shared marker.
        for p in [b"/b", b"/c"] {
            let e = wt.lookup(p).unwrap();
            let block = read_attrs_block(&store, &e.attrs.unwrap()).unwrap();
            assert_eq!(block.inode_id, Some(gid));
            assert!(attrs_shared(&block));
        }
        // Marker file written; a re-run is a no-op (no block rewrites).
        assert!(d.path().join("format").exists());
        let attrs_a = wt.lookup(b"/a").unwrap().attrs;
        migrate_store_v3(&store, &wt, d.path()).unwrap();
        assert_eq!(wt.lookup(b"/a").unwrap().attrs, attrs_a);
    }
}

#[cfg(test)]
mod p131_state_tests {
    use super::*;

    #[test]
    fn v4_state_blob_decodes_without_a_commit_target() {
        let legacy = StateBlobV4 {
            version: 4,
            branch: "main".into(),
            root: Hash([7; 32]),
            mount_time: 9,
            table: TableState {
                next: 0,
                allocated: 0,
                nodes: Vec::new(),
            },
            handles: HandlesState {
                next: 0,
                files: BTreeMap::new(),
                dirs: BTreeMap::new(),
            },
            dax_mappings: Vec::new(),
        };
        let payload = bincode::serialize(&legacy).unwrap();
        let decoded = decode_state_blob(&payload).unwrap();
        assert_eq!(decoded.version, 4);
        assert_eq!(decoded.branch, "main");
        assert_eq!(decoded.root, Hash([7; 32]));
        assert_eq!(decoded.mount_time, 9);
        assert_eq!(decoded.commit, None);
    }
}
