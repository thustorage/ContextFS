//! Host directory workspace: a RAFS-free, explicit materialization of a
//! [`Workspace`] branch into a plain directory. The directory is the editing
//! surface (normal shell tools, no FUSE mount); `harvest` merges its full
//! state into the workspace's `WorkingTree` overlay, `commit` publishes that
//! overlay, and `materialize`/`checkout`/`refresh`/`discard` write tree state
//! back into the directory.
//!
//! State lives in `<root>/.agentvfs/workspace.json` ([`WorkspaceMeta`]): the
//! format version, the branch, the head the directory was last materialized
//! from, and the last head committed through this handle. `harvest` skips
//! that directory. Strict `attach` refuses (WouldBlock) when the recorded
//! materialization head no longer matches the branch head. `attach_stale`
//! attaches without touching the directory so the client can explicitly
//! choose `refresh`/`discard`; no attach path silently discards local edits.
//!
//! Contracts worth stating plainly:
//! - `harvest` merges into the existing tree overlay (`upsert`/`remove`
//!   only). It never calls the ingest walks, `fold_into_base`, or
//!   `begin_source_walk`, so `base_root` — and with it the commit CAS —
//!   survives untouched. `harvest_prepare` holds the repository control lock
//!   only for the snapshot; `harvest_scan` releases registry/control while
//!   reading files, and `harvest_apply` reacquires control to revalidate the
//!   base/delta fingerprint, host stat, and staged objects before applying.
//!   No `Workspace` method is called (they would re-take that lock) — tree and
//!   store are driven directly.
//! - `materialize` first refuses a stale working tree (the tree's
//!   `base_root` must be the current branch head's tree; otherwise the run
//!   would record a head the directory does not mirror), then validates the
//!   full entry set — vpath safety, special files, never-materialized
//!   entries, object readability, file entries as ancestors, and current
//!   on-disk symlinks on every target chain — BEFORE deleting or creating
//!   any host entry. Malicious/structural input therefore leaves nothing
//!   behind; ordinary IO failures during the write pass may still leave
//!   partial state (materialize is not transactional).
//! - `status` is read-only over the store and the tree; it does not read
//!   directory contents, so directory-side changes are invisible to it until
//!   `harvest` (or `harvest_status`, which harvests first and says so).
//!   Nothing here pretends a directory scan is zero-write.
//! - mtime rides the reserved `agentvfs.mtime` attrs record (sec i64 LE ||
//!   nsec u32 LE, the vfs.rs overlay convention): harvest stamps it from
//!   lstat, materialize restores it with `utimensat(AT_SYMLINK_NOFOLLOW)`,
//!   directories last (children writes bump them). The reserved name is
//!   never set as an on-disk xattr — user-visible `agentvfs.*` names stay
//!   hidden, and mode/uid/gid are re-applied with libc.
//! - Metadata that cannot be preserved is a loud failure, not a silent
//!   skip: `lchown` that fails with EPERM only passes when the file already
//!   carries exactly the target ownership (a verified no-op); an xattr set
//!   failure only passes when the on-disk value already equals the entry's.
//! - Socket nodes preserve their kind and metadata but no listener; other
//!   special files (device/fifo) fail loudly in both directions.
//! - Content/xattr cache: the metadata also carries a per-path stat
//!   fingerprint ([`HostFingerprint`]) recorded at the last successful
//!   harvest apply. A harvest reuses the recorded tree entry — skipping the
//!   file read, symlink read, and xattr reads, while the O(N) lstat walk and
//!   the apply revalidation stay — only when the current lstat equals the
//!   fingerprint on EVERY field and the tree entry is still exactly the one
//!   recorded with it (kind, mode, uid, gid, hash, attrs). This is a latency
//!   cache over ordinary POSIX inode accounting, not an integrity check:
//!   under normal kernel semantics any write (even one restoring size and
//!   the old mtime), chmod/chown, xattr change, or link-count change moves
//!   ctime or another recorded field and takes the full read path, but
//!   modifications that bypass that accounting — raw-device edits, a
//!   malicious kernel — are not detected, and timestamp granularity is the
//!   filesystem's. Any mismatch, missing fingerprint, or missing entry falls
//!   back to the full [`build_scanned_entry`] path. `materialize` clears the
//!   fingerprints (the write pass rewrites file contents); harvest apply
//!   re-records them only after the whole apply succeeded.
//! - Hardlink identity: files sharing an on-disk inode inside one harvest
//!   clone the first sighting's entry (one minted inode id, the
//!   `agentvfs.shared` marker on multi-member groups), so a group never
//!   silently splits into independent files; materialize re-links entries
//!   sharing an inode id.
//! - vpath→host conversion rejects `..`, relative paths, NUL bytes, and the
//!   reserved `.agentvfs` component.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{CString, OsString};
use std::io;
use std::io::Write as _;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::attrs::{
    attrs_shared, derive_dir_inode_id, derive_inode_id, encode_attrs_block, read_attrs_block,
    read_inode_id, write_attrs_block, AttrsBlock, XATTR_SHARED,
};
use crate::hash::{object_hash, Hash, ZERO_HASH};
use crate::host_watch::DirtyWatch;
use crate::inspection::RepositoryStatus;
use crate::object_store::ObjectStore;
use crate::repository::{map_cas, CommitProvenance, CommitPublication, Repository};
use crate::resource::{dirty_usage, ResourceLimits};
use crate::tree_delta::DeltaOp;
use crate::vfs::set_attrs_mtime;
use crate::working_tree::{Entry, EntryKind, WorkingTree};
use crate::workspace::{Deployment, Workspace};

/// On-disk metadata format version ([`WorkspaceMeta::format`]).
pub const WORKSPACE_FORMAT: u32 = 1;

/// The root-level directory carrying the metadata file; skipped by harvest
/// and materialize, rejected as a vpath component.
pub const META_DIR: &str = ".agentvfs";

/// Reserved attrs record carrying the overlay mtime (vfs.rs convention):
/// sec i64 LE || nsec u32 LE. Harvested from lstat, restored via utimensat;
/// never written to disk as an actual xattr.
pub const XATTR_MTIME: &[u8] = b"agentvfs.mtime";

const META_FILE: &str = "workspace.json";
/// The per-path half of the metadata ([`WorkspaceCache`]), beside the
/// heads file so a commit never rewrites it.
const CACHE_FILE: &str = "workspace.cache.json";
const RESERVED_COMPONENT: &[u8] = b".agentvfs";
const RESERVED_XATTR_PREFIX: &[u8] = b"agentvfs.";
const XATTR_RETRY_LIMIT: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InodeOrigin {
    pub dev: u64,
    pub ino: u64,
    pub inode_id: Hash,
}

/// `.agentvfs/workspace.json`. `materialized_head` is the branch head the
/// directory contents mirror (the attach invariant); `committed_head` is the
/// last head this handle committed, adopted, or checked out (informational).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceMeta {
    pub format: u32,
    pub branch: String,
    pub materialized_head: Option<Hash>,
    pub committed_head: Option<Hash>,
    #[serde(default)]
    pub inode_origins: Vec<InodeOrigin>,
    /// Per-path stat fingerprints recorded at the last successful harvest
    /// apply ([`HostFingerprint`]); `serde(default)` keeps metadata written
    /// before the cache existed readable.
    #[serde(default)]
    pub fingerprints: Vec<HostFingerprint>,
}

/// The durable half of [`WorkspaceMeta`], written to `workspace.json`: the
/// format, the branch, and the two heads. A commit moves only these, so the
/// per-path arrays never ride along on a heads-only write.
#[derive(Serialize)]
struct WorkspaceHeads<'a> {
    format: u32,
    branch: &'a str,
    materialized_head: Option<Hash>,
    committed_head: Option<Hash>,
}

/// The per-path half, written to `workspace.cache.json`: the inode origins
/// and the stat fingerprints. Both are latency caches over the host
/// directory and the tree — any miss falls back to the full read — so they
/// are kept out of the file a commit rewrites.
#[derive(Serialize)]
struct WorkspaceCacheRef<'a> {
    inode_origins: &'a [InodeOrigin],
    fingerprints: &'a [HostFingerprint],
}

#[derive(Deserialize)]
struct WorkspaceCache {
    #[serde(default)]
    inode_origins: Vec<InodeOrigin>,
    #[serde(default)]
    fingerprints: Vec<HostFingerprint>,
}

/// Stat-shape identity of one host path, persisted in
/// `.agentvfs/workspace.json` so a harvest may reuse the tree entry recorded
/// at the last successful apply instead of re-reading the file bytes,
/// symlink target, and xattrs. The `path` is raw vpath bytes (non-UTF-8
/// safe); the stat fields must ALL match the current `lstat` for reuse.
///
/// Wire form (hand-rolled because a field-name object form measured
/// ~920 bytes per entry — the 2048-file workspace metadata is rewritten on
/// every apply and commit): a 14-element JSON array
/// `[path_hex, dev, ino, mode, uid, gid, nlink, size, mtime_sec, mtime_nsec,
/// ctime_sec, ctime_nsec, hash_hex, attrs_hex_or_null]`. `path`/`hash`/
/// `attrs` are lowercase hex. Metadata written before this cache existed
/// simply lacks the field (`WorkspaceMeta`'s `serde(default)`), and code
/// that predates the field ignores it (serde drops unknown fields), so both
/// directions stay readable.
///
/// Trust boundary, stated precisely: this is a latency cache over ordinary
/// POSIX inode accounting, NOT an integrity check. Under normal kernel
/// semantics every content write — including one that restores both size and
/// the old mtime — plus chmod, chown, xattr set/remove, and hardlink
/// create/remove updates ctime (or another recorded field), so any such
/// change misses the cache and takes the full read-and-hash path. It does
/// NOT detect modifications that bypass that accounting: raw-device edits, a
/// hostile/malicious kernel, or (on filesystems with coarse timestamps) a
/// change landing in the same timestamp tick as the recorded fingerprint;
/// ctime comparisons also assume a roughly monotonic clock between the
/// recording apply and the harvest. `hash`/`attrs` pin the tree entry the
/// stat was recorded against, so an out-of-band overlay edit at the same
/// path also misses and the full scan (directory wins) runs, exactly as it
/// would have without the cache. Any mismatch, missing fingerprint, or
/// missing tree entry takes the complete [`build_scanned_entry`] path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostFingerprint {
    pub path: Vec<u8>,
    pub dev: u64,
    pub ino: u64,
    /// Full lstat type+permission bits (`st_mode & 0o177777`).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u64,
    /// Content length in bytes; 0 for directories.
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub ctime_sec: i64,
    pub ctime_nsec: u32,
    /// The reused entry's `hash` at record time (blob/symlink content hash,
    /// or the dir's carried subtree hash — ZERO_HASH while it rides a delta).
    pub hash: Hash,
    /// The reused entry's `attrs` hash at record time.
    pub attrs: Option<Hash>,
}

/// Per-process sequence for metadata tmp names (see [`meta_tmp_path`]).
static META_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The tmp path one metadata half is written through:
/// `.{name}.tmp.{pid}.{seq}`, unique per call. The old fixed `{name}.tmp`
/// let two handles on one root truncate each other's in-flight body — the
/// loser's `File::create` emptied the winner's file and the winner then
/// renamed a body with the loser's bytes at its own offset, which is a torn
/// JSON file, not a stale one.
fn meta_tmp_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!(
        ".{name}.tmp.{}.{}",
        std::process::id(),
        META_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

#[cfg(test)]
mod meta_tmp_tests {
    use super::*;

    #[test]
    fn meta_tmp_paths_are_unique_within_a_process() {
        let dir = Path::new("/ws/.agentvfs");
        let a = meta_tmp_path(dir, META_FILE);
        let b = meta_tmp_path(dir, META_FILE);
        assert_ne!(a, b);
        let name = a.file_name().expect("tmp file name").to_string_lossy();
        assert!(name.starts_with(&format!(".{META_FILE}.tmp.{}.", std::process::id())));
        assert_ne!(meta_tmp_path(dir, CACHE_FILE), meta_tmp_path(dir, META_FILE));
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let nibble = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = nibble(pair[0])?;
        let lo = nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

impl serde::Serialize for HostFingerprint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeTuple;
        let mut tuple = serializer.serialize_tuple(14)?;
        tuple.serialize_element(&hex_encode(&self.path))?;
        tuple.serialize_element(&self.dev)?;
        tuple.serialize_element(&self.ino)?;
        tuple.serialize_element(&self.mode)?;
        tuple.serialize_element(&self.uid)?;
        tuple.serialize_element(&self.gid)?;
        tuple.serialize_element(&self.nlink)?;
        tuple.serialize_element(&self.size)?;
        tuple.serialize_element(&self.mtime_sec)?;
        tuple.serialize_element(&self.mtime_nsec)?;
        tuple.serialize_element(&self.ctime_sec)?;
        tuple.serialize_element(&self.ctime_nsec)?;
        tuple.serialize_element(&hex_encode(&self.hash.0))?;
        tuple.serialize_element(&self.attrs.map(|h| hex_encode(&h.0)))?;
        tuple.end()
    }
}

impl<'de> serde::Deserialize<'de> for HostFingerprint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        const FIELDS: usize = 14;
        const SHAPE: &str = "a 14-element host fingerprint array \
             [path_hex, dev, ino, mode, uid, gid, nlink, size, mtime_sec, \
             mtime_nsec, ctime_sec, ctime_nsec, hash_hex, attrs_hex_or_null]";
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = HostFingerprint;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(SHAPE)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let missing = |index: usize| {
                    serde::de::Error::custom(format!(
                        "expected {SHAPE}; element {index} is missing"
                    ))
                };
                let path_hex: String = seq
                    .next_element()?
                    .ok_or_else(|| missing(0))?;
                let dev: u64 = seq
                    .next_element()?
                    .ok_or_else(|| missing(1))?;
                let ino: u64 = seq
                    .next_element()?
                    .ok_or_else(|| missing(2))?;
                let mode: u32 = seq
                    .next_element()?
                    .ok_or_else(|| missing(3))?;
                let uid: u32 = seq
                    .next_element()?
                    .ok_or_else(|| missing(4))?;
                let gid: u32 = seq
                    .next_element()?
                    .ok_or_else(|| missing(5))?;
                let nlink: u64 = seq
                    .next_element()?
                    .ok_or_else(|| missing(6))?;
                let size: u64 = seq
                    .next_element()?
                    .ok_or_else(|| missing(7))?;
                let mtime_sec: i64 = seq
                    .next_element()?
                    .ok_or_else(|| missing(8))?;
                let mtime_nsec: u32 = seq
                    .next_element()?
                    .ok_or_else(|| missing(9))?;
                let ctime_sec: i64 = seq
                    .next_element()?
                    .ok_or_else(|| missing(10))?;
                let ctime_nsec: u32 = seq
                    .next_element()?
                    .ok_or_else(|| missing(11))?;
                let hash_hex: String = seq
                    .next_element()?
                    .ok_or_else(|| missing(12))?;
                let attrs_hex: Option<String> = seq
                    .next_element()?
                    .ok_or_else(|| missing(13))?;
                let path = hex_decode(&path_hex)
                    .ok_or_else(|| serde::de::Error::custom("fingerprint path is not hex"))?;
                let hash = hex_decode(&hash_hex)
                    .ok_or_else(|| serde::de::Error::custom("fingerprint hash is not hex"))?
                    .try_into()
                    .map_err(|_| {
                        serde::de::Error::custom("fingerprint hash is not 32 bytes of hex")
                    })?;
                let attrs = attrs_hex
                    .map(|s| {
                        hex_decode(&s)
                            .ok_or_else(|| {
                                serde::de::Error::custom("fingerprint attrs is not hex")
                            })?
                            .try_into()
                            .map(Hash)
                            .map_err(|_| {
                                serde::de::Error::custom(
                                    "fingerprint attrs is not 32 bytes of hex",
                                )
                            })
                    })
                    .transpose()?;
                Ok(HostFingerprint {
                    path,
                    dev,
                    ino,
                    mode,
                    uid,
                    gid,
                    nlink,
                    size,
                    mtime_sec,
                    mtime_nsec,
                    ctime_sec,
                    ctime_nsec,
                    hash: Hash(hash),
                    attrs,
                })
            }
        }
        deserializer.deserialize_tuple(FIELDS, Visitor)
    }
}

/// What a `harvest` changed: entry upserts (new or changed content or
/// metadata, mtime included) and tree-path removals for entries the
/// directory no longer has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HarvestReport {
    pub upserted: usize,
    pub removed: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScanStat {
    dev: u64,
    ino: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u64,
    size: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    ctime_sec: i64,
    ctime_nsec: u32,
    /// The tree entry identity this stat was paired with at scan time: a
    /// cache-hit path's reused entry, or the freshly built candidate. Carried
    /// through to the fingerprint written back at apply.
    hash: Hash,
    attrs: Option<Hash>,
}

impl ScanStat {
    /// The apply-time revalidation re-reads every field a cache-hit reuse
    /// decision relied on: the comparison below covers exactly the
    /// [`HostFingerprint`] stat set (dir sizes are 0 — the kernel-internal
    /// value is not comparable across paths/filesystems).
    fn from_metadata(md: &std::fs::Metadata) -> Self {
        ScanStat {
            dev: md.dev(),
            ino: md.ino(),
            mode: md.mode() & 0o177777,
            uid: md.uid(),
            gid: md.gid(),
            nlink: md.nlink(),
            size: if md.is_dir() { 0 } else { md.len() },
            mtime_sec: md.mtime(),
            mtime_nsec: md.mtime_nsec() as u32,
            ctime_sec: md.ctime(),
            ctime_nsec: md.ctime_nsec() as u32,
            hash: ZERO_HASH,
            attrs: None,
        }
    }

    fn matches_fingerprint(&self, fp: &HostFingerprint) -> bool {
        self.dev == fp.dev
            && self.ino == fp.ino
            && self.mode == fp.mode
            && self.uid == fp.uid
            && self.gid == fp.gid
            && self.nlink == fp.nlink
            && self.size == fp.size
            && self.mtime_sec == fp.mtime_sec
            && self.mtime_nsec == fp.mtime_nsec
            && self.ctime_sec == fp.ctime_sec
            && self.ctime_nsec == fp.ctime_nsec
    }

    /// Whether the tree entry may be reused verbatim under this stat: the
    /// stat equals the recorded fingerprint AND the entry is still exactly
    /// the one recorded with it (kind checked by the caller; stat-identity
    /// fields, content hash, and attrs hash all equal). Any overlay-side
    /// divergence — an out-of-band write, an attrs rewrite, a commit-time
    /// dir-hash change on a delta entry — fails here and the full read path
    /// runs, so reuse never overrides what a full scan would have upserted.
    fn entry_matches_fingerprint(&self, entry: &Entry, fp: &HostFingerprint) -> bool {
        self.matches_fingerprint(fp)
            && entry.mode == self.mode
            && entry.uid == self.uid
            && entry.gid == self.gid
            && entry.hash == fp.hash
            && entry.attrs == fp.attrs
    }

    fn fingerprint(&self, path: Vec<u8>) -> HostFingerprint {
        HostFingerprint {
            path,
            dev: self.dev,
            ino: self.ino,
            mode: self.mode,
            uid: self.uid,
            gid: self.gid,
            nlink: self.nlink,
            size: self.size,
            mtime_sec: self.mtime_sec,
            mtime_nsec: self.mtime_nsec,
            ctime_sec: self.ctime_sec,
            ctime_nsec: self.ctime_nsec,
            hash: self.hash,
            attrs: self.attrs,
        }
    }
}

#[derive(Default)]
struct OriginFingerprints {
    by_path: HashMap<Vec<u8>, HostFingerprint>,
    by_inode: HashMap<(u64, u64), Vec<Vec<u8>>>,
}

impl OriginFingerprints {
    fn new(by_path: HashMap<Vec<u8>, HostFingerprint>) -> Self {
        let mut by_inode: HashMap<(u64, u64), Vec<Vec<u8>>> = HashMap::new();
        for fingerprint in by_path.values() {
            by_inode
                .entry((fingerprint.dev, fingerprint.ino))
                .or_default()
                .push(fingerprint.path.clone());
        }
        Self { by_path, by_inode }
    }
}

pub struct HarvestSnapshot {
    root: PathBuf,
    store: Arc<ObjectStore>,
    snapshot: Option<crate::working_tree::MerkleSnapshot>,
    delta: BTreeMap<Vec<u8>, Entry>,
    entries: BTreeMap<Vec<u8>, Entry>,
    inode_origins: HashMap<(u64, u64), Hash>,
    origin_fingerprints: OriginFingerprints,
    /// Persisted per-path fingerprints from the last successful apply
    /// (empty for metadata written before the cache existed).
    fingerprints: HashMap<Vec<u8>, HostFingerprint>,
    /// The inotify dirty set when this scan is incremental: only these
    /// paths (and the subtrees of directories that appeared) are lstat'd;
    /// every other path is synthesized from its recorded fingerprint.
    /// `None` is a full walk.
    dirty: Option<BTreeSet<Vec<u8>>>,
    /// The watcher's generation when the scan started (0 without one).
    watch_generation: u64,
    /// The watcher, so the walk can put each directory's watch in place
    /// before it lists it.
    watch: Option<Arc<DirtyWatch>>,
}

pub struct DirScan {
    snapshot: HarvestSnapshot,
    stats: BTreeMap<Vec<u8>, ScanStat>,
    upserts: Vec<(Vec<u8>, Entry)>,
    removes: Vec<Vec<u8>>,
    report: HarvestReport,
    inode_origins: HashMap<(u64, u64), Hash>,
    /// Every scanned path matched its recorded fingerprint, so the recorded
    /// fingerprints still describe the directory exactly.
    all_cached: bool,
    /// The paths this scan actually lstat'd (`None` for a full walk: every
    /// path in `stats`).
    scanned_paths: Option<BTreeSet<Vec<u8>>>,
    /// The watcher's generation when the scan started.
    watch_generation: u64,
}

/// Read-only workspace state. `tree.dirty` covers the tree overlay only;
/// directory-side changes need `harvest` first (module docs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostStatus {
    pub branch: String,
    pub head: Option<Hash>,
    pub materialized_head: Option<Hash>,
    pub committed_head: Option<Hash>,
    /// `head != materialized_head`: attach would fail with WouldBlock until
    /// refresh/discard.
    pub stale: bool,
    pub tree: RepositoryStatus,
}

pub struct HostWorkspace {
    ws: Workspace,
    root: PathBuf,
    meta: WorkspaceMeta,
    stale: bool,
    /// The per-path cache (inode origins + stat fingerprints) differs from
    /// what `.agentvfs/workspace.cache.json` holds and must be rewritten by
    /// the next [`Self::store_meta`]. An unchanged harvest clears it, so the
    /// multi-megabyte body is neither rebuilt nor re-serialized.
    cache_dirty: bool,
    /// inotify-backed dirty set (opt-in: `AGENTVFS_HARVEST_WATCH=1`, or
    /// [`Self::enable_watch`]). `None` keeps the full-walk path.
    watch: Option<Arc<DirtyWatch>>,
    /// Harvests since the last full walk — the periodic full verification.
    harvests_since_full: std::sync::atomic::AtomicU32,
}

impl HostWorkspace {
    /// Create a host workspace at `root` for `branch`. The directory must be
    /// empty (created on demand), or already carry valid metadata for the
    /// same branch — the latter behaves exactly like [`Self::attach`]. When
    /// the branch is unborn, `from` seeds it (the ref is published only if
    /// the branch stays unborn); when the branch has a head, `from` must
    /// equal it and the head's content is materialized into the directory.
    /// Exactly one `Workspace` is constructed — and so registered once.
    pub fn create(
        repo: Arc<Repository>,
        branch: &str,
        root: &Path,
        from: Option<Hash>,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(root)?;
        if !root.is_dir() {
            return Err(invalid(format!(
                "host workspace root {} is not a directory",
                root.display()
            )));
        }
        match read_meta_opt(root)? {
            Some(meta) => {
                if meta.branch != branch {
                    return Err(invalid(format!(
                        "host workspace {} carries metadata for branch '{}', not '{branch}'",
                        root.display(),
                        meta.branch
                    )));
                }
                attach_validated(repo, root, meta, false)
            }
            None => {
                if !dir_is_empty(root)? {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "host workspace root {} is not empty and carries no valid {META_DIR} metadata",
                            root.display()
                        ),
                    ));
                }
                let existing = repo.store().read_ref(branch).map_err(map_cas)?;
                let ws = match existing {
                    Some(head) => {
                        if from.is_some_and(|f| f != head) {
                            return Err(invalid(format!(
                                "branch '{branch}' head {head} does not match requested base {}",
                                from.unwrap_or(ZERO_HASH)
                            )));
                        }
                        repo.workspace_attach(branch, Deployment::Host)?
                    }
                    None => repo.workspace_create(branch, from, Deployment::Host)?,
                };
                let seeded = ws.head()?;
                let mut hw = Self {
                    ws,
                    root: root.to_path_buf(),
                    meta: WorkspaceMeta {
                        format: WORKSPACE_FORMAT,
                        branch: branch.to_string(),
                        materialized_head: seeded,
                        committed_head: seeded,
                        inode_origins: Vec::new(),
                        fingerprints: Vec::new(),
                    },
                    stale: false,
                    cache_dirty: true,
                    watch: watch_enabled(root),
                    harvests_since_full: std::sync::atomic::AtomicU32::new(0),
                };
                if seeded.is_some() {
                    hw.materialize()?;
                }
                hw.store_meta()?;
                Ok(hw)
            }
        }
    }

    /// Attach to a directory carrying valid metadata. The metadata branch
    /// must resolve in the store (an unborn branch with no recorded heads is
    /// fine), and the recorded materialization head must equal the current
    /// branch head — otherwise the directory's modifications could only be
    /// honored by discarding them, so this fails with WouldBlock until
    /// [`Self::refresh`] or [`Self::discard`].
    pub fn attach(repo: Arc<Repository>, root: &Path) -> io::Result<Self> {
        let meta = read_meta_opt(root)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "host workspace {} carries no {META_DIR}/{META_FILE}",
                    root.display()
                ),
            )
        })?;
        attach_validated(repo, root, meta, false)
    }

    /// Attach a stale directory without changing it, solely so the client can
    /// explicitly refresh/discard or inspect it. Harvest and commit remain
    /// blocked until refresh because the directory is based on an older head.
    pub fn attach_stale(repo: Arc<Repository>, root: &Path) -> io::Result<Self> {
        let meta = read_meta_opt(root)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "host workspace {} carries no {META_DIR}/{META_FILE}",
                    root.display()
                ),
            )
        })?;
        attach_validated(repo, root, meta, true)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn branch(&self) -> &str {
        self.ws.branch()
    }

    /// The recorded metadata (mirrors the on-disk file).
    pub fn metadata(&self) -> &WorkspaceMeta {
        &self.meta
    }

    /// The underlying branch workspace (tree, store, commit/merge verbs).
    pub fn workspace(&self) -> &Workspace {
        &self.ws
    }

    fn head(&self) -> io::Result<Option<Hash>> {
        self.ws.head()
    }

    /// Sync the directory to the tree's merged (base+delta) view: upsert
    /// every live tree entry, remove every directory entry the tree does not
    /// name. Refuses a stale working tree (the tree's `base_root` must be
    /// the current branch head's tree — a stale tree would record a head the
    /// directory does not mirror), then runs the full semantic pre-check
    /// before touching the host (module docs). Records the current branch
    /// head as the materialization head; the directory mirrors the merged
    /// view, including uncommitted delta.
    pub fn materialize(&mut self) -> io::Result<()> {
        let _gate = self.ws.repository().lock_shared();
        let _workspace = self.ws.tree().control();
        self.ensure_current_control_held()?;
        let head = self.head()?;
        let mut entries: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
        self.ws.tree().try_for_each(&mut |path, entry| {
            entries.insert(path.to_vec(), *entry);
        })?;
        let mut memo = AttrsMemo::new();
        precheck_materialize(self.ws.store(), &self.root, &entries, &mut memo)?;
        let fingerprints: HashMap<&[u8], &HostFingerprint> = self
            .meta
            .fingerprints
            .iter()
            .map(|fingerprint| (fingerprint.path.as_slice(), fingerprint))
            .collect();
        let written = materialize_tree(
            &self.root,
            self.ws.store(),
            &entries,
            &mut memo,
            &fingerprints,
        )?;
        // One lstat per materialized path, taken after every write and every
        // metadata application: the post-write state feeds both the inode
        // origins and the fingerprints, so the next harvest reuses the tree
        // entries instead of re-reading and re-hashing every file.
        let mut origins = Vec::new();
        let mut fingerprints = Vec::with_capacity(written.len());
        for item in &written {
            let stat = ScanStat::from_metadata(&std::fs::symlink_metadata(&item.host)?);
            if let Some(inode_id) = item.inode_id {
                origins.push(InodeOrigin {
                    dev: stat.dev,
                    ino: stat.ino,
                    inode_id,
                });
            }
            let mut fingerprint = stat.fingerprint(item.vpath.clone());
            fingerprint.hash = item.entry.hash;
            fingerprint.attrs = item.entry.attrs;
            fingerprints.push(fingerprint);
        }
        origins.sort_by_key(|origin| (origin.dev, origin.ino, origin.inode_id));
        fingerprints.sort_by(|a, b| a.path.cmp(&b.path));
        self.meta.inode_origins = origins;
        self.meta.fingerprints = fingerprints;
        self.meta.materialized_head = head;
        self.meta.committed_head = head.or(self.meta.committed_head);
        // The metadata write needs `&mut self`: release the tree and
        // repository guards first; the state they protected is captured.
        drop(_workspace);
        drop(_gate);
        self.cache_dirty = true;
        self.store_meta()
    }

    /// Reject a stale working tree before an operation mutates either the
    /// overlay or the host directory.
    pub fn ensure_current(&self) -> io::Result<()> {
        let _gate = self.ws.repository().lock_shared();
        let _workspace = self.ws.tree().control();
        self.ensure_current_control_held()
    }

    fn ensure_current_control_held(&self) -> io::Result<()> {
        if self.stale {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "agentvfs: host workspace is stale; refresh() before harvest or commit",
            ));
        }
        let head = self.head()?;
        let head_root = match head {
            Some(h) => Some(self.ws.store().tree_root_for_ref(&h).map_err(map_cas)?),
            None => None,
        };
        if self.ws.tree().base_root() != head_root {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "agentvfs: host workspace {} holds a stale working tree; refresh() first",
                    self.root.display()
                ),
            ));
        }
        Ok(())
    }

    fn precheck_tree(&self, tree: &WorkingTree, memo: &mut AttrsMemo) -> io::Result<()> {
        let mut entries: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
        tree.try_for_each(&mut |path, entry| {
            entries.insert(path.to_vec(), *entry);
        })?;
        precheck_materialize(self.ws.store(), &self.root, &entries, memo)
    }

    /// Move the branch to `target` (a commit or legacy tree ref), rebuild the
    /// tree from it, and re-materialize the directory. Uncommitted tree delta
    /// and directory modifications are discarded — this is the explicit
    /// "point the workspace elsewhere" verb.
    pub fn checkout(&mut self, target: &Hash) -> io::Result<()> {
        let root = self.ws.store().tree_root_for_ref(target).map_err(map_cas)?;
        let branch = self.ws.branch().to_string();
        self.ws
            .repository()
            .reset_to_target(&branch, root, Some(*target))?;
        self.ws.repository().workspace_refresh(&self.ws)?;
        self.stale = false;
        self.meta.committed_head = Some(*target);
        self.materialize()
    }

    /// Merge the directory's full state into the tree overlay: upsert new or
    /// changed entries, remove tree paths the directory no longer has, keep
    /// everything else (and `base_root`) untouched. Regular files, dirs, and
    /// symlinks and socket nodes are supported; other special files fail loudly. `harvest_prepare`
    /// holds repository control only for its snapshot, `harvest_scan` reads
    /// files without registry/control, and `harvest_apply` revalidates under
    /// control before changing the overlay. GC/commit/checkpoint serialize
    /// with snapshot/apply rather than the directory scan. No `Workspace`
    /// method is called while control is held (they would re-take that lock);
    /// the tree and store are driven directly.
    /// Start the inotify dirty set for this workspace (idempotent). The
    /// next harvest is a full walk either way: the fingerprints the
    /// incremental path trusts must be recorded under an active watcher.
    pub fn enable_watch(&mut self) -> bool {
        if self.watch.is_none() {
            self.watch = DirtyWatch::start(&self.root);
        }
        self.harvests_since_full
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.watch.is_some()
    }

    /// Decide this harvest's scan shape: the watcher's dirty set (plus any
    /// path the fingerprints cannot speak for) for an incremental scan, or
    /// `None` for a full walk — no watcher, an anomaly, an empty
    /// fingerprint cache, or the periodic full verification.
    fn plan_scan(
        &self,
        entries: &BTreeMap<Vec<u8>, Entry>,
        fingerprints: &HashMap<Vec<u8>, HostFingerprint>,
    ) -> io::Result<(Option<BTreeSet<Vec<u8>>>, u64)> {
        let Some(watch) = self.watch.clone() else {
            return Ok((None, 0));
        };
        // Every directory the tree knows must carry a watch before the
        // dirty set is taken: a change inside an unwatched directory would
        // otherwise be invisible.
        for (path, entry) in entries {
            if entry.kind == EntryKind::Tree && !watch.has_watch(path) {
                let host = resolve_host_path(&self.root, &vpath_components(path)?, false)?;
                watch.watch_dir(path, &host);
            }
        }
        let (mut dirty, generation, needs_full) = watch.take_dirty();
        let since = self
            .harvests_since_full
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if needs_full || since >= full_walk_every().max(1) || fingerprints.is_empty() {
            self.harvests_since_full
                .store(0, std::sync::atomic::Ordering::Relaxed);
            return Ok((None, generation));
        }
        // A tree path without a fingerprint cannot be synthesized, and a
        // fingerprint without a tree entry has no kind to synthesize.
        for path in entries.keys() {
            if !fingerprints.contains_key(path) {
                dirty.insert(path.clone());
            }
        }
        for path in fingerprints.keys() {
            if !entries.contains_key(path) {
                dirty.insert(path.clone());
            }
        }
        Ok((Some(dirty), generation))
    }

    pub fn harvest_prepare(&self) -> io::Result<HarvestSnapshot> {
        let _gate = self.ws.repository().lock_shared();
        let _workspace = self.ws.tree().control();
        self.ensure_current_control_held()?;
        let snapshot = self.ws.tree().try_merkle_snapshot()?;
        let entries = crate::tree_delta::try_overlay_map(self.ws.tree())?;
        let mut delta = BTreeMap::new();
        self.ws.tree().for_each_delta(&mut |path, entry| {
            delta.insert(path.to_vec(), *entry);
        });
        let inode_origins = if self.meta.inode_origins.is_empty() {
            inode_origins_from_disk(&self.root, self.ws.store(), &entries)?
                .into_iter()
                .map(|origin| ((origin.dev, origin.ino), origin.inode_id))
                .collect()
        } else {
            self.meta
                .inode_origins
                .iter()
                .map(|origin| ((origin.dev, origin.ino), origin.inode_id))
                .collect()
        };
        let mut fingerprints: HashMap<Vec<u8>, HostFingerprint> =
            HashMap::with_capacity(self.meta.fingerprints.len());
        for fp in &self.meta.fingerprints {
            fingerprints.insert(fp.path.clone(), fp.clone());
        }
        let origin_fingerprints = if fingerprints.is_empty() {
            baseline_fingerprints(&self.root, &entries, &inode_origins, self.ws.store())?
        } else {
            fingerprints.clone()
        };
        let (dirty, watch_generation) = self.plan_scan(&entries, &fingerprints)?;
        Ok(HarvestSnapshot {
            root: self.root.clone(),
            store: self.ws.repository().store_arc(),
            snapshot,
            delta,
            entries,
            inode_origins,
            origin_fingerprints: OriginFingerprints::new(origin_fingerprints),
            fingerprints,
            dirty,
            watch_generation,
            watch: self.watch.clone(),
        })
    }

    pub fn harvest_scan(snapshot: HarvestSnapshot) -> io::Result<DirScan> {
        let store = &snapshot.store;
        let watch_generation = snapshot.watch_generation;
        if matches!(&snapshot.dirty, Some(dirty) if dirty.is_empty()) {
            let scanned_paths = BTreeSet::new();
            let inode_origins = snapshot.inode_origins.clone();
            return Ok(DirScan {
                snapshot,
                stats: BTreeMap::new(),
                upserts: Vec::new(),
                removes: Vec::new(),
                report: HarvestReport::default(),
                inode_origins,
                all_cached: true,
                scanned_paths: Some(scanned_paths),
                watch_generation,
            });
        }
        let (mut scanned, scanned_paths) = match &snapshot.dirty {
            Some(dirty) => {
                let (scanned, paths) = scan_dirty(&snapshot, dirty)?;
                (scanned, Some(paths))
            }
            None => {
                if let Some(watch) = &snapshot.watch {
                    watch.clear_needs_full();
                }
                (
                    scan_levels(
                        vec![(b"/".to_vec(), snapshot.root.clone())],
                        &snapshot.fingerprints,
                        &snapshot.entries,
                        snapshot.watch.as_deref(),
                    )?,
                    None,
                )
            }
        };
        scanned.sort_by(|a, b| a.vpath.cmp(&b.vpath));
        let present: BTreeSet<Vec<u8>> = scanned.iter().map(|item| item.vpath.clone()).collect();
        let current_inodes: BTreeMap<Vec<u8>, (u64, u64)> = scanned
            .iter()
            .map(|item| (item.vpath.clone(), (item.dev, item.ino)))
            .collect();
        let mut stats = BTreeMap::new();
        let mut upserts = Vec::new();
        let mut report = HarvestReport::default();
        let mut inodes: HashMap<(u64, u64), HarvestedInode> = HashMap::new();
        let mut previous_inode_ids = snapshot.inode_origins.clone();
        let mut all_cached = true;

        for item in scanned {
            all_cached &= item.cached;
            let existing = snapshot.entries.get(&item.vpath).copied();
            // scan_directory marked `cached` only when the stat equaled the
            // recorded fingerprint AND the tree entry was still exactly the
            // one recorded with it; the kind filter below is belt-and-
            // suspenders. Anything else takes the full build path.
            let cached_entry = if item.cached {
                existing.filter(|entry| entry.kind == item.kind)
            } else {
                None
            };
            // The inode id is known without touching the store whenever the
            // recorded origin is reusable or the entry is built right here;
            // only a reused entry whose origin is gone pays one attrs read.
            let mut inode_id = None;
            let candidate = if item.kind == EntryKind::Tree {
                match cached_entry {
                    Some(entry) => entry,
                    None => {
                        build_scanned_entry(
                            store,
                            &item,
                            existing,
                            previous_inode_id(
                                &snapshot,
                                &present,
                                &current_inodes,
                                &previous_inode_ids,
                                &item,
                            ),
                        )?
                        .0
                    }
                }
            } else {
                let key = (item.dev, item.ino);
                if let Some(seen) = inodes.get_mut(&key) {
                    seen.members.push(item.vpath.clone());
                    seen.entry
                } else {
                    let (entry, id) = match cached_entry {
                        Some(entry) => {
                            let id = match previous_inode_id(
                                &snapshot,
                                &present,
                                &current_inodes,
                                &previous_inode_ids,
                                &item,
                            ) {
                                Some(id) => Some(id),
                                None => read_inode_id(store, &entry).map_err(map_cas)?,
                            };
                            (entry, id)
                        }
                        None => {
                            let (entry, id) = build_scanned_entry(
                                store,
                                &item,
                                existing,
                                previous_inode_id(
                                    &snapshot,
                                    &present,
                                    &current_inodes,
                                    &previous_inode_ids,
                                    &item,
                                ),
                            )?;
                            (entry, Some(id))
                        }
                    };
                    inode_id = id;
                    inodes.insert(
                        key,
                        HarvestedInode {
                            entry,
                            nlink: item.nlink,
                            members: vec![item.vpath.clone()],
                        },
                    );
                    entry
                }
            };
            stats.insert(
                item.vpath.clone(),
                ScanStat {
                    dev: item.dev,
                    ino: item.ino,
                    mode: item.mode,
                    uid: item.uid,
                    gid: item.gid,
                    nlink: item.nlink,
                    size: item.size,
                    mtime_sec: item.mtime_sec,
                    mtime_nsec: item.mtime_nsec,
                    ctime_sec: item.ctime_sec,
                    ctime_nsec: item.ctime_nsec,
                    hash: candidate.hash,
                    attrs: candidate.attrs,
                },
            );
            if let Some(id) = inode_id {
                previous_inode_ids.insert((item.dev, item.ino), id);
            }
            if existing != Some(candidate) {
                upserts.push((item.vpath.clone(), candidate));
                report.upserted += 1;
            }
        }

        for inode in inodes.values() {
            if inode.members.len() < 2 || inode.nlink < 2 {
                continue;
            }
            let Some(attrs) = inode.entry.attrs else {
                continue;
            };
            let mut block = read_attrs_block(store, &attrs).map_err(map_cas)?;
            if attrs_shared(&block) {
                continue;
            }
            block.xattrs.push((XATTR_SHARED.to_vec(), vec![]));
            let new_attrs = write_attrs_block(store, &block).map_err(map_cas)?;
            let marked = Entry {
                attrs: Some(new_attrs),
                ..inode.entry
            };
            for path in &inode.members {
                let existing = snapshot.entries.get(path).copied();
                if existing != Some(marked) {
                    upserts.push((path.clone(), marked));
                    report.upserted += 1;
                }
            }
        }

        let mut removes = Vec::new();
        for (path, entry) in &snapshot.entries {
            if entry.kind != EntryKind::Deleted && !present.contains(path.as_slice()) {
                removes.push(path.clone());
                report.removed += 1;
            }
        }
        Ok(DirScan {
            snapshot,
            stats,
            upserts,
            removes,
            report,
            inode_origins: previous_inode_ids,
            all_cached,
            scanned_paths,
            watch_generation,
        })
    }

    pub fn harvest_apply_with_limits(
        &mut self,
        scan: DirScan,
        limits: Option<&ResourceLimits>,
    ) -> io::Result<HarvestReport> {
        let report = self.harvest_apply_inner(scan, limits)?;
        self.store_meta()?;
        Ok(report)
    }

    fn harvest_apply_inner(
        &mut self,
        scan: DirScan,
        limits: Option<&ResourceLimits>,
    ) -> io::Result<HarvestReport> {
        let _gate = self.ws.repository().lock_shared();
        let _workspace = self.ws.tree().control();
        self.ensure_current_control_held()?;
        let current = self.ws.tree().try_merkle_snapshot()?;
        let mut current_delta = BTreeMap::new();
        self.ws.tree().for_each_delta(&mut |path, entry| {
            current_delta.insert(path.to_vec(), *entry);
        });
        let unchanged = match (&scan.snapshot.snapshot, &current) {
            (Some((_, expected_base, expected_delta)), Some((_, current_base, current_delta))) => {
                Arc::ptr_eq(expected_base, current_base) && expected_delta == current_delta
            }
            (None, None) => scan.snapshot.delta == current_delta,
            _ => false,
        };
        if !unchanged {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "agentvfs: workspace changed during harvest; retry",
            ));
        }
        let stats = scan.stats;
        let scan_all_cached = scan.all_cached;
        let scan_removes_empty = scan.removes.is_empty();
        // Revalidate what the scan actually lstat'd. An incremental scan
        // trusts the recorded fingerprints for the rest, which holds only
        // while the watcher saw nothing since the scan started; any event
        // (or an unhealthy watcher) revalidates every path, as a full scan
        // does.
        let incremental = scan.scanned_paths.as_ref().and_then(|paths| {
            let watch = self.watch.as_ref()?;
            let (generation, needs_full) = watch.generation();
            (!needs_full && generation == scan.watch_generation).then_some(paths)
        });
        match incremental {
            Some(paths) => {
                let subset: BTreeMap<Vec<u8>, ScanStat> = stats
                    .iter()
                    .filter(|(path, _)| paths.contains(*path))
                    .map(|(path, stat)| (path.clone(), *stat))
                    .collect();
                validate_scan_stats(&self.root, &subset)?;
            }
            None => validate_scan_stats(&self.root, &stats)?,
        }

        let store = self.ws.store();
        for (_, entry) in &scan.upserts {
            if let Some(attrs) = entry.attrs {
                read_attrs_block(store, &attrs).map_err(|error| {
                    let error = map_cas(error);
                    if error.kind() == io::ErrorKind::NotFound {
                        io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "agentvfs: harvest staging was reclaimed; retry",
                        )
                    } else {
                        error
                    }
                })?;
            }
            if matches!(entry.kind, EntryKind::Blob | EntryKind::Symlink) {
                store.open_blob(&entry.hash).map_err(|error| {
                    let error = map_cas(error);
                    if error.kind() == io::ErrorKind::NotFound {
                        io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "agentvfs: harvest staging was reclaimed; retry",
                        )
                    } else {
                        error
                    }
                })?;
            }
        }
        if let Some(limits) = limits {
            let planned = self.ws.tree().clone();
            for (path, entry) in &scan.upserts {
                planned.upsert(path, *entry);
            }
            for path in &scan.removes {
                planned.try_remove(path)?;
            }
            let (entries, bytes) = dirty_usage(store, &planned)?;
            limits.check_dirty(entries, bytes)?;
        }
        let tree = self.ws.tree();
        for (path, entry) in scan.upserts {
            tree.upsert(&path, entry);
        }
        for path in scan.removes {
            tree.try_remove(&path)?;
        }
        self.meta.inode_origins = scan
            .inode_origins
            .into_iter()
            .map(|((dev, ino), inode_id)| InodeOrigin { dev, ino, inode_id })
            .collect();
        // Full latest fingerprints, recorded only after every mutation above
        // succeeded (any earlier failure leaves the previous metadata, and
        // therefore any cached reuse, untouched). `stats` iterates in vpath
        // order, so the persisted list is deterministic.
        // An unchanged directory — every path cached, nothing removed, and
        // the cache file already current — leaves the recorded fingerprints
        // exactly as they are, so they are neither rebuilt (one allocation
        // per path) nor re-serialized (a multi-megabyte JSON body read back
        // for comparison).
        let cache_unchanged = scan_all_cached
            && scan_removes_empty
            && !self.meta.fingerprints.is_empty()
            && !self.cache_dirty;
        if !cache_unchanged {
            self.meta.fingerprints = stats
                .iter()
                .map(|(path, stat)| stat.fingerprint(path.clone()))
                .collect();
        }
        self.cache_dirty = !cache_unchanged;
        Ok(scan.report)
    }

    pub fn harvest_apply(&mut self, scan: DirScan) -> io::Result<HarvestReport> {
        self.harvest_apply_with_limits(scan, None)
    }

    pub fn harvest(&mut self) -> io::Result<HarvestReport> {
        let snapshot = self.harvest_prepare()?;
        let scan = Self::harvest_scan(snapshot)?;
        self.harvest_apply(scan)
    }

    /// Commit the harvested tree overlay to the branch and record the new
    /// head as both the committed and the materialized head (the directory
    /// mirrored the overlay it was harvested from).
    pub fn commit(&mut self, provenance: &CommitProvenance) -> io::Result<CommitPublication> {
        self.commit_with_edit_ops(provenance, &[])
    }

    pub fn commit_with_edit_ops(
        &mut self,
        provenance: &CommitProvenance,
        edit_ops: &[crate::commit::EditOp],
    ) -> io::Result<CommitPublication> {
        let published = self.commit_inner(provenance, edit_ops)?;
        self.store_meta()?;
        Ok(published)
    }

    fn commit_inner(
        &mut self,
        provenance: &CommitProvenance,
        edit_ops: &[crate::commit::EditOp],
    ) -> io::Result<CommitPublication> {
        self.ensure_current()?;
        let published = self.ws.commit_with_edit_ops(provenance, edit_ops)?;
        self.meta.materialized_head = Some(published.commit);
        self.meta.committed_head = Some(published.commit);
        Ok(published)
    }

    /// Apply a scan and commit it with ONE metadata persist: the apply's
    /// fingerprints/origins and the commit's head fields reach workspace.json
    /// in a single write (two fsyncs) instead of two writes (four). A failed
    /// commit still persists the apply's metadata, so a later harvest never
    /// loses the inode origins it just recorded.
    pub fn harvest_apply_and_commit(
        &mut self,
        scan: DirScan,
        limits: Option<&ResourceLimits>,
        provenance: &CommitProvenance,
        edit_ops: &[crate::commit::EditOp],
    ) -> io::Result<CommitPublication> {
        self.harvest_apply_inner(scan, limits)?;
        if let Some(limits) = limits {
            let (entries, bytes) = dirty_usage(self.ws.store(), self.ws.tree())?;
            limits.check_dirty(entries, bytes)?;
        }
        let published = match self.commit_inner(provenance, edit_ops) {
            Ok(published) => published,
            Err(error) => {
                let _ = self.store_meta();
                return Err(error);
            }
        };
        self.store_meta()?;
        Ok(published)
    }

    /// [`Self::harvest`] followed by [`Self::commit`]. NOT atomic, and not
    /// claimed to be: the two steps take the repository control lock
    /// separately, so a concurrent GC/commit may interleave between them
    /// (the commit's own CAS still rejects a stale base). The commit step
    /// cannot run under harvest's lock — `Workspace::commit` takes that lock
    /// itself. Authority flows that want the two steps explicit can call
    /// `harvest()` then `commit()`; this is pure convenience.
    pub fn harvest_commit(
        &mut self,
        provenance: &CommitProvenance,
    ) -> io::Result<(HarvestReport, CommitPublication)> {
        let report = self.harvest()?;
        let published = self.commit(provenance)?;
        Ok((report, published))
    }

    /// Restore paths through a preview first. Directory edits are harvested,
    /// stale bases and unmaterializable results are rejected before the real
    /// overlay changes, and unrelated dirty paths survive materialization.
    pub fn restore_paths(&mut self, source: &Hash, paths: &[&[u8]]) -> io::Result<Vec<DeltaOp>> {
        self.ensure_current()?;
        self.harvest()?;
        let preview = self.ws.tree().clone();
        let dirty = self
            .ws
            .repository()
            .restore_paths(self.branch(), &preview, source, paths)?;
        self.precheck_tree(&preview, &mut AttrsMemo::new())?;
        let dirty = self
            .ws
            .repository()
            .restore_paths(self.branch(), self.ws.tree(), source, paths)
            .map(|_| dirty)?;
        self.materialize()?;
        Ok(dirty)
    }

    /// Adopt the branch's current head: rebuild the tree from it and
    /// re-materialize the directory. Directory modifications and uncommitted
    /// tree delta are discarded — the explicit resolver for a stale attach.
    pub fn refresh(&mut self) -> io::Result<Option<Hash>> {
        let head = self.ws.repository().workspace_refresh(&self.ws)?;
        self.stale = false;
        self.materialize()?;
        Ok(head)
    }

    /// Drop uncommitted changes (tree delta and directory modifications) by
    /// rebuilding from the current head and re-materializing. The same
    /// primitive as [`Self::refresh`], named for the intent.
    pub fn discard(&mut self) -> io::Result<()> {
        self.refresh()?;
        Ok(())
    }

    /// Read-only status: recorded metadata vs the current branch head plus
    /// the repository-level tree status. Does NOT read directory contents —
    /// directory-side changes need [`Self::harvest`] or
    /// [`Self::harvest_status`].
    pub fn status(&self) -> io::Result<HostStatus> {
        let head = self.head()?;
        Ok(HostStatus {
            branch: self.ws.branch().to_string(),
            head,
            materialized_head: self.meta.materialized_head,
            committed_head: self.meta.committed_head,
            stale: self.stale || head != self.meta.materialized_head,
            tree: self.ws.status()?.status,
        })
    }

    /// [`Self::harvest`] followed by [`Self::status`]. The name is the
    /// contract: this writes (blob/attrs objects, tree overlay) before it
    /// reports; it is not a zero-write status.
    pub fn harvest_status(&mut self) -> io::Result<HostStatus> {
        self.harvest()?;
        self.status()
    }

    /// Metadata writes go through a same-directory temp file with
    /// `sync_data`, an atomic rename over the final name, and one directory
    /// fsync — a crash can leave a stale file, never a truncated JSON body.
    ///
    /// The two halves are written independently: a commit changes only the
    /// heads, so it rewrites a few hundred bytes instead of the whole
    /// per-path cache.
    fn store_meta(&mut self) -> io::Result<()> {
        let dir = self.root.join(META_DIR);
        match std::fs::symlink_metadata(&dir) {
            Ok(md) if md.is_symlink() => {
                return Err(invalid(format!("{} is a symlink", dir.display())));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                std::fs::create_dir(&dir)?;
            }
            Err(e) => return Err(e),
        }
        let heads = serde_json::to_vec(&WorkspaceHeads {
            format: self.meta.format,
            branch: &self.meta.branch,
            materialized_head: self.meta.materialized_head,
            committed_head: self.meta.committed_head,
        })
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let cache = if self.cache_dirty {
            Some(
                serde_json::to_vec(&WorkspaceCacheRef {
                    inode_origins: &self.meta.inode_origins,
                    fingerprints: &self.meta.fingerprints,
                })
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?,
            )
        } else {
            None
        };
        let mut halves: Vec<(&str, &Vec<u8>)> = vec![(META_FILE, &heads)];
        if let Some(cache) = &cache {
            halves.push((CACHE_FILE, cache));
        }
        let mut renamed = false;
        for (name, body) in halves {
            // Byte-identical content: skip the tmp write, the fdatasync and
            // the rename. A re-harvest that changes no fingerprint lands
            // here, and on a network filesystem the syncs dominate the call.
            if std::fs::read(dir.join(name)).is_ok_and(|existing| existing == *body) {
                continue;
            }
            let tmp = meta_tmp_path(&dir, name);
            {
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(body)?;
                // fdatasync: the data and the size that names it. The mtime
                // is not needed to read the file back after a crash, and the
                // rename plus the directory fsync make the name durable.
                #[cfg(test)]
                crate::sync_seam::note(crate::sync_seam::SyncKind::WorkspaceFile);
                f.sync_data()?;
            }
            std::fs::rename(&tmp, dir.join(name))?;
            renamed = true;
        }
        if renamed {
            #[cfg(test)]
            crate::sync_seam::note(crate::sync_seam::SyncKind::WorkspaceDir);
            std::fs::File::open(&dir)?.sync_all()?;
        }
        self.cache_dirty = false;
        Ok(())
    }
}

struct HarvestedInode {
    entry: Entry,
    nlink: u64,
    members: Vec<Vec<u8>>,
}

/// One scanned directory entry, lstat'd (never followed) and fully read.
struct Scanned {
    vpath: Vec<u8>,
    kind: EntryKind,
    /// Full lstat type+perm bits (`st_mode & 0o177777`), ingest_v2 style.
    mode: u32,
    uid: u32,
    gid: u32,
    dev: u64,
    ino: u64,
    nlink: u64,
    /// lstat size in bytes (0 for dirs — see [`ScanStat::from_metadata`]).
    size: u64,
    /// Guest-visible xattrs (reserved `agentvfs.*` names filtered). Empty
    /// when `cached` skipped the read.
    xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    mtime_sec: i64,
    mtime_nsec: u32,
    ctime_sec: i64,
    ctime_nsec: u32,
    /// File bytes, or the symlink target; empty for dirs — and empty when
    /// `cached` skipped the read.
    content: Vec<u8>,
    /// `blake3("blob" || le64(len) || bytes)` — the whole-blob identity
    /// `write_blob` uses for every non-chunked path, computable without a
    /// store write so an unchanged re-harvest writes nothing. ZERO_HASH when
    /// `cached` skipped the read.
    stream_hash: Hash,
    /// The stat matched the recorded fingerprint exactly AND the tree entry
    /// is still the one recorded with it, so the reads above were skipped and
    /// harvest_scan may reuse that entry verbatim.
    cached: bool,
}

fn attach_validated(
    repo: Arc<Repository>,
    root: &Path,
    meta: WorkspaceMeta,
    allow_stale: bool,
) -> io::Result<HostWorkspace> {
    let head = repo.store().read_ref(&meta.branch).map_err(map_cas)?;
    let ws = match head {
        Some(_) => repo.workspace_attach(&meta.branch, Deployment::Host)?,
        None if meta.materialized_head.is_none() && meta.committed_head.is_none() => {
            repo.workspace_create(&meta.branch, None, Deployment::Host)?
        }
        None => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "host workspace branch '{}' has no ref but its metadata records content",
                    meta.branch
                ),
            ));
        }
    };
    if !allow_stale && head != meta.materialized_head {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "host workspace {} was materialized at {} but branch '{}' head is {}; \
                 directory modifications are never discarded implicitly — \
                 call refresh() or discard() to re-materialize",
                root.display(),
                match meta.materialized_head {
                    Some(h) => h.to_string(),
                    None => "no head".to_string(),
                },
                meta.branch,
                match head {
                    Some(h) => h.to_string(),
                    None => "no head".to_string(),
                }
            ),
        ));
    }
    // Metadata written before the split keeps the arrays inline in
    // workspace.json, so the cache file has to be written once.
    let cache_dirty = (!meta.inode_origins.is_empty() || !meta.fingerprints.is_empty())
        && !root.join(META_DIR).join(CACHE_FILE).exists();
    Ok(HostWorkspace {
        ws,
        root: root.to_path_buf(),
        stale: head != meta.materialized_head,
        meta,
        cache_dirty,
        watch: watch_enabled(root),
        harvests_since_full: std::sync::atomic::AtomicU32::new(0),
    })
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

/// Whether host workspaces start with the inotify dirty set (opt-in: a
/// missed event would silently drop a directory change).
fn watch_from_env() -> bool {
    std::env::var_os("AGENTVFS_HARVEST_WATCH").is_some_and(|value| value == "1")
}

fn watch_enabled(root: &Path) -> Option<Arc<DirtyWatch>> {
    if watch_from_env() {
        DirtyWatch::start(root)
    } else {
        None
    }
}

/// Harvests between two forced full walks (the periodic full verification).
fn full_walk_every() -> u32 {
    std::env::var_os("AGENTVFS_HARVEST_FULL_EVERY")
        .and_then(|value| value.to_str().and_then(|text| text.parse::<u32>().ok()))
        .unwrap_or(32)
}

// Paths the scan lstat'd on THIS thread (the incremental path's work
// meter). Counted where the work is issued — a level's entry list, or one
// dirty path — so a level that fans out over worker threads still counts.
// Thread-local so parallel tests do not pollute each other.
#[cfg(test)]
thread_local! {
    static SCAN_LSTAT_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn count_scanned(paths: usize) {
    SCAN_LSTAT_CALLS.with(|calls| calls.set(calls.get() + paths as u64));
}

#[cfg(test)]
thread_local! {
    static MATERIALIZE_CONTENT_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn materialize_content_reads_for_test() -> u64 {
    MATERIALIZE_CONTENT_READS.with(|calls| calls.get())
}

#[cfg(test)]
pub(crate) fn scan_lstat_calls_for_test() -> u64 {
    SCAN_LSTAT_CALLS.with(|calls| calls.get())
}

#[cfg(test)]
mod watch_tests {
    use super::*;

    fn seeded(files: usize) -> (tempfile::TempDir, HostWorkspace) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ObjectStore::new_pack(&dir.path().join("store"));
        store.init_layout().expect("init layout");
        let repo = Arc::new(Repository::new(store));
        let root = dir.path().join("ws");
        let mut ws = HostWorkspace::create(repo, "main", &root, None).expect("create");
        for index in 0..files {
            let path = root.join(format!("dir-{}/file-{index}.txt", index % 4));
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, format!("body-{index}")).expect("write");
        }
        ws.harvest().expect("first harvest");
        (dir, ws)
    }

    #[test]
    fn empty_dirty_scan_skips_synthesis() {
        let (_dir, mut ws) = seeded(64);
        assert!(ws.enable_watch());
        ws.harvest().expect("full harvest");
        let snapshot = ws.harvest_prepare().expect("snapshot");
        assert!(matches!(&snapshot.dirty, Some(dirty) if dirty.is_empty()));
        let origins = snapshot.inode_origins.len();
        let scan = HostWorkspace::harvest_scan(snapshot).expect("empty scan");
        assert!(scan.stats.is_empty());
        assert!(scan.upserts.is_empty() && scan.removes.is_empty());
        assert!(scan.all_cached);
        assert_eq!(scan.inode_origins.len(), origins);
        assert_eq!(scan.scanned_paths.as_ref().map(BTreeSet::len), Some(0));
        let report = ws.harvest_apply(scan).expect("apply");
        assert_eq!((report.upserted, report.removed), (0, 0));
    }

    #[test]
    fn materialize_reuses_only_a_complete_fingerprint() {
        let (dir, mut ws) = seeded(2);
        ws.materialize().expect("prime fingerprints");
        let before = materialize_content_reads_for_test();
        ws.materialize().expect("unchanged materialize");
        assert_eq!(
            materialize_content_reads_for_test(),
            before,
            "a complete fingerprint avoids every content read"
        );

        let path = dir.path().join("ws/dir-0/file-0.txt");
        std::fs::write(&path, b"tampered with a new length").expect("tamper");
        ws.materialize().expect("fallback materialize");
        assert!(
            materialize_content_reads_for_test() > before,
            "a fingerprint miss must revalidate the content"
        );
        assert_eq!(std::fs::read(path).expect("restored content"), b"body-0");
    }

    /// The incremental path must see exactly what a full walk sees: a
    /// modification, a creation, a deletion and a metadata-only change all
    /// land, a harvest with nothing to do lstats nothing, and a full walk
    /// afterwards finds nothing the incremental one missed.
    #[test]
    fn watch_mode_sees_every_change_and_skips_the_walk_when_nothing_moved() {
        let (dir, mut ws) = seeded(64);
        let root = dir.path().join("ws");
        assert!(ws.enable_watch(), "inotify must be available");

        // The first harvest under a watcher is a full walk: the
        // fingerprints the incremental path trusts must be recorded under it.
        let before = scan_lstat_calls_for_test();
        let report = ws.harvest().expect("full harvest");
        assert_eq!((report.upserted, report.removed), (0, 0));
        assert!(
            scan_lstat_calls_for_test() - before >= 68,
            "the first harvest walks every path"
        );

        let before = scan_lstat_calls_for_test();
        let report = ws.harvest().expect("no-change harvest");
        assert_eq!((report.upserted, report.removed), (0, 0));
        assert_eq!(
            scan_lstat_calls_for_test(),
            before,
            "nothing moved, so nothing is lstat'd"
        );

        std::fs::write(root.join("dir-0/file-0.txt"), b"changed").expect("modify");
        std::fs::write(root.join("dir-1/created.txt"), b"new").expect("create");
        std::fs::remove_file(root.join("dir-2/file-2.txt")).expect("delete");
        let chmod_target = root.join("dir-3/file-3.txt");
        let current = std::fs::metadata(&chmod_target)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        let wanted = if current == 0o600 { 0o644 } else { 0o600 };
        std::fs::set_permissions(
            &chmod_target,
            std::os::unix::fs::PermissionsExt::from_mode(wanted),
        )
        .expect("chmod");

        let before = scan_lstat_calls_for_test();
        let report = ws.harvest().expect("incremental harvest");
        assert_eq!(report.removed, 1, "the deleted file");
        assert_eq!(report.upserted, 3, "modified, created, chmod'd");
        assert!(
            scan_lstat_calls_for_test() - before <= 8,
            "only the dirty paths are lstat'd"
        );

        // A full walk must agree with what the incremental harvest left.
        ws.watch = None;
        let report = ws.harvest().expect("full harvest");
        assert_eq!(
            (report.upserted, report.removed),
            (0, 0),
            "the incremental harvest missed nothing"
        );
    }

    /// A directory that appears is walked whole (nothing below it was
    /// watched), and a directory that disappears takes its recorded
    /// descendants with it.
    #[test]
    fn watch_mode_walks_a_new_subtree_and_drops_a_removed_one() {
        let (dir, mut ws) = seeded(16);
        let root = dir.path().join("ws");
        assert!(ws.enable_watch());
        ws.harvest().expect("full harvest");

        std::fs::create_dir_all(root.join("fresh/nested")).expect("mkdir");
        std::fs::write(root.join("fresh/nested/a.txt"), b"a").expect("write");
        std::fs::write(root.join("fresh/b.txt"), b"b").expect("write");
        let report = ws.harvest().expect("incremental harvest");
        assert_eq!((report.upserted, report.removed), (4, 0));

        std::fs::remove_dir_all(root.join("dir-0")).expect("remove");
        let report = ws.harvest().expect("incremental harvest");
        assert_eq!((report.upserted, report.removed), (0, 5));

        ws.watch = None;
        let report = ws.harvest().expect("full harvest");
        assert_eq!((report.upserted, report.removed), (0, 0));
    }

    /// An anomaly sends the next harvest down the full-walk path, and the
    /// periodic full verification fires on its own.
    #[test]
    fn watch_mode_falls_back_to_a_full_walk() {
        let (_dir, mut ws) = seeded(64);
        assert!(ws.enable_watch());
        ws.harvest().expect("full harvest");
        let before = scan_lstat_calls_for_test();
        ws.harvest().expect("incremental harvest");
        assert_eq!(scan_lstat_calls_for_test(), before, "nothing moved");

        ws.watch.as_ref().expect("watch").request_full();
        let before = scan_lstat_calls_for_test();
        let report = ws.harvest().expect("full harvest");
        assert_eq!((report.upserted, report.removed), (0, 0));
        assert!(
            scan_lstat_calls_for_test() - before >= 68,
            "an anomaly forces the walk"
        );

        ws.harvests_since_full
            .store(full_walk_every() - 1, std::sync::atomic::Ordering::Relaxed);
        let before = scan_lstat_calls_for_test();
        ws.harvest().expect("periodic full harvest");
        assert!(
            scan_lstat_calls_for_test() - before >= 68,
            "the periodic verification walks"
        );
    }

    /// The default is the full walk: without the opt-in nothing changes.
    #[test]
    fn the_full_walk_is_the_default() {
        if watch_from_env() {
            return;
        }
        let (_dir, mut ws) = seeded(64);
        assert!(ws.watch.is_none());
        let before = scan_lstat_calls_for_test();
        let report = ws.harvest().expect("full harvest");
        assert_eq!((report.upserted, report.removed), (0, 0));
        assert!(scan_lstat_calls_for_test() - before >= 68);
    }
}

fn os_bytes(b: &[u8]) -> OsString {
    OsString::from_vec(b.to_vec())
}

fn dir_is_empty(root: &Path) -> io::Result<bool> {
    Ok(root.read_dir()?.next().is_none())
}

fn read_meta_opt(root: &Path) -> io::Result<Option<WorkspaceMeta>> {
    let dir = root.join(META_DIR);
    if let Ok(md) = std::fs::symlink_metadata(&dir) {
        if md.is_symlink() {
            return Err(invalid(format!("{} is a symlink", dir.display())));
        }
    }
    let path = dir.join(META_FILE);
    let Ok(md) = std::fs::symlink_metadata(&path) else {
        return Ok(None);
    };
    if md.is_symlink() {
        return Err(invalid(format!("{} is a symlink", path.display())));
    }
    let body = std::fs::read(&path)?;
    let mut meta: WorkspaceMeta = serde_json::from_slice(&body).map_err(|e| {
        invalid(format!(
            "host workspace metadata {} is corrupt: {e}",
            path.display()
        ))
    })?;
    if meta.format != WORKSPACE_FORMAT {
        return Err(invalid(format!(
            "host workspace metadata {} has unsupported format {} (expected {WORKSPACE_FORMAT})",
            path.display(),
            meta.format
        )));
    }
    if meta.branch.is_empty() {
        return Err(invalid(format!(
            "host workspace metadata {} names no branch",
            path.display()
        )));
    }
    if meta.inode_origins.is_empty() && meta.fingerprints.is_empty() {
        // The per-path half lives beside the heads file. Metadata written
        // before the split still carries the arrays inline, which is why an
        // inline copy wins over the cache file.
        let cache_path = dir.join(CACHE_FILE);
        let Ok(md) = std::fs::symlink_metadata(&cache_path) else {
            return Ok(Some(meta));
        };
        if md.is_symlink() {
            return Err(invalid(format!("{} is a symlink", cache_path.display())));
        }
        let body = std::fs::read(&cache_path)?;
        let cache: WorkspaceCache = serde_json::from_slice(&body).map_err(|e| {
            invalid(format!(
                "host workspace cache {} is corrupt: {e}",
                cache_path.display()
            ))
        })?;
        meta.inode_origins = cache.inode_origins;
        meta.fingerprints = cache.fingerprints;
    }
    Ok(Some(meta))
}

/// Split a vpath into safe components: absolute, no NUL, no empty/`.`/`..`
/// components, and never the reserved metadata component.
fn vpath_components(vpath: &[u8]) -> io::Result<Vec<Vec<u8>>> {
    let bad = |why: &str| {
        invalid(format!(
            "unsafe vpath {:?}: {why}",
            String::from_utf8_lossy(vpath)
        ))
    };
    if vpath.first() != Some(&b'/') {
        return Err(bad("not absolute"));
    }
    if vpath.contains(&0) {
        return Err(bad("NUL byte"));
    }
    let mut comps = Vec::new();
    for comp in vpath[1..].split(|&b| b == b'/') {
        if comp.is_empty() || comp == b"." || comp == b".." {
            return Err(bad("empty, '.', or '..' component"));
        }
        if comp == RESERVED_COMPONENT {
            return Err(bad("reserved metadata component"));
        }
        comps.push(comp.to_vec());
    }
    Ok(comps)
}

/// Host path for validated components, refusing to descend through symlinks:
/// every component below the root is lstat'd; a symlinked intermediate is a
/// loud error (a tree entry must never be written through a directory
/// symlink — that is how writes leave the workspace). Missing parents are
/// created when `create_parents`.
fn resolve_host_path(root: &Path, comps: &[Vec<u8>], create_parents: bool) -> io::Result<PathBuf> {
    let mut cur = root.to_path_buf();
    for comp in &comps[..comps.len().saturating_sub(1)] {
        cur.push(os_bytes(comp));
        match std::fs::symlink_metadata(&cur) {
            Ok(md) => {
                if md.is_symlink() {
                    return Err(invalid(format!(
                        "symlink escape: {} is a symlink on the path",
                        cur.display()
                    )));
                }
                if !md.is_dir() {
                    return Err(invalid(format!(
                        "{} is not a directory on the path",
                        cur.display()
                    )));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if create_parents {
                    std::fs::create_dir(&cur)?;
                }
            }
            Err(e) => return Err(e),
        }
    }
    if let Some(comp) = comps.last() {
        cur.push(os_bytes(comp));
    }
    Ok(cur)
}

/// Remove whatever sits at `path`: dirs recursively, files and symlinks
/// themselves (never following).
fn remove_host(path: &Path, md: &std::fs::Metadata) -> io::Result<()> {
    if md.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Clear anything at `path` that would collide with a file write: dirs and
/// symlinks are removed, existing regular files are kept (truncate-write).
/// Prepare `path` for a blob write. `Ok(Some(md))` means an existing
/// non-dir, non-symlink file is kept and will be truncated in place (its xattrs
/// may carry stale names, and its bytes may already be the entry's);
/// `Ok(None)` means the destination is fresh.
fn prepare_file_dest(path: &Path) -> io::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(md) => {
            if md.is_dir() {
                std::fs::remove_dir_all(path)?;
                Ok(None)
            } else if md.is_symlink() {
                std::fs::remove_file(path)?;
                Ok(None)
            } else {
                Ok(Some(md))
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Remove anything at `path` (dirs recursively, symlinks themselves).
fn clear_dest(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(md) => remove_host(path, &md),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|e| invalid(format!("path {} has a NUL byte: {e}", path.display())))
}

/// Preserve the entry's ownership. An `lchown` that fails with EPERM only
/// passes when the file already carries exactly the target ids (the
/// unprivileged no-op); anything else would silently lose the recorded
/// owner, so it is loud.
fn chown_verifying(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let c = cstring(path)?;
    let rc = unsafe { libc::lchown(c.as_ptr(), uid, gid) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EPERM) {
        let cur = std::fs::symlink_metadata(path)?;
        if cur.uid() == uid && cur.gid() == gid {
            return Ok(());
        }
        return Err(io::Error::new(
            err.kind(),
            format!(
                "cannot preserve ownership {uid}:{gid} on {} (currently {}:{}): {err}",
                path.display(),
                cur.uid(),
                cur.gid()
            ),
        ));
    }
    Err(err)
}

/// Preserve one xattr. A failed `lsetxattr` only passes when the on-disk
/// value already equals the entry's exactly (verified by re-reading it);
/// anything else is metadata loss — loud, with both errnos in the message.
fn set_xattr_verifying(
    path: &Path,
    cpath: &CString,
    cname: &CString,
    name: &[u8],
    value: &[u8],
) -> io::Result<()> {
    let rc = unsafe {
        libc::lsetxattr(
            cpath.as_ptr(),
            cname.as_ptr(),
            value.as_ptr() as *const libc::c_void,
            value.len(),
            0,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    let probe = sized_xattr_bytes(|buf, len| unsafe {
        libc::lgetxattr(cpath.as_ptr(), cname.as_ptr(), buf as *mut _, len)
    });
    match probe {
        Ok(actual) if actual.as_slice() == value => Ok(()),
        probe => Err(io::Error::new(
            err.kind(),
            format!(
                "setxattr {:?} on {} failed: {err} (on-disk value {:?}, wanted {} bytes)",
                String::from_utf8_lossy(name),
                path.display(),
                probe,
                value.len()
            ),
        )),
    }
}

/// Apply an entry's guest-visible xattrs with `lsetxattr` (never follows
/// symlinks). Reserved `agentvfs.*` names are internal markers — mtime rides
/// `utimensat` below, the rest are runtime state — and never reach disk.
fn apply_xattrs_verifying(path: &Path, block: &AttrsBlock, sweep: bool) -> io::Result<()> {
    let cpath = cstring(path)?;
    let mut wanted = BTreeSet::new();
    // One read of the current set serves both the stale sweep and the
    // already-correct skip; a destination this pass created has none.
    let current: Vec<(Vec<u8>, Vec<u8>)> = if sweep {
        read_xattrs(path)?
    } else {
        Vec::new()
    };
    for (name, value) in &block.xattrs {
        if name.starts_with(RESERVED_XATTR_PREFIX) {
            continue;
        }
        wanted.insert(name.as_slice());
        if current
            .iter()
            .any(|(have, have_value)| have.as_slice() == name.as_slice() && have_value == value)
        {
            continue;
        }
        let cname = CString::new(name.as_slice())
            .map_err(|e| invalid(format!("xattr name with NUL byte: {e}")))?;
        set_xattr_verifying(path, &cpath, &cname, name, value)?;
    }
    for (name, _) in &current {
        if wanted.contains(name.as_slice()) {
            continue;
        }
        let cname = CString::new(name.as_slice())
            .map_err(|e| invalid(format!("xattr name with NUL byte: {e}")))?;
        if unsafe { libc::lremovexattr(cpath.as_ptr(), cname.as_ptr()) } != 0 {
            return Err(io::Error::new(
                io::Error::last_os_error().kind(),
                format!(
                    "remove stale xattr {:?} on {} failed",
                    String::from_utf8_lossy(name),
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Strict decode of the reserved mtime record; a malformed payload is a loud
/// error rather than silently lost metadata.
fn decode_entry_mtime(block: &AttrsBlock) -> io::Result<Option<(i64, u32)>> {
    let Some((_, v)) = block
        .xattrs
        .iter()
        .find(|(n, _)| n.as_slice() == XATTR_MTIME)
    else {
        return Ok(None);
    };
    if v.len() != 12 {
        return Err(invalid(format!(
            "reserved mtime record is {} bytes, expected 12",
            v.len()
        )));
    }
    let (sec, nsec) = (v[..8].try_into(), v[8..12].try_into());
    match (sec, nsec) {
        (Ok(sec), Ok(nsec)) => Ok(Some((i64::from_le_bytes(sec), u32::from_le_bytes(nsec)))),
        _ => Err(invalid(
            "reserved mtime record payload truncated".to_string(),
        )),
    }
}

fn set_mtime_libc(path: &Path, sec: i64, nsec: u32) -> io::Result<()> {
    let times = [
        libc::timespec {
            tv_sec: sec,
            tv_nsec: nsec as libc::c_long,
        },
        libc::timespec {
            tv_sec: sec,
            tv_nsec: nsec as libc::c_long,
        },
    ];
    let c = cstring(path)?;
    let rc = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Per-operation attrs-block memo. Attrs blocks are immutable
/// content-addressed objects, so one decode serves every read of the same hash
/// inside a single materialize (pre-check, write pass, metadata apply).
struct AttrsMemo(HashMap<Hash, AttrsBlock>);

impl AttrsMemo {
    fn new() -> Self {
        Self(HashMap::new())
    }

    fn block(&mut self, store: &ObjectStore, h: &Hash) -> io::Result<AttrsBlock> {
        if let Some(block) = self.0.get(h) {
            return Ok(block.clone());
        }
        let block = read_attrs_block(store, h).map_err(map_cas)?;
        self.0.insert(*h, block.clone());
        Ok(block)
    }

    fn inode_id(&mut self, store: &ObjectStore, entry: &Entry) -> io::Result<Option<Hash>> {
        let Some(attrs_h) = entry.attrs else {
            return Ok(None);
        };
        Ok(self.block(store, &attrs_h)?.inode_id)
    }
}

/// Mode/ownership/xattrs/mtime for one materialized entry. Linux symlink
/// modes are not settable (no lchmod) and are skipped; mtime goes last so no
/// earlier write bumps it.
fn apply_entry_metadata(
    store: &ObjectStore,
    path: &Path,
    entry: &Entry,
    is_symlink: bool,
    memo: &mut AttrsMemo,
    sweep: bool,
    current: Option<StatSnapshot>,
) -> io::Result<()> {
    // `current` is the pre-existing stat of a destination this pass left
    // untouched (content already correct), so every metadata call that would
    // be a no-op is skipped. `None` means the destination was written or
    // created here and every field must be applied.
    if current
        .map(|stat| (stat.uid, stat.gid) != (entry.uid, entry.gid))
        .unwrap_or(true)
    {
        chown_verifying(path, entry.uid, entry.gid)?;
    }
    if !is_symlink {
        let mode = entry.mode & 0o7777;
        if current
            .map(|stat| stat.mode & 0o7777 != mode)
            .unwrap_or(true)
        {
            std::fs::set_permissions(path, PermissionsExt::from_mode(mode))?;
        }
    }
    let block = match entry.attrs {
        Some(h) => memo.block(store, &h)?,
        None => AttrsBlock {
            xattrs: vec![],
            device: None,
            inode_id: None,
        },
    };
    apply_xattrs_verifying(path, &block, sweep)?;
    if let Some((sec, nsec)) = decode_entry_mtime(&block)? {
        if current
            .map(|stat| stat.mtime_sec != sec || stat.mtime_nsec != nsec as i64)
            .unwrap_or(true)
        {
            set_mtime_libc(path, sec, nsec)?;
        }
    }
    Ok(())
}

/// Semantic validation of the full entry set, run before any host mutation:
/// vpath safety, special files, never-materialized entries, object
/// readability, file entries as ancestors, and on-disk symlinks on any
/// target chain. Malicious/structural input can therefore never leave
/// earlier writes behind; the write pass only fails on ordinary IO.
fn precheck_materialize(
    store: &ObjectStore,
    root: &Path,
    entries: &BTreeMap<Vec<u8>, Entry>,
    memo: &mut AttrsMemo,
) -> io::Result<()> {
    let mut kinds: BTreeMap<Vec<u8>, EntryKind> = BTreeMap::new();
    for (vpath, entry) in entries {
        let comps = vpath_components(vpath)?;
        match entry.kind {
            EntryKind::Tree => {}
            EntryKind::Blob | EntryKind::Symlink => {
                if entry.hash.is_zero() {
                    return Err(invalid(format!(
                        "entry {} was never materialized (ZERO_HASH); \
                         harvest it or write its content first",
                        String::from_utf8_lossy(vpath)
                    )));
                }
                // Readability gate only: opening validates the index entry
                // and the record framing without pulling the whole body,
                // which the write pass reads once anyway.
                store.open_blob(&entry.hash).map_err(map_cas)?;
                memo.inode_id(store, entry)?;
            }
            EntryKind::Deleted => {
                return Err(invalid(format!(
                    "tombstone at {} cannot be materialized",
                    String::from_utf8_lossy(vpath)
                )));
            }
            EntryKind::Device | EntryKind::Fifo => {
                return Err(invalid(format!(
                    "special file ({:?}) at {} cannot round-trip a plain \
                     directory workspace",
                    entry.kind,
                    String::from_utf8_lossy(vpath)
                )));
            }
            EntryKind::Socket => {
                if !entry.hash.is_zero() {
                    return Err(invalid(format!(
                        "socket entry {} unexpectedly carries blob content",
                        String::from_utf8_lossy(vpath)
                    )));
                }
            }
        }
        // A file (blob/symlink) entry must never be an ancestor of another
        // entry: the write pass would have to write THROUGH it. Byte order
        // sorts parents before children, so the map already holds every
        // recorded ancestor of this vpath.
        let mut ancestor = b"/".to_vec();
        for comp in &comps[..comps.len().saturating_sub(1)] {
            if ancestor.len() > 1 {
                ancestor.push(b'/');
            }
            ancestor.extend_from_slice(comp);
            if let Some(kind) = kinds.get(&ancestor) {
                if *kind != EntryKind::Tree {
                    return Err(invalid(format!(
                        "file entry {} is an ancestor of {}",
                        String::from_utf8_lossy(&ancestor),
                        String::from_utf8_lossy(vpath)
                    )));
                }
            }
        }
        kinds.insert(vpath.clone(), entry.kind);
    }

    // Current disk structure: no target chain may run through a symlink
    // that sits below the root right now. Non-dir intermediates are fine
    // (the removal/write passes replace them); this check exists so a
    // malicious or stale symlink can never become a write path.
    for vpath in entries.keys() {
        let comps = vpath_components(vpath)?;
        let mut cur = root.to_path_buf();
        for comp in &comps[..comps.len().saturating_sub(1)] {
            cur.push(os_bytes(comp));
            match std::fs::symlink_metadata(&cur) {
                Ok(md) if md.is_symlink() => {
                    return Err(invalid(format!(
                        "symlink escape: {} is a symlink on the path to {}",
                        cur.display(),
                        String::from_utf8_lossy(vpath)
                    )));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// Sync the directory to `entries` (the merged live view): remove everything
/// the tree does not name, then upsert every entry. The caller has already
/// run [`precheck_materialize`] — this pass only fails on ordinary IO, and
/// may leave partial state (not transactional).
fn inode_origins_from_disk(
    root: &Path,
    store: &ObjectStore,
    entries: &BTreeMap<Vec<u8>, Entry>,
) -> io::Result<Vec<InodeOrigin>> {
    let mut origins = Vec::new();
    for (vpath, host, is_dir) in scan_disk_paths(root)? {
        if is_dir {
            continue;
        }
        let Some(entry) = entries.get(&vpath) else {
            continue;
        };
        let Some(inode_id) = read_inode_id(store, entry).map_err(map_cas)? else {
            continue;
        };
        let metadata = std::fs::symlink_metadata(&host)?;
        origins.push(InodeOrigin {
            dev: metadata.dev(),
            ino: metadata.ino(),
            inode_id,
        });
    }
    origins.sort_by_key(|origin| (origin.dev, origin.ino, origin.inode_id));
    Ok(origins)
}

/// The fields of a pre-existing destination's stat that decide whether a
/// metadata call would be a no-op.
#[derive(Clone, Copy)]
struct StatSnapshot {
    uid: u32,
    gid: u32,
    mode: u32,
    mtime_sec: i64,
    mtime_nsec: i64,
}

impl From<&std::fs::Metadata> for StatSnapshot {
    fn from(md: &std::fs::Metadata) -> Self {
        Self {
            uid: md.uid(),
            gid: md.gid(),
            mode: md.mode(),
            mtime_sec: md.mtime(),
            mtime_nsec: md.mtime_nsec(),
        }
    }
}

/// One path the write pass materialized, with the tree entry it carries and
/// the entry's inode id (None for directories and unlinked entries).
struct Materialized {
    vpath: Vec<u8>,
    host: PathBuf,
    entry: Entry,
    inode_id: Option<Hash>,
}

fn materialize_tree(
    root: &Path,
    store: &ObjectStore,
    entries: &BTreeMap<Vec<u8>, Entry>,
    memo: &mut AttrsMemo,
    fingerprints: &HashMap<&[u8], &HostFingerprint>,
) -> io::Result<Vec<Materialized>> {
    let disk = scan_disk_paths(root)?;
    let wanted: BTreeSet<&[u8]> = entries.keys().map(|p| p.as_slice()).collect();

    // Stale files/symlinks first, then stale dirs deepest-first. A stale dir
    // that still holds a wanted path (only reachable through an incoherent
    // overlay) is left in place — the write pass needs it as a parent.
    let mut stale_dirs = Vec::new();
    for (vpath, path, is_dir) in &disk {
        if wanted.contains(vpath.as_slice()) {
            continue;
        }
        if *is_dir {
            stale_dirs.push((vpath.clone(), path.clone()));
        } else {
            std::fs::remove_file(path)?;
        }
    }
    stale_dirs.sort_by(|a, b| b.0.cmp(&a.0));
    for (vpath, path) in &stale_dirs {
        let mut prefix = vpath.clone();
        prefix.push(b'/');
        let subtree_wanted = entries.keys().any(|k| k.starts_with(prefix.as_slice()));
        if subtree_wanted {
            continue;
        }
        std::fs::remove_dir(path)?;
    }

    // Entries sharing an inode id materialize as real hardlinks (first
    // sighting carries the content), so the on-disk group survives a
    // re-harvest.
    let mut link_first: HashMap<Hash, PathBuf> = HashMap::new();
    let mut dir_meta: Vec<(PathBuf, Entry, bool)> = Vec::new();
    let mut written: Vec<Materialized> = Vec::with_capacity(entries.len());

    for (vpath, entry) in entries {
        let comps = vpath_components(vpath)?;
        let host = resolve_host_path(root, &comps, true)?;
        match entry.kind {
            EntryKind::Tree => {
                let need = match std::fs::symlink_metadata(&host) {
                    Ok(md) => {
                        if !md.is_dir() {
                            remove_host(&host, &md)?;
                            true
                        } else {
                            false
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => true,
                    Err(e) => return Err(e),
                };
                if need {
                    std::fs::create_dir(&host)?;
                }
                dir_meta.push((host.clone(), *entry, !need));
                written.push(Materialized {
                    vpath: vpath.clone(),
                    host,
                    entry: *entry,
                    inode_id: None,
                });
            }
            EntryKind::Blob | EntryKind::Symlink => {
                let id = memo.inode_id(store, entry)?;
                let sweep;
                let current;
                if entry.kind == EntryKind::Blob {
                    if let Some(first) = id.and_then(|id| link_first.get(&id)) {
                        clear_dest(&host)?;
                        std::fs::hard_link(first, &host)?;
                        apply_entry_metadata(store, &host, entry, false, memo, false, None)?;
                        written.push(Materialized {
                            vpath: vpath.clone(),
                            host,
                            entry: *entry,
                            inode_id: id,
                        });
                        continue;
                    }
                    let kept = prepare_file_dest(&host)?;
                    // An existing regular file that already holds the entry's
                    // bytes needs neither the store read nor the rewrite; only
                    // the metadata pass still runs.
                    let already = match &kept {
                        Some(md) if md.is_file() => {
                            let cached = fingerprints.get(vpath.as_slice()).is_some_and(|fp| {
                                ScanStat::from_metadata(md).entry_matches_fingerprint(entry, fp)
                            });
                            if cached {
                                true
                            } else {
                                #[cfg(test)]
                                MATERIALIZE_CONTENT_READS.with(|calls| calls.set(calls.get() + 1));
                                let content = std::fs::read(&host)?;
                                blob_stream_hash(content.len(), &content) == entry.hash
                            }
                        }
                        _ => false,
                    };
                    if !already {
                        let content = store.read_blob(&entry.hash).map_err(map_cas)?;
                        std::fs::write(&host, &content)?;
                    }
                    if let Some(id) = id {
                        link_first.insert(id, host.clone());
                    }
                    sweep = kept.is_some();
                    // The pre-existing stat is only still accurate when the
                    // bytes were left alone.
                    current = if already {
                        kept.as_ref().map(StatSnapshot::from)
                    } else {
                        None
                    };
                } else {
                    let target = store.read_blob(&entry.hash).map_err(map_cas)?;
                    clear_dest(&host)?;
                    std::os::unix::fs::symlink(os_bytes(&target), &host)?;
                    sweep = false;
                    current = None;
                }
                apply_entry_metadata(
                    store,
                    &host,
                    entry,
                    entry.kind == EntryKind::Symlink,
                    memo,
                    sweep,
                    current,
                )?;
                written.push(Materialized {
                    vpath: vpath.clone(),
                    host,
                    entry: *entry,
                    inode_id: id,
                });
            }
            EntryKind::Socket => {
                let id = memo.inode_id(store, entry)?;
                clear_dest(&host)?;
                drop(std::os::unix::net::UnixListener::bind(&host)?);
                apply_entry_metadata(store, &host, entry, false, memo, false, None)?;
                written.push(Materialized {
                    vpath: vpath.clone(),
                    host,
                    entry: *entry,
                    inode_id: id,
                });
            }
            // The pre-check rejects these before any mutation; this arm is
            // belt-and-suspenders for direct callers of materialize_tree.
            EntryKind::Deleted | EntryKind::Device | EntryKind::Fifo => {
                return Err(invalid(format!(
                    "entry of kind {:?} at {} cannot be materialized",
                    entry.kind,
                    String::from_utf8_lossy(vpath)
                )));
            }
        }
    }

    // Dir metadata last, deepest-first: children writes would otherwise bump
    // the dir mtime after a restrictive mode could block them outright.
    for (host, entry, sweep) in dir_meta.iter().rev() {
        apply_entry_metadata(store, host, entry, false, memo, *sweep, None)?;
    }
    Ok(written)
}

/// Worker count for the apply-time host revalidation:
/// `AGENTVFS_HARVEST_VALIDATE_THREADS`, valid 1..=32, default 8. Any other
/// value — unparsable, zero, negative, out of range, non-UTF-8 — silently
/// falls back to 8.
fn harvest_threads_from_env() -> usize {
    const DEFAULT_THREADS: usize = 8;
    const MAX_THREADS: usize = 32;
    match std::env::var_os("AGENTVFS_HARVEST_VALIDATE_THREADS") {
        None => DEFAULT_THREADS,
        Some(raw) => raw
            .to_str()
            .and_then(|raw| raw.parse::<usize>().ok())
            .filter(|count| (1..=MAX_THREADS).contains(count))
            .unwrap_or(DEFAULT_THREADS),
    }
}

/// One path's apply-time revalidation: exactly the read set the sequential
/// loop performed (vpath_components → resolve_host_path → symlink_metadata)
/// and the full ScanStat comparison, with hash/attrs carried from `expected`
/// (store-side identity; a disk write cannot move them). Any deviation is
/// WouldBlock so the caller retries the harvest.
fn validate_scan_stat(root: &Path, path: &[u8], expected: &ScanStat) -> io::Result<()> {
    let components = vpath_components(path)?;
    let host_path = resolve_host_path(root, &components, false)?;
    let metadata = std::fs::symlink_metadata(&host_path).map_err(|error| {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "agentvfs: host path {:?} changed during harvest: {error}; retry",
                String::from_utf8_lossy(path)
            ),
        )
    })?;
    let mut actual = ScanStat::from_metadata(&metadata);
    actual.hash = expected.hash;
    actual.attrs = expected.attrs;
    if actual != *expected {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "agentvfs: host path {:?} changed during harvest; retry",
                String::from_utf8_lossy(path)
            ),
        ));
    }
    Ok(())
}

/// Apply-time host revalidation of every scanned path, under the repository
/// control lock and before any overlay mutation: every path recorded at scan
/// time is `lstat`-re-checked (see [`validate_scan_stat`]). The checks touch
/// only the filesystem — no tree/store interaction — so for large scans they
/// fan out over `AGENTVFS_HARVEST_VALIDATE_THREADS` workers via
/// `std::thread::scope`; small inputs (and an explicit `1`) take the plain
/// sequential loop. Every path is validated even after a chunk hits an error
/// (no early exit leaves a worker unjoined), all workers are joined before
/// the result is examined, and the FIRST error in the stats' vpath order is
/// returned — deterministically, the same error the sequential loop produced.
fn validate_scan_stats(root: &Path, stats: &BTreeMap<Vec<u8>, ScanStat>) -> io::Result<()> {
    /// Spawning costs more than a handful of stats; below this the
    /// sequential loop wins.
    const SEQUENTIAL_MIN_PATHS: usize = 32;
    let threads = harvest_threads_from_env();
    if threads == 1 || stats.len() < SEQUENTIAL_MIN_PATHS {
        for (path, expected) in stats {
            validate_scan_stat(root, path, expected)?;
        }
        return Ok(());
    }
    let items: Vec<(&Vec<u8>, &ScanStat)> = stats.iter().collect();
    let chunk_len = items.len().div_ceil(threads);
    let chunk_results = std::thread::scope(|scope| {
        items
            .chunks(chunk_len)
            .map(|chunk| {
                scope.spawn(move || {
                    let mut first = None;
                    for (path, expected) in chunk {
                        if let Err(error) = validate_scan_stat(root, path, expected) {
                            if first.is_none() {
                                first = Some(error);
                            }
                        }
                    }
                    match first {
                        Some(error) => Err(error),
                        None => Ok(()),
                    }
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| {
                // A panicking worker becomes an error instead of unwinding
                // through the scope while the control lock is held.
                handle.join().unwrap_or_else(|_| {
                    Err(invalid("agentvfs: harvest revalidation worker panicked".to_string()))
                })
            })
            .collect::<Vec<_>>()
    });
    // Chunks tile the vpath-ordered map contiguously, so the first failing
    // chunk holds the first error in path order — same as sequential.
    for result in chunk_results {
        result?;
    }
    Ok(())
}

/// dev/ino reuse after remove+recreate must not become a hardlink identity.
/// Preserve same-path inodes, links whose origin still exists, and new-path
/// renames (including edits). Existing-path replacements with a changed ctime
/// and a vanished origin take a new identity instead of aliasing the old group.
fn reusable_inode_origin(
    fingerprints: &OriginFingerprints,
    present: &BTreeSet<Vec<u8>>,
    current_inodes: &BTreeMap<Vec<u8>, (u64, u64)>,
    previous_entries: &BTreeMap<Vec<u8>, Entry>,
    item: &Scanned,
) -> bool {
    if let Some(fingerprint) = fingerprints.by_path.get(&item.vpath) {
        if fingerprint.dev == item.dev && fingerprint.ino == item.ino {
            return true;
        }
    }
    fingerprints
        .by_inode
        .get(&(item.dev, item.ino))
        .into_iter()
        .flatten()
        .filter_map(|path| fingerprints.by_path.get(path))
        .any(|fingerprint| {
        let key = (fingerprint.dev, fingerprint.ino);
        if key != (item.dev, item.ino) {
            return false;
        }
        if present.contains(&fingerprint.path) {
            return current_inodes.get(&fingerprint.path) == Some(&key);
        }
        !previous_entries.contains_key(&item.vpath)
            || (fingerprint.ctime_sec == item.ctime_sec
                && fingerprint.ctime_nsec == item.ctime_nsec)
    })
}

fn previous_inode_id(
    snapshot: &HarvestSnapshot,
    present: &BTreeSet<Vec<u8>>,
    current_inodes: &BTreeMap<Vec<u8>, (u64, u64)>,
    origins: &HashMap<(u64, u64), Hash>,
    item: &Scanned,
) -> Option<Hash> {
    if reusable_inode_origin(
        &snapshot.origin_fingerprints,
        present,
        current_inodes,
        &snapshot.entries,
        item,
    ) {
        origins.get(&(item.dev, item.ino)).copied()
    } else {
        None
    }
}

/// Harvest-side walk: every entry lstat'd (symlinks never followed, so a
/// directory symlink is recorded but never descended — the harvest cannot
/// leave the root through it). Socket nodes keep their kind and metadata but
/// no listener state; other special files are rejected loudly. When `fingerprints`
/// (from the last successful apply) matches the current lstat on every field
/// AND `entries` still holds exactly the tree entry recorded with that
/// fingerprint, the file read / symlink read / xattr reads are skipped and
/// `Scanned::cached` lets [`HarvestSnapshot`]'s consumer reuse the recorded
/// entry; the O(N) lstat itself always runs.
fn scan_levels(
    mut level: Vec<(Vec<u8>, PathBuf)>,
    fingerprints: &HashMap<Vec<u8>, HostFingerprint>,
    entries: &BTreeMap<Vec<u8>, Entry>,
    watch: Option<&DirtyWatch>,
) -> io::Result<Vec<Scanned>> {
    let mut out = Vec::new();
    while !level.is_empty() {
        // Listing a directory is cheap and stays sequential; the per-entry
        // work below — the lstat, the fingerprint comparison and, on a miss,
        // the content and xattr reads — is what the walk spends its time on,
        // so it is spread over the harvest's worker budget. The result is
        // sorted by vpath by the caller, so the level order is free.
        let mut work: Vec<(Vec<u8>, PathBuf)> = Vec::new();
        for (vpath, host) in &level {
            // The watch goes in BEFORE the listing: a change after this
            // point must produce an event, so the apply can tell that the
            // directory moved under the scan.
            if let Some(watch) = watch {
                watch.watch_dir(vpath, host);
            }
            for entry in host.read_dir()? {
                let entry = entry?;
                let name = entry.file_name();
                let name_b = name.as_bytes();
                if name_b == RESERVED_COMPONENT {
                    continue;
                }
                let mut child_v = vpath.clone();
                if vpath != b"/" {
                    child_v.push(b'/');
                }
                child_v.extend_from_slice(name_b);
                work.push((child_v, entry.path()));
            }
        }
        #[cfg(test)]
        count_scanned(work.len());
        let scanned = scan_entries(&work, fingerprints, entries)?;
        level = Vec::new();
        for ((vpath, host), item) in work.into_iter().zip(scanned) {
            if item.kind == EntryKind::Tree {
                level.push((vpath, host));
            }
            out.push(item);
        }
    }
    Ok(out)
}

/// The per-entry half of the walk: every `(vpath, host)` pair in order,
/// over the harvest's worker budget when the level is big enough.
fn scan_entries(
    work: &[(Vec<u8>, PathBuf)],
    fingerprints: &HashMap<Vec<u8>, HostFingerprint>,
    entries: &BTreeMap<Vec<u8>, Entry>,
) -> io::Result<Vec<Scanned>> {
    /// Spawning costs more than a handful of stats; below this the
    /// sequential loop wins.
    const SEQUENTIAL_MIN_PATHS: usize = 32;
    let threads = harvest_threads_from_env();
    if threads == 1 || work.len() < SEQUENTIAL_MIN_PATHS {
        return work
            .iter()
            .map(|(vpath, host)| scan_one_entry(vpath.clone(), host, fingerprints, entries))
            .collect();
    }
    let chunk_len = work.len().div_ceil(threads);
    let chunk_results = std::thread::scope(|scope| {
        work.chunks(chunk_len)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|(vpath, host)| {
                            scan_one_entry(vpath.clone(), host, fingerprints, entries)
                        })
                        .collect::<io::Result<Vec<Scanned>>>()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| {
                // A panicking worker becomes an error instead of unwinding
                // through the scope.
                handle.join().unwrap_or_else(|_| {
                    Err(invalid(
                        "agentvfs: harvest scan worker panicked".to_string(),
                    ))
                })
            })
            .collect::<Vec<_>>()
    });
    let mut out = Vec::with_capacity(work.len());
    for result in chunk_results {
        out.extend(result?);
    }
    Ok(out)
}

/// One path: lstat, reuse decision, and — on a miss — xattrs and content.
/// Symlinks are never followed.
fn scan_one_entry(
    vpath: Vec<u8>,
    host: &Path,
    fingerprints: &HashMap<Vec<u8>, HostFingerprint>,
    entries: &BTreeMap<Vec<u8>, Entry>,
) -> io::Result<Scanned> {
    let st = std::fs::symlink_metadata(host)?;
    let type_bits = st.mode() & 0o170000;
    let kind = match type_bits {
        0o040000 => EntryKind::Tree,
        0o100000 => EntryKind::Blob,
        0o120000 => EntryKind::Symlink,
        0o140000 => EntryKind::Socket,
        _ => {
            return Err(invalid(format!(
                "host workspace harvest: unsupported special file at {} ({})",
                host.display(),
                match type_bits {
                    0o020000 => "character device",
                    0o060000 => "block device",
                    0o010000 => "fifo",
                    0o140000 => "socket",
                    _ => "unknown type",
                }
            )));
        }
    };
    let stat = ScanStat::from_metadata(&st);
    // Reuse requires the entry to be present, live, of the same kind, and
    // still the exact entry the fingerprint was recorded with — a stat-only
    // match with no usable entry would fabricate a zero-length blob from the
    // skipped read.
    let cached = fingerprints.get(&vpath).is_some_and(|fp| {
        entries
            .get(&vpath)
            .is_some_and(|entry| entry.kind == kind && stat.entry_matches_fingerprint(entry, fp))
    });
    let mut scanned = Scanned {
        vpath,
        kind,
        mode: stat.mode,
        uid: stat.uid,
        gid: stat.gid,
        dev: stat.dev,
        ino: stat.ino,
        nlink: stat.nlink,
        size: stat.size,
        xattrs: Vec::new(),
        mtime_sec: stat.mtime_sec,
        mtime_nsec: stat.mtime_nsec,
        ctime_sec: stat.ctime_sec,
        ctime_nsec: stat.ctime_nsec,
        content: Vec::new(),
        stream_hash: ZERO_HASH,
        cached,
    };
    if !cached {
        scanned.xattrs = read_xattrs(host)?;
    }
    match kind {
        EntryKind::Blob => {
            if !cached {
                scanned.content = std::fs::read(host)?;
                scanned.stream_hash = blob_stream_hash(scanned.content.len(), &scanned.content);
            }
        }
        EntryKind::Symlink => {
            if !cached {
                scanned.content = std::fs::read_link(host)?.as_os_str().as_bytes().to_vec();
                scanned.stream_hash = blob_stream_hash(scanned.content.len(), &scanned.content);
            }
        }
        _ => {}
    }
    Ok(scanned)
}

/// Materialize-side walk: relative paths only (kind, host path), metadata
/// dirs skipped, symlinks recorded without descending.
/// Whether `path` lies strictly below the directory `prefix`.
fn is_below(path: &[u8], prefix: &[u8]) -> bool {
    path.len() > prefix.len() && path.starts_with(prefix) && path[prefix.len()] == b'/'
}

/// One clean path, rebuilt from the stat its last apply recorded. The
/// watcher says nothing touched the path since, so this is the same item a
/// cache-hit lstat would have produced.
fn synthesize_scanned(fingerprint: &HostFingerprint, entry: &Entry) -> Scanned {
    Scanned {
        vpath: fingerprint.path.clone(),
        kind: entry.kind,
        mode: fingerprint.mode,
        uid: fingerprint.uid,
        gid: fingerprint.gid,
        dev: fingerprint.dev,
        ino: fingerprint.ino,
        nlink: fingerprint.nlink,
        size: fingerprint.size,
        xattrs: Vec::new(),
        mtime_sec: fingerprint.mtime_sec,
        mtime_nsec: fingerprint.mtime_nsec,
        ctime_sec: fingerprint.ctime_sec,
        ctime_nsec: fingerprint.ctime_nsec,
        content: Vec::new(),
        stream_hash: ZERO_HASH,
        cached: true,
    }
}

/// The incremental scan: lstat exactly the dirty paths (walking the whole
/// subtree of a directory that appeared or changed kind) and synthesize
/// every other path from its recorded fingerprint. Returns the full item
/// list — so the consumer is the full walk's — and the paths that were
/// really lstat'd.
fn scan_dirty(
    snapshot: &HarvestSnapshot,
    dirty: &BTreeSet<Vec<u8>>,
) -> io::Result<(Vec<Scanned>, BTreeSet<Vec<u8>>)> {
    let watch = snapshot.watch.as_deref();
    let mut out = Vec::new();
    let mut scanned_paths = BTreeSet::new();
    // Prefixes whose recorded descendants must not be synthesized: the
    // directory is gone, or is no longer a directory.
    let mut dropped: Vec<Vec<u8>> = Vec::new();
    let mut walked: Vec<Vec<u8>> = Vec::new();
    for vpath in dirty {
        if vpath.as_slice() == b"/.agentvfs" || is_below(vpath, b"/.agentvfs") {
            // The reserved metadata directory is never harvested (the full
            // walk skips it when listing); its events are noise.
            continue;
        }
        if walked.iter().any(|prefix| is_below(vpath, prefix)) {
            // Already covered by an ancestor's subtree walk.
            scanned_paths.insert(vpath.clone());
            continue;
        }
        let comps = vpath_components(vpath)?;
        let host = resolve_host_path(&snapshot.root, &comps, false)?;
        let known = snapshot.entries.get(vpath).map(|entry| entry.kind);
        match std::fs::symlink_metadata(&host) {
            Ok(md) if md.is_dir() => {
                if known != Some(EntryKind::Tree) {
                    // A directory that appeared (or replaced a file):
                    // nothing below it was watched, so walk it whole.
                    if let Some(watch) = watch {
                        watch.watch_dir(vpath, &host);
                    }
                    let sub = scan_levels(
                        vec![(vpath.clone(), host.clone())],
                        &snapshot.fingerprints,
                        &snapshot.entries,
                        watch,
                    )?;
                    scanned_paths.extend(sub.iter().map(|item| item.vpath.clone()));
                    #[cfg(test)]
                    count_scanned(sub.len());
                    out.extend(sub);
                    walked.push(vpath.clone());
                }
                #[cfg(test)]
                count_scanned(1);
                out.push(scan_one_entry(
                    vpath.clone(),
                    &host,
                    &snapshot.fingerprints,
                    &snapshot.entries,
                )?);
            }
            Ok(_) => {
                if known == Some(EntryKind::Tree) {
                    dropped.push(vpath.clone());
                    if let Some(watch) = watch {
                        watch.unwatch_prefix(vpath);
                    }
                }
                #[cfg(test)]
                count_scanned(1);
                out.push(scan_one_entry(
                    vpath.clone(),
                    &host,
                    &snapshot.fingerprints,
                    &snapshot.entries,
                )?);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                dropped.push(vpath.clone());
                // A directory moved out of the tree keeps its watch on the
                // inode: drop it, or its events would name a path that is
                // no longer here.
                if let Some(watch) = watch {
                    watch.unwatch_prefix(vpath);
                }
            }
            Err(error) => return Err(error),
        }
        scanned_paths.insert(vpath.clone());
    }
    for (path, fingerprint) in &snapshot.fingerprints {
        if dirty.contains(path)
            || walked.iter().any(|prefix| is_below(path, prefix))
            || dropped.iter().any(|prefix| is_below(path, prefix))
        {
            continue;
        }
        let Some(entry) = snapshot.entries.get(path) else {
            continue;
        };
        out.push(synthesize_scanned(fingerprint, entry));
    }
    Ok((out, scanned_paths))
}

fn scan_disk_paths(root: &Path) -> io::Result<Vec<(Vec<u8>, PathBuf, bool)>> {
    let mut out = Vec::new();
    let mut queue: VecDeque<(Vec<u8>, PathBuf)> = VecDeque::new();
    queue.push_back((b"/".to_vec(), root.to_path_buf()));
    while let Some((vpath, host)) = queue.pop_front() {
        for entry in host.read_dir()? {
            let entry = entry?;
            let name = entry.file_name();
            if name.as_bytes() == RESERVED_COMPONENT {
                continue;
            }
            let mut child_v = vpath.clone();
            if vpath != b"/" {
                child_v.push(b'/');
            }
            child_v.extend_from_slice(name.as_bytes());
            let child_host = entry.path();
            let st = std::fs::symlink_metadata(&child_host)?;
            let is_dir = st.is_dir();
            if is_dir {
                queue.push_back((child_v.clone(), child_host.clone()));
            }
            out.push((child_v, child_host, is_dir));
        }
    }
    Ok(out)
}

fn baseline_fingerprints(
    root: &Path,
    entries: &BTreeMap<Vec<u8>, Entry>,
    origins: &HashMap<(u64, u64), Hash>,
    store: &ObjectStore,
) -> io::Result<HashMap<Vec<u8>, HostFingerprint>> {
    let mut disk = HashMap::new();
    for (vpath, host, _) in scan_disk_paths(root)? {
        let stat = ScanStat::from_metadata(&std::fs::symlink_metadata(&host)?);
        disk.insert((stat.dev, stat.ino), (vpath, stat));
    }
    let mut old_inodes: HashMap<Hash, Vec<(&Vec<u8>, &Entry)>> = HashMap::new();
    for (vpath, entry) in entries {
        if let Some(inode_id) = read_inode_id(store, entry).map_err(map_cas)? {
            old_inodes.entry(inode_id).or_default().push((vpath, entry));
        }
    }
    let mut result = HashMap::new();
    for (key, (disk_path, stat)) in disk {
        let Some(inode_id) = origins.get(&key) else {
            continue;
        };
        let old_entries = old_inodes.get(inode_id);
        let current_entry = entries.get(&disk_path);
        let identities: Vec<(&Vec<u8>, &Entry)> = match old_entries {
            Some(group) if group.iter().any(|(path, _)| **path == disk_path) => {
                vec![(&disk_path, current_entry.expect("origin path must have a tree entry"))]
            }
            Some(group) => group.clone(),
            None => match current_entry {
                Some(entry) => vec![(&disk_path, entry)],
                None => continue,
            },
        };
        for (path, entry) in identities {
            let mut fingerprint = stat.fingerprint(path.clone());
            fingerprint.hash = entry.hash;
            fingerprint.attrs = entry.attrs;
            result.insert(path.clone(), fingerprint);
        }
    }
    Ok(result)
}

fn blob_stream_hash(len: usize, content: &[u8]) -> Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"blob");
    hasher.update(&(len as u64).to_le_bytes());
    hasher.update(content);
    Hash(*hasher.finalize().as_bytes())
}

/// Build the tree entry for one scanned item, writing the store only when
/// the merged view does not already carry exactly this content/metadata:
/// content is hashed first (pure), attrs encoded (pure), and both objects
/// are written only on a real change. mtime rides the reserved
/// `agentvfs.mtime` record, so an mtime-only touch still merges.
fn build_scanned_entry(
    store: &ObjectStore,
    item: &Scanned,
    existing: Option<Entry>,
    previous_inode_id: Option<Hash>,
) -> io::Result<(Entry, Hash)> {
    // A cached item reached this function only when its recorded entry
    // vanished or changed kind between scan_directory's reuse decision and
    // here — which cannot happen (both read the same snapshot maps). The
    // reads were skipped, so the content is absent: refuse loudly rather
    // than fabricate a zero-length blob.
    if item.cached && !matches!(item.kind, EntryKind::Tree | EntryKind::Socket) {
        return Err(invalid(format!(
            "agentvfs: harvest cache hit at {} has no entry to reuse; \
             refusing to build from a skipped read",
            String::from_utf8_lossy(&item.vpath)
        )));
    }
    let hash = match item.kind {
        EntryKind::Tree => ZERO_HASH,
        EntryKind::Blob | EntryKind::Symlink => {
            if existing.is_some_and(|e| e.kind == item.kind && e.hash == item.stream_hash) {
                item.stream_hash
            } else {
                store.write_blob(&item.content).map_err(map_cas)?
            }
        }
        EntryKind::Socket => ZERO_HASH,
        _ => {
            return Err(invalid(format!(
                "special file at {} cannot be harvested",
                String::from_utf8_lossy(&item.vpath)
            )));
        }
    };
    let id = match item.kind {
        EntryKind::Tree => derive_dir_inode_id(&item.vpath),
        _ => previous_inode_id.unwrap_or_else(|| derive_inode_id(&hash, &item.vpath)),
    };
    let mut block = AttrsBlock {
        xattrs: item.xattrs.clone(),
        device: None,
        inode_id: Some(id),
    };
    // A group marker recorded by an earlier harvest (partner outside this
    // tree, or a member whose sibling was removed) must survive the merge.
    let mut recorded_mtime: Option<(i64, u32)> = None;
    if let Some(prev) = existing.and_then(|e| e.attrs) {
        let prev = read_attrs_block(store, &prev).map_err(map_cas)?;
        if attrs_shared(&prev) && !attrs_shared(&block) {
            block.xattrs.push((XATTR_SHARED.to_vec(), vec![]));
        }
        recorded_mtime = decode_entry_mtime(&prev)?;
    }
    // The reserved mtime record follows the file's stat mtime only when the
    // content changed or nothing was recorded yet. An mtime-only drift — a
    // concurrent write, a touch, an NFS timestamp wobble — must not mint a
    // new attrs object for content the store already holds: the attrs block
    // is content-addressed, so every workspace that materializes the same
    // tree would otherwise pay a fresh block per file per distinct mtime
    // (measured at 32,897 blocks for 403 identities in one 128-source run).
    // A directory has no content of its own, so its metadata never counts as
    // a content change here.
    let content_changed = match item.kind {
        EntryKind::Tree => false,
        _ => existing.is_none_or(|e| e.kind != item.kind || e.hash != hash),
    };
    match (content_changed, recorded_mtime) {
        (false, Some((sec, nsec))) => set_attrs_mtime(&mut block, sec, nsec),
        _ => set_attrs_mtime(&mut block, item.mtime_sec, item.mtime_nsec),
    }
    let encoded = encode_attrs_block(&block).map_err(map_cas)?;
    let mut attrs_hash = object_hash(b"attrs", &encoded);
    if existing.and_then(|e| e.attrs) != Some(attrs_hash) {
        attrs_hash = store.write_attrs(&encoded).map_err(map_cas)?;
    }
    // A dir's stored hash is derived at serialize time (ZERO_HASH on the
    // delta, the real subtree hash after a commit rebuild); when the dir
    // metadata is unchanged the existing hash is carried so the candidate
    // compares equal and the base entry stays untouched.
    let hash = match item.kind {
        EntryKind::Tree => match existing {
            Some(e)
                if e.kind == EntryKind::Tree
                    && e.mode == item.mode
                    && e.uid == item.uid
                    && e.gid == item.gid
                    && e.attrs == Some(attrs_hash) =>
            {
                e.hash
            }
            _ => hash,
        },
        _ => hash,
    };
    Ok((
        Entry {
            kind: item.kind,
            hash,
            mode: item.mode,
            uid: item.uid,
            gid: item.gid,
            attrs: Some(attrs_hash),
        },
        id,
    ))
}

/// Raw libc xattr read (llistxattr + lgetxattr, never following symlinks).
/// Reserved `agentvfs.*` names are internal markers and are filtered; an
/// xattr that vanishes mid-read (ENODATA) is skipped.
fn read_xattrs(path: &Path) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let cpath = cstring(path)?;
    let list = sized_xattr_bytes(|buf, len| unsafe {
        libc::llistxattr(cpath.as_ptr(), buf as *mut _, len)
    })?;
    let mut out = Vec::new();
    for name in list.split(|&b| b == 0) {
        if name.is_empty() || name.starts_with(RESERVED_XATTR_PREFIX) {
            continue;
        }
        let cname =
            CString::new(name).map_err(|e| invalid(format!("xattr name with NUL byte: {e}")))?;
        let value = sized_xattr_bytes(|buf, len| unsafe {
            libc::lgetxattr(cpath.as_ptr(), cname.as_ptr(), buf as *mut _, len)
        })?;
        out.push((name.to_vec(), value));
    }
    Ok(out)
}

/// Probe the size, read the bytes, retry on ERANGE when the inode's metadata
/// grows between the two calls; ENODATA (xattr vanished) reads as empty.
fn sized_xattr_bytes(f: impl Fn(*mut u8, usize) -> isize) -> io::Result<Vec<u8>> {
    for _ in 0..XATTR_RETRY_LIMIT {
        let size = f(std::ptr::null_mut(), 0);
        if size < 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ERANGE) => continue,
                Some(libc::ENODATA) => return Ok(Vec::new()),
                _ => return Err(err),
            }
        }
        if size == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; size as usize];
        let got = f(buf.as_mut_ptr(), size as usize);
        if got < 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ERANGE) => continue,
                Some(libc::ENODATA) => return Ok(Vec::new()),
                _ => return Err(err),
            }
        }
        if got as usize > size as usize {
            return Err(io::Error::other("xattr read outgrew its buffer"));
        }
        buf.truncate(got as usize);
        return Ok(buf);
    }
    Err(io::Error::other("xattr size probe retry limit exhausted"))
}

// ---------------------------------------------------------------------------
// WorkspaceSession adapter: the host directory surface
// ---------------------------------------------------------------------------

/// [`crate::workspace_session::WorkspaceSession`] over a
/// [`HostWorkspace`]. The directory is the editing surface: `prepare`
/// harvests it first (module docs), `adopt` re-verifies the directory
/// against the published tree and never discards edits, and `status`
/// harvests and says so (a host status that claims cleanliness without
/// scanning the directory would be a lie).
///
/// Lock order: session mutex → repository control. No other path takes the
/// session mutex, so the ordering is safe.
pub struct HostSession {
    hw: std::sync::Mutex<HostWorkspace>,
    session_id: String,
}

impl HostSession {
    pub fn new(hw: HostWorkspace, session_id: impl Into<String>) -> Self {
        Self {
            hw: std::sync::Mutex::new(hw),
            session_id: session_id.into(),
        }
    }

    /// Exclusive access to the wrapped host workspace.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, HostWorkspace> {
        self.hw.lock().expect("host session mutex poisoned")
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    fn serialized_view(hw: &HostWorkspace) -> io::Result<Hash> {
        crate::tree_serialize::serialize_working_tree_v2(
            hw.ws.tree(),
            hw.ws.store(),
            &mut Vec::new(),
            None,
        )
        .map_err(map_cas)
    }

    /// The branch head's tree, or `None` for an unborn branch.
    fn head_root(hw: &HostWorkspace) -> io::Result<Option<Hash>> {
        match hw.head()? {
            Some(head) => Ok(Some(hw.ws.store().tree_root_for_ref(&head).map_err(map_cas)?)),
            None => Ok(None),
        }
    }

    /// Whether the view may be harvested right now. Mirrors
    /// `ensure_current` without failing: the stale metadata flag blocks
    /// first (a directory attached stale is never trusted until an explicit
    /// refresh), then the tree base must be the current head's tree.
    fn view_current(hw: &HostWorkspace) -> io::Result<bool> {
        if hw.stale {
            return Ok(false);
        }
        Ok(hw.ws.tree().base_root() == Self::head_root(hw)?)
    }
}

impl crate::workspace_session::WorkspaceSession for HostSession {
    fn identity(&self) -> crate::workspace_session::SessionIdentity {
        let hw = self.lock();
        crate::workspace_session::SessionIdentity {
            session_id: self.session_id.clone(),
            branch: hw.ws.branch().to_string(),
            deployment: crate::workspace_session::SessionDeployment::HostDirectory,
        }
    }

    fn capabilities(&self) -> crate::workspace_session::WorkspaceSessionCapabilities {
        crate::workspace_session::WorkspaceSessionCapabilities {
            directory_harvest: true,
            mounted_view: false,
            block_capture: false,
            runtime_snapshot: false,
            dirty_scope: crate::workspace_session::DirtyScope::OverlayAndSurface,
        }
    }

    /// Harvests first and reports honestly: `surface_dirty` says whether
    /// THIS call merged surface edits into the overlay. A stale view
    /// (externally advanced branch) cannot be harvested, so the surface is
    /// reported unobservable instead of guessed.
    fn status(&self) -> io::Result<crate::workspace_session::SessionStatus> {
        use crate::workspace_session::{
            session_intents, DirtyScope, SessionDeployment, SessionIdentity, SessionStatus,
            WorkspaceSessionCapabilities,
        };
        let mut hw = self.lock();
        let store = hw.ws.repository().store_arc();
        let head = hw.head()?;
        let harvestable = Self::view_current(&hw)?;
        let (surface_dirty, tree_status) = if harvestable {
            let report = hw.harvest()?;
            (
                Some(report.upserted + report.removed > 0),
                hw.status()?.tree,
            )
        } else {
            (None, hw.status()?.tree)
        };
        let stale = hw.stale || hw.ws.tree().base_root() != Self::head_root(&hw)?;
        Ok(SessionStatus {
            identity: SessionIdentity {
                session_id: self.session_id.clone(),
                branch: hw.ws.branch().to_string(),
                deployment: SessionDeployment::HostDirectory,
            },
            head,
            overlay_dirty: !tree_status.dirty.is_empty(),
            surface_dirty,
            stale,
            active_intents: session_intents(&store, &self.session_id, hw.ws.branch())?,
            capabilities: WorkspaceSessionCapabilities {
                directory_harvest: true,
                mounted_view: false,
                block_capture: false,
                runtime_snapshot: false,
                dirty_scope: DirtyScope::OverlayAndSurface,
            },
        })
    }

    fn live_diff(&self) -> io::Result<Vec<DeltaOp>> {
        let hw = self.lock();
        hw.ws.live_diff()
    }

    fn committed_diff(&self, from: &Hash, to: &Hash) -> io::Result<Vec<DeltaOp>> {
        let hw = self.lock();
        hw.ws.committed_diff(from, to)
    }

    fn sync_surface(&self) -> io::Result<()> {
        let mut hw = self.lock();
        hw.harvest()?;
        Ok(())
    }

    /// Harvest the directory into the overlay, serialize the merged view,
    /// and durably record the intent — BEFORE any publication. Carried AVC3
    /// edit operations are part of the intent identity and land on the
    /// prepared commit.
    fn prepare_with_edit_ops(
        &self,
        provenance: &CommitProvenance,
        edit_ops: &[crate::commit::EditOp],
    ) -> io::Result<crate::session_state::PublishIntent> {
        use crate::workspace_session::{prepare_intent, PrepareInputs};
        let mut hw = self.lock();
        hw.ensure_current()?;
        hw.harvest()?;
        let repo = hw.ws.repository();
        let store = repo.store_arc();
        let _gate = repo.lock_shared();
        let _workspace = hw.ws.tree().control();
        let expected = hw.head()?;
        let expected_root = match expected {
            Some(head) => Some(store.tree_root_for_ref(&head).map_err(map_cas)?),
            None => None,
        };
        if hw.ws.tree().base_root() != expected_root {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "agentvfs: host workspace {} holds a stale working tree; \
                     refresh() first",
                    hw.root.display()
                ),
            ));
        }
        let tree = Self::serialized_view(&hw)?;
        prepare_intent(
            &store,
            PrepareInputs {
                session_id: &self.session_id,
                branch: hw.ws.branch(),
                operation_id: format!(
                    "{}:{}:{}",
                    self.session_id,
                    hw.ws.branch(),
                    crate::hash::hash_to_hex(&tree)
                ),
                base: expected,
                tree,
                provenance,
                edit_ops,
            },
        )
    }

    fn publish(
        &self,
        intent: &crate::session_state::PublishIntent,
    ) -> io::Result<crate::workspace_session::PublishOutcome> {
        let hw = self.lock();
        let _gate = hw.ws.repository().lock_shared();
        let _workspace = hw.ws.tree().control();
        crate::workspace_session::publish_intent_core(hw.ws.store(), intent)
    }

    /// Convergent adoption that never discards content: analyze the
    /// current overlay against {base, prepared tree}, rebuild the view ONLY
    /// when the rebuild is provably lossless, then harvest the directory so
    /// unharvested edits are SEEN before adoption is claimed. Extra edits
    /// survive everywhere (overlay and directory) and are reported as
    /// NeedsRecovery — never discarded, never silently re-committed.
    fn adopt(
        &self,
        outcome: &crate::workspace_session::PublishOutcome,
    ) -> io::Result<crate::workspace_session::AdoptOutcome> {
        use crate::workspace_session::{settle_superseded_published_intents, AdoptOutcome};
        let (intent, commit) = crate::workspace_session::require_published(outcome)?;
        let mut hw = self.lock();
        let store = hw.ws.repository().store_arc();
        // Recorded convergence: an earlier adopt (or the legacy commit
        // path) already settled this head.
        if hw.meta.committed_head == Some(commit) && hw.meta.materialized_head == Some(commit) {
            let _ = store.delete_publish_intent(&intent.id);
            return Ok(AdoptOutcome::AlreadyAdopted { head: commit });
        }
        let head = hw.head()?;
        let head_root = match head {
            Some(head) => Some(store.tree_root_for_ref(&head).map_err(map_cas)?),
            None => None,
        };
        if head_root != Some(intent.tree) {
            // The branch moved past this publication: adoption is moot and
            // the view is left as it stands.
            return Ok(AdoptOutcome::AlreadyAdopted { head: commit });
        }
        // Content identity first, then the lossless interrupted-restart
        // shape. Anything else is drift a rebuild would lose.
        let view_root = Self::serialized_view(&hw)?;
        let mut lossless = view_root == intent.tree;
        if !lossless {
            let view = crate::tree_delta::try_overlay_map(hw.ws.tree())?;
            lossless = crate::workspace_session::view_rebuild_is_lossless(
                &store,
                intent.base,
                intent.tree,
                &view,
            )?;
        }
        if !lossless {
            return Ok(AdoptOutcome::NeedsRecovery {
                reason: format!(
                    "agentvfs: workspace view moved past the prepared tree of intent {};                      the newer edits are preserved in the overlay — prepare again to                      publish them, or discard them explicitly",
                    crate::hash::hash_to_hex(&intent.id)
                ),
            });
        }
        // Proven lossless: land the published content as the view's base,
        // then surface the directory so edits made after prepare are seen.
        crate::tree_serialize::rebuild_working_tree(&intent.tree, &store, hw.ws.tree())
            .map_err(map_cas)?;
        hw.stale = false;
        hw.harvest()?;
        let view_root = Self::serialized_view(&hw)?;
        if view_root != intent.tree {
            return Ok(AdoptOutcome::NeedsRecovery {
                reason: format!(
                    "agentvfs: host directory holds edits beyond the prepared tree of                      intent {}; they are harvested into the overlay — prepare again to                      publish them, or discard them explicitly",
                    crate::hash::hash_to_hex(&intent.id)
                ),
            });
        }
        hw.meta.materialized_head = Some(commit);
        hw.meta.committed_head = Some(commit);
        hw.store_meta()?;
        let deleted = store.delete_publish_intent(&intent.id).map_err(map_cas)?;
        settle_superseded_published_intents(&store, &intent.session_id, &intent.branch, &intent.id)?;
        if deleted {
            Ok(AdoptOutcome::Adopted { head: commit })
        } else {
            Ok(AdoptOutcome::AlreadyAdopted { head: commit })
        }
    }

    fn recover(&self) -> io::Result<crate::workspace_session::RecoveryReport> {
        let hw = self.lock();
        let store = hw.ws.repository().store_arc();
        drop(hw);
        crate::workspace_session::session_recover(self, &store)
    }

    fn refresh_view(&self) -> io::Result<()> {
        let mut hw = self.lock();
        hw.refresh()?;
        Ok(())
    }

    fn abort(&self, intent_id: &Hash) -> io::Result<bool> {
        let hw = self.lock();
        let store = hw.ws.store();
        let intent = match store.read_publish_intent(intent_id) {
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
                    crate::hash::hash_to_hex(intent_id)
                ),
            ));
        }
        store.delete_publish_intent(intent_id).map_err(map_cas)
    }

    /// Harvest then serialize-compare: the directory content must still
    /// merge into exactly the prepared tree.
    fn prepared_content_current(
        &self,
        intent: &crate::session_state::PublishIntent,
    ) -> io::Result<bool> {
        let mut hw = self.lock();
        hw.ensure_current()?;
        hw.harvest()?;
        Ok(Self::serialized_view(&hw)? == intent.tree)
    }
}


#[cfg(test)]
mod inode_origin_tests {
    use super::*;

    fn reusable_with_current(
        fingerprints: &HashMap<Vec<u8>, HostFingerprint>,
        present: &BTreeSet<Vec<u8>>,
        current: &BTreeMap<Vec<u8>, (u64, u64)>,
        previous: &BTreeMap<Vec<u8>, Entry>,
        item: &Scanned,
    ) -> bool {
        reusable_inode_origin(
            &OriginFingerprints::new(fingerprints.clone()),
            present,
            current,
            previous,
            item,
        )
    }

    fn reusable(
        fingerprints: &HashMap<Vec<u8>, HostFingerprint>,
        present: &BTreeSet<Vec<u8>>,
        previous: &BTreeMap<Vec<u8>, Entry>,
        item: &Scanned,
    ) -> bool {
        let current = present
            .iter()
            .filter_map(|path| {
                fingerprints.get(path).map(|fingerprint| {
                    (path.clone(), (fingerprint.dev, fingerprint.ino))
                })
            })
            .collect();
        reusable_with_current(fingerprints, present, &current, previous, item)
    }

    fn fingerprint(path: &[u8], dev: u64, ino: u64, ctime: i64) -> HostFingerprint {
        HostFingerprint {
            path: path.to_vec(), dev, ino, mode: 0o100644, uid: 0, gid: 0,
            nlink: 1, size: 0, mtime_sec: 0, mtime_nsec: 0,
            ctime_sec: ctime, ctime_nsec: 0, hash: ZERO_HASH, attrs: None,
        }
    }

    fn scanned(path: &[u8], dev: u64, ino: u64, ctime: i64) -> Scanned {
        Scanned {
            vpath: path.to_vec(), kind: EntryKind::Blob, mode: 0o100644,
            uid: 0, gid: 0, dev, ino, nlink: 1, size: 0, xattrs: vec![],
            mtime_sec: 0, mtime_nsec: 0, ctime_sec: ctime, ctime_nsec: 0,
            content: vec![], stream_hash: ZERO_HASH, cached: false,
        }
    }

    #[test]
    fn reused_inode_from_a_removed_path_gets_a_new_identity() {
        let fingerprints = HashMap::from([(b"/old".to_vec(), fingerprint(b"/old", 1, 7, 4))]);
        let present = BTreeSet::new();
        let previous = BTreeMap::from([(b"/new".to_vec(), Entry {
            kind: EntryKind::Blob, hash: ZERO_HASH, mode: 0o100644,
            uid: 0, gid: 0, attrs: None,
        })]);
        assert!(!reusable(&fingerprints, &present, &previous, &scanned(b"/new", 1, 7, 5)));
        assert!(reusable(&fingerprints, &present, &BTreeMap::new(), &scanned(b"/new", 1, 7, 5)));
        let present = BTreeSet::from([b"/old".to_vec()]);
        assert!(reusable(&fingerprints, &present, &previous, &scanned(b"/new", 1, 7, 5)));
    }

    #[test]
    fn old_path_with_a_new_inode_does_not_validate_a_hardlink() {
        let fingerprints = HashMap::from([
            (b"/a".to_vec(), fingerprint(b"/a", 1, 7, 4)),
            (b"/b".to_vec(), fingerprint(b"/b", 1, 9, 4)),
        ]);
        let present = BTreeSet::from([b"/a".to_vec(), b"/b".to_vec()]);
        let current = BTreeMap::from([
            (b"/a".to_vec(), (1, 8)),
            (b"/b".to_vec(), (1, 7)),
        ]);
        let previous = BTreeMap::from([(b"/b".to_vec(), Entry {
            kind: EntryKind::Blob, hash: ZERO_HASH, mode: 0o100644,
            uid: 0, gid: 0, attrs: None,
        })]);
        assert!(!reusable_with_current(
            &fingerprints, &present, &current, &previous, &scanned(b"/b", 1, 7, 5),
        ));
    }

    #[test]
    fn same_path_and_missing_origin_have_explicit_outcomes() {
        let fingerprints = HashMap::from([(b"/same".to_vec(), fingerprint(b"/same", 1, 7, 4))]);
        assert!(reusable(&fingerprints, &BTreeSet::new(), &BTreeMap::new(), &scanned(b"/same", 1, 7, 9)));
        assert!(!reusable(&HashMap::new(), &BTreeSet::new(), &BTreeMap::new(), &scanned(b"/new", 1, 7, 4)));
    }
}

/// An unchanged harvest must neither read attrs blocks nor mark the
/// per-path cache dirty: every path's inode id is already known from the
/// recorded origins, and the recorded fingerprints still describe the
/// directory, so the multi-megabyte cache is neither rebuilt nor
/// re-serialized.
#[cfg(test)]
mod unchanged_harvest_tests {
    use super::*;
    use crate::object_store::read_seam;
    use crate::repository::Repository;
    use std::sync::Arc;

    fn seeded(tmp: &Path, files: u32) -> (Arc<Repository>, HostWorkspace) {
        let store = ObjectStore::new_pack(&tmp.join("store"));
        store.init_layout().unwrap();
        let repo = Arc::new(Repository::new(store));
        let root = tmp.join("ws");
        let mut ws = HostWorkspace::create(repo.clone(), "main", &root, None).unwrap();
        for i in 0..files {
            let dir = root.join(format!("base/dir-{}", i % 16));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("file-{i}.txt")), format!("base-{i}:")).unwrap();
        }
        ws.harvest().unwrap();
        ws.commit(&CommitProvenance::default()).unwrap();
        // The first harvest after a commit rebuilds every directory (the
        // commit turns a dir's ZERO_HASH into its real subtree hash, so the
        // recorded fingerprint no longer matches); the next one is steady
        // state, which is what these tests pin.
        ws.harvest().unwrap();
        ws.commit(&CommitProvenance::default()).unwrap();
        (repo, ws)
    }

    #[test]
    fn an_unchanged_harvest_reads_no_attrs_block() {
        let tmp = tempfile::tempdir().unwrap();
        let (_repo, mut ws) = seeded(tmp.path(), 300);

        read_seam::start_recording();
        let snapshot = ws.harvest_prepare().unwrap();
        let scan = HostWorkspace::harvest_scan(snapshot).unwrap();
        ws.harvest_apply(scan).unwrap();
        let reads = read_seam::take_object_reads();
        let attrs = reads.iter().filter(|read| read.tag == "attrs").count();
        assert_eq!(attrs, 0, "an unchanged harvest read {attrs} attrs blocks");
    }

    #[test]
    fn an_unchanged_harvest_leaves_the_cache_clean_and_a_changed_one_dirties_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (_repo, mut ws) = seeded(tmp.path(), 300);
        let root = ws.root.clone();
        let cache = root.join(META_DIR).join(CACHE_FILE);
        let bytes_before = std::fs::read(&cache).unwrap();

        // `harvest_apply_inner` is the apply without the metadata write, so
        // the flag it leaves is what decides whether the cache is rebuilt
        // and re-serialized.
        let snapshot = ws.harvest_prepare().unwrap();
        let scan = HostWorkspace::harvest_scan(snapshot).unwrap();
        ws.harvest_apply_inner(scan, None).unwrap();
        assert!(
            !ws.cache_dirty,
            "an unchanged apply must leave the cache clean"
        );
        ws.store_meta().unwrap();
        assert_eq!(std::fs::read(&cache).unwrap(), bytes_before);

        std::fs::write(root.join("base/dir-0/file-0.txt"), b"changed").unwrap();
        let snapshot = ws.harvest_prepare().unwrap();
        let scan = HostWorkspace::harvest_scan(snapshot).unwrap();
        ws.harvest_apply_inner(scan, None).unwrap();
        assert!(ws.cache_dirty, "a changed apply must mark the cache dirty");
        ws.store_meta().unwrap();
        assert!(!ws.cache_dirty, "the metadata write must clear the flag");
        assert_ne!(std::fs::read(&cache).unwrap(), bytes_before);
    }
}
