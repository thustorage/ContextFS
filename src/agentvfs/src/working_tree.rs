//! Working tree: base/delta overlay with tombstone hygiene.
//! Ports src/cas/working_tree.{h,cpp}. Path keys are raw bytes (Vec<u8>)
//! because Linux filenames are arbitrary bytes (deviation 3: byte order
//! must match the C++ std::map<std::string,_> unsigned-byte compare).
//!
//! Design (2026-07-13 mem-and-gc):
//!   base  — immutable snapshot shared across branches via Arc. May contain
//!           Deleted whiteouts (rebuilds from CAS trees keep them). Never
//!           mutated after publication.
//!   delta — this tree's private overlay. Any entry here (including
//!           Deleted) shadows the base entry for the same path.
//!
//! `base_authoritative` gates tombstone hygiene: while the bootstrap walk is
//! still filling the tree, a lookup miss falls through to the live source
//! directory, so `remove` must always leave a whiteout. Once the base is
//! authoritative (bootstrap walk folded, or rebuilt from a commit), removing
//! a path absent from both the base and live source simply erases the delta
//! entry.
//!
//! Lazy base (phase 1): the base may instead be a [`LazyBase`] — a CAS root
//! plus a shared immutable page cache and a [`BasePageSource`] that decodes
//! one tree object per page. Lookups/children walks load pages on demand
//! (delta always wins, negatives are proven by the parent page), and
//! `materialize_base` expands every page into a plain eager base. The base
//! representation lives in two `Inner` slots with an XOR invariant: exactly
//! one of `base` (eager map) and `lazy` is `Some`. Every eager publication
//! (publish_base_with_reuse_locked) retires `lazy`; `attach_lazy` retires the
//! eager map. The `try_*` APIs propagate lazy I/O errors, while the legacy
//! eager wrappers materialize on demand and retain their historical shapes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::attrs::{
    attrs_shared, derive_dir_inode_id, derive_inode_id, derive_special_inode_id, read_inode_id,
    read_shared_id, write_attrs_block, AttrsBlock, XATTR_SHARED,
};
use crate::children_index::ChildrenIndex;
use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, Hash, ZERO_HASH};
use crate::object_store::ObjectStore;
pub(crate) use crate::reuse_cache::CachePrune;
use crate::reuse_cache::ReuseCache;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum EntryKind {
    Blob = 0,
    Tree = 1,
    Symlink = 2,
    Deleted = 3,
    // v2 extended kinds (task 12). Special files carry ZERO_HASH legitimately
    // and are NOT subject to the v1 skip rule (Blob/Symlink only).
    Device = 4,
    Fifo = 5,
    Socket = 6,
}

/// `uid`/`gid`/`attrs` are v2 fields; v1 paths keep `0/0/None` (deviation 2).
///
/// Derives: the brief specified `Clone, Debug, PartialEq, Eq`. `Copy` is also
/// derived here: every field is `Copy` (`EntryKind`, `Hash`, `u32`,
/// `Option<Hash>`), the C++ `WorkingTreeEntry` is passed by value
/// everywhere, and the brief's verbatim test uses `Entry` values by value
/// twice (insert into the tree, then into the model). Without `Copy` the
/// test does not compile. See task-8 report for the full deviation note.
///
/// Serde (Phase 6): an inode-table node's `deleted_entry` snapshot rides the
/// fork state blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub kind: EntryKind,
    pub hash: Hash,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub attrs: Option<Hash>,
}

/// Ensure every live entry has a stable inode identity and mark hardlink
/// groups shared by multiple live paths. Existing identities are preserved.
pub(crate) fn ensure_working_tree_identities(
    store: &ObjectStore,
    wt: &WorkingTree,
) -> Result<usize> {
    ensure_working_tree_identities_with_memo(store, wt, &mut crate::attrs::AttrsMemo::new())
}

/// [`ensure_working_tree_identities`] through a caller-owned attrs memo: the
/// walk asks every entry for its inode id and then re-reads the same block
/// to decide whether it must be rewritten.
pub(crate) fn ensure_working_tree_identities_with_memo(
    store: &ObjectStore,
    wt: &WorkingTree,
    memo: &mut crate::attrs::AttrsMemo,
) -> Result<usize> {
    let mut entries: Vec<(Vec<u8>, Entry, Option<Hash>)> = Vec::new();
    let mut id_counts: std::collections::HashMap<Hash, usize> = std::collections::HashMap::new();
    let mut walk_err = None;
    wt.try_for_each(&mut |path, entry| {
        if walk_err.is_some() {
            return;
        }
        match memo.inode_id(store, entry) {
            Ok(id) => {
                if let Some(id) = id {
                    *id_counts.entry(id).or_insert(0) += 1;
                }
                entries.push((path.to_vec(), *entry, id));
            }
            Err(e) => walk_err = Some(e),
        }
    })?;
    if let Some(e) = walk_err {
        return Err(e);
    }
    let mut migrated = 0usize;
    for (path, entry, id) in entries {
        let id = match id {
            Some(id) => id,
            None => match entry.kind {
                EntryKind::Tree => derive_dir_inode_id(&path),
                EntryKind::Device | EntryKind::Fifo | EntryKind::Socket => {
                    derive_special_inode_id(entry.mode & libc::S_IFMT, &path)
                }
                _ => derive_inode_id(&entry.hash, &path),
            },
        };
        let shared = id_counts.get(&id).copied().unwrap_or(0) > 1;
        let mut block = match entry.attrs {
            Some(hash) => memo.block(store, &hash)?,
            None => AttrsBlock {
                xattrs: Vec::new(),
                device: None,
                inode_id: None,
            },
        };
        let needs_id = block.inode_id != Some(id);
        let needs_marker = shared && !attrs_shared(&block);
        if !needs_id && !needs_marker {
            continue;
        }
        block.inode_id = Some(id);
        if needs_marker {
            block.xattrs.push((XATTR_SHARED.to_vec(), vec![]));
        }
        let new_attrs = write_attrs_block(store, &block)?;
        wt.upsert(
            &path,
            Entry {
                attrs: Some(new_attrs),
                ..entry
            },
        );
        migrated += 1;
    }
    Ok(migrated)
}

struct Inner {
    base: Option<Arc<BTreeMap<Vec<u8>, Entry>>>,
    lazy: Option<Arc<LazyBase>>,
    /// The explicit CAS root this base was rebuilt from, if any. Set only by
    /// the rebuild publishes (set_base_with_reuse / set_base_locked_with_reuse);
    /// set_base/fold_into_base republishes carry no root identity and clear it.
    /// Serialize never touches it — `merkle_snapshot` gates on it.
    base_root: Option<Hash>,
    base_index: ChildrenIndex,
    delta: BTreeMap<Vec<u8>, Entry>,
    delta_index: ChildrenIndex,
    /// Paths known to remain present in source_root but not necessarily in
    /// base. Markers are folded away once their entries become base content.
    source_origin_paths: BTreeSet<Vec<u8>>,
    base_authoritative: bool,
    /// p111 (incremental commit): parent dir of every mutation since the
    /// last successful v2 serialize — the dirty set the serializer's
    /// clean-dir reuse consults. Over-marking is safe (it only recomputes);
    /// the invariant is that every dir whose direct child-set changed IS
    /// marked (ancestors propagate through the child-hash comparison).
    dirty_dirs: BTreeSet<Vec<u8>>,
    /// p111: dir vpath → tree object hash from the last successful v2
    /// serialize (Exactly the dirs that serialize saw, dead paths dropped).
    /// None = no reuse: never serialized, or invalidated (set_base/fold).
    last_dir_hashes: Option<Arc<ReuseCache>>,
}

/// p111: the parent vpath, matching tree_serialize's rsplit_byte('/')
/// split exactly (parent of "/a/b" = "/a"; parent of "/a" = "/").
fn parent_vpath(path: &[u8]) -> Vec<u8> {
    match path.iter().rposition(|&b| b == b'/') {
        Some(0) => b"/".to_vec(),
        Some(i) => path[..i].to_vec(),
        None => b"/".to_vec(),
    }
}

/// p111: the incremental commit's reuse context (see
/// `WorkingTree::serialize_context`). p115: only the full-walk fallback
/// (kill switch off-cache, `referenced_leaf_hashes` callers) still goes
/// through this shape; the primary v2 path extracts with
/// `serialize_dirs_context` instead.
pub(crate) struct SerializeReuse {
    /// Dirs mutated since the last successful v2 serialize.
    pub(crate) dirty: BTreeSet<Vec<u8>>,
    /// dir vpath → tree object hash from that serialize.
    pub(crate) cache: Arc<ReuseCache>,
}

/// p115 (incremental commit stage 2): one candidate dir's extraction —
/// everything the lock-free encode (`serialize_from_dirs`) needs to
/// re-encode this dir without touching the tree or its lock again.
pub(crate) struct DirExtract {
    /// Direct children in the merged (base+delta, delta-wins) view,
    /// ascending byte order. Tombstones AND never-materialized entries are
    /// included raw: the encoder applies the skip rule itself, at the same
    /// stage the full walk applies it (bucket time), so both paths hand the
    /// encoder identical input.
    pub(crate) children: Vec<(Vec<u8>, Entry)>,
    /// Whether this dir can contribute a tree object at all: a live Tree
    /// entry AT the dir path, or at least one non-skipped child. This
    /// mirrors the full walk's dir set (parents of non-skipped entries ∪
    /// live Tree paths): a non-serializable dir has no bucket there, so
    /// instead of encoding it, its stale cache key is pruned.
    pub(crate) serializable: bool,
    /// Names of children whose RAW path differs from the walk's patch join
    /// (`dir + "/" + name` — malformed paths like b"//rdX" bucket under dir
    /// as b"rdX" but live in the walk's dir map under their raw key). For
    /// these the full walk's dir_hashes lookup at the join misses and the
    /// child's hash is left as the tree carries it; the encode must do the
    /// same instead of taking the new-empty-dir fallback. Sparse: only
    /// malformed names are recorded.
    pub(crate) malformed_children: BTreeSet<Vec<u8>>,
    /// Cache keys this run makes unreachable, computed here because the
    /// emptiness scans need the tree lock. Two flavors (see `CachePrune`):
    /// a non-serializable candidate drops its OWN key (the full walk has no
    /// bucket for it, while any deeper cached dirs stay — their content is
    /// untouched, changes would have marked them dirty); an encoded
    /// candidate drops the prefix of a cached direct-child dir that is gone
    /// from its child set AND has no merged entries left below (every key
    /// under such a prefix is bucket-less in the full walk too — the prune
    /// mirrors the walk's wholesale map replacement key for key).
    pub(crate) prune_prefixes: Vec<CachePrune>,
}

/// p115: the incremental commit's extraction (the primary v2 serialize
/// path) — see `WorkingTree::serialize_dirs_context`.
pub(crate) struct SerializeDirsContext {
    /// Candidate dirs (dirty ∪ ancestors ∪ "/") with their extraction.
    pub(crate) candidates: BTreeMap<Vec<u8>, DirExtract>,
    /// The swapped-out dirty set — the failure contract hands it back via
    /// `note_serialize_failed`.
    pub(crate) dirty: BTreeSet<Vec<u8>>,
    /// Arc-clone of the reuse cache as of this extraction.
    pub(crate) cache: Arc<ReuseCache>,
}

/// The AGENTVFS_INCREMENTAL_COMMIT kill switch (opt-out while the p111
/// evidence chain is young). Shared by `serialize_context` and
/// `serialize_dirs_context` so both paths check one env contract.
fn incremental_commit_disabled() -> bool {
    std::env::var_os("AGENTVFS_INCREMENTAL_COMMIT")
        .map(|v| v == "0" || v == "off" || v == "false")
        .unwrap_or(false)
}

fn children_index_disabled() -> bool {
    // Default OFF: warm-commit savings did not outweigh the VM readdir cost.
    // =1 opts into the per-directory indexes; the reuse-cache overlay stays on.
    std::env::var_os("AGENTVFS_CHILDREN_INDEX")
        .map(|v| v == "0" || v == "off" || v == "false")
        .unwrap_or(true)
}

fn build_children_index(map: &BTreeMap<Vec<u8>, Entry>, dir: &[u8]) -> ChildrenIndex {
    let prefix = child_prefix(dir);
    let mut index = ChildrenIndex::default();
    for (path, entry) in map
        .range(prefix.clone()..)
        .take_while(|(path, _)| path.starts_with(&prefix))
    {
        let (parent, name): (&[u8], &[u8]) = match path.iter().rposition(|&b| b == b'/') {
            None => (b"/", path),
            Some(0) => (b"/", path.get(1..).unwrap_or(&[])),
            Some(i) => (
                path.get(..i).unwrap_or(&[]),
                path.get(i + 1..).unwrap_or(&[]),
            ),
        };
        if !name.is_empty() && parent == dir {
            index.insert(path, *entry);
        }
    }
    index.ensure_dir(dir);
    index
}

fn indexed_children_locked<'a>(
    inner: &'a mut Inner,
    dir: &[u8],
) -> Vec<&'a crate::children_index::ChildRecord> {
    if inner.base_index.get(dir).is_none() {
        let index = match inner.base.as_deref() {
            Some(base) => build_children_index(base, dir),
            None => {
                let mut index = ChildrenIndex::default();
                index.ensure_dir(dir);
                index
            }
        };
        inner.base_index.extend(index);
    }
    if inner.delta_index.get(dir).is_none() {
        inner
            .delta_index
            .extend(build_children_index(&inner.delta, dir));
    }
    inner.base_index.merged(dir, &inner.delta_index)
}

/// p115: the child-prefix of a dir vpath — `"/"` for the root (whose
/// children are the top-level entries), `dir + "/"` otherwise. Shared by
/// `children_of_locked_with_malformed` and the prune scans.
fn child_prefix(dir: &[u8]) -> Vec<u8> {
    if dir == b"/" {
        b"/".to_vec()
    } else {
        let mut p = dir.to_vec();
        p.push(b'/');
        p
    }
}

/// p115: the patch join the full walk computes for a child name under `dir`
/// (`"/" + name` under the root, else `dir + "/" + name`) — the key its
/// dir_hashes lookup uses. Mirrors tree_serialize's `child_vpath`.
fn child_vpath_bytes(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = child_prefix(dir);
    p.extend_from_slice(name);
    p
}

/// The rebuild build-closure's output: the base entries plus the optional
/// reborn reuse cache (None when any tree body was not v2).
pub(crate) type RebuiltBase = (BTreeMap<Vec<u8>, Entry>, Option<BTreeMap<Vec<u8>, Hash>>);

/// `merkle_snapshot`'s payload: the base's CAS root, the shared base map and
/// a private copy of the pending delta.
pub(crate) type MerkleSnapshot = (
    Hash,
    Arc<BTreeMap<Vec<u8>, Entry>>,
    BTreeMap<Vec<u8>, Entry>,
);

/// One decoded CAS tree page: name → entry, ascending byte order. Pages are
/// immutable once decoded (CAS objects are content-addressed), which is what
/// makes caching and cross-clone sharing sound.
pub(crate) type PageMap = BTreeMap<Vec<u8>, Entry>;

/// The lazy base's page loader: decodes ONE CAS tree object (`hash` → its
/// name→Entry map). Absence (`Missing`) and corruption (`Corrupt`) must come
/// back as `Err` — an empty map means "the page exists and is empty", never
/// "the page could not be read".
///
/// Lock contract: implementations are called while the WorkingTree's tree
/// lock is held (lookups walk pages under the lock), so `load_page` must not
/// re-enter the same WorkingTree or block on anything that does.
pub(crate) trait BasePageSource: Send + Sync + 'static {
    fn load_page(&self, hash: &Hash) -> std::io::Result<PageMap>;
}

/// Production [`BasePageSource`]: decodes CAS tree objects through the same
/// `load_tree_entries` path the rebuild uses (the missing/unreadable/corrupt
/// classification included), mapped to `io::Error` the way the control plane
/// maps CAS errors (`repository::map_cas`).
pub(crate) struct StorePageSource {
    store: Arc<ObjectStore>,
}

impl StorePageSource {
    pub fn new(store: Arc<ObjectStore>) -> Self {
        Self { store }
    }
}

impl BasePageSource for StorePageSource {
    fn load_page(&self, hash: &Hash) -> std::io::Result<PageMap> {
        let (_, entries) = crate::tree_serialize::load_tree_entries(&self.store, hash)
            .map_err(crate::repository::map_cas)?;
        Ok(entries.into_iter().collect())
    }
}

/// `AGENTVFS_LAZY_PAGE_CACHE_PAGES=0` removes this per-tree bound.
const DEFAULT_LAZY_PAGE_CACHE_PAGES: usize = 1024;

struct LazyPages {
    entries: HashMap<Hash, (Arc<PageMap>, u64)>,
    clock: u64,
}

/// The lazy base's shared, page-count-bounded LRU cache. Pages are immutable
/// and content-addressed, so eviction only makes a later lookup decode the
/// same object again; an Arc already returned to a lookup remains valid.
/// Failed loads are never cached. This bounds decoded-page residency between
/// eager materializations, not the eager base or the process's RSS.
struct LazyPageCache {
    pages: Mutex<LazyPages>,
    capacity: Option<usize>,
}

impl LazyPageCache {
    fn new(capacity: Option<usize>) -> Self {
        Self {
            pages: Mutex::new(LazyPages {
                entries: HashMap::new(),
                clock: 0,
            }),
            capacity,
        }
    }

    fn from_env() -> std::io::Result<Self> {
        let capacity = match std::env::var_os("AGENTVFS_LAZY_PAGE_CACHE_PAGES") {
            Some(value) => {
                let text = value.to_string_lossy().into_owned();
                let parsed = text.parse::<usize>().map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "agentvfs: AGENTVFS_LAZY_PAGE_CACHE_PAGES must be a nonnegative integer, got '{text}'"
                        ),
                    )
                })?;
                (parsed != 0).then_some(parsed)
            }
            None => Some(DEFAULT_LAZY_PAGE_CACHE_PAGES),
        };
        Ok(Self::new(capacity))
    }

    fn next_stamp(pages: &mut LazyPages) -> u64 {
        pages.clock = pages.clock.saturating_add(1);
        pages.clock
    }

    fn insert(&self, hash: Hash, decoded: Arc<PageMap>) -> Arc<PageMap> {
        let mut pages = self.pages.lock().expect("lazy page cache poisoned");
        let stamp = Self::next_stamp(&mut pages);
        if let Some((page, last_use)) = pages.entries.get_mut(&hash) {
            *last_use = stamp;
            return Arc::clone(page);
        }
        if self
            .capacity
            .is_some_and(|capacity| pages.entries.len() >= capacity)
        {
            let oldest = pages
                .entries
                .iter()
                .min_by_key(|(_, (_, last_use))| *last_use)
                .map(|(hash, _)| *hash);
            if let Some(oldest) = oldest {
                pages.entries.remove(&oldest);
            }
        }
        pages.entries.insert(hash, (Arc::clone(&decoded), stamp));
        decoded
    }

    /// Decode outside the cache lock; concurrent decodes collapse on insert.
    /// Eviction and insertion share one lock hold, so readers never observe a
    /// cache above its configured page capacity.
    fn page(&self, source: &dyn BasePageSource, hash: &Hash) -> std::io::Result<Arc<PageMap>> {
        {
            let mut pages = self.pages.lock().expect("lazy page cache poisoned");
            let stamp = Self::next_stamp(&mut pages);
            if let Some((page, last_use)) = pages.entries.get_mut(hash) {
                *last_use = stamp;
                return Ok(Arc::clone(page));
            }
        }
        let decoded = Arc::new(source.load_page(hash)?);
        Ok(self.insert(*hash, decoded))
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.pages
            .lock()
            .expect("lazy page cache poisoned")
            .entries
            .len()
    }
}

/// The lazy base representation: the CAS root this base stands for, the
/// shared page cache, and the page source that decodes pages. Never mutated
/// after `attach_lazy` installs it; `materialize_base` replaces the whole
/// descriptor with an eager base.
#[derive(Clone)]
struct LazyBase {
    root: Hash,
    pages: Arc<LazyPageCache>,
    source: Arc<dyn BasePageSource>,
}

impl LazyBase {
    fn page(&self, hash: &Hash) -> std::io::Result<Arc<PageMap>> {
        self.pages.page(self.source.as_ref(), hash)
    }

    /// Fallible base lookup along `path`: load the root page, descend one
    /// page per Tree component, answer from the final page. Every `Ok(None)`
    /// is proven by a parent page (name absent, or a non-Tree component
    /// blocks the descent) — a failed page load is `Err`, never `None`.
    fn lookup(&self, path: &[u8]) -> std::io::Result<Option<Entry>> {
        let mut page = self.page(&self.root)?;
        let components = split_vpath_components(path);
        let last = components.len().saturating_sub(1);
        for (index, name) in components.iter().enumerate() {
            let Some(entry) = page.get(*name) else {
                return Ok(None);
            };
            if index == last {
                return Ok(Some(*entry));
            }
            if entry.kind != EntryKind::Tree {
                // A non-directory blocks the descent; the deeper path cannot
                // exist in the base (proven by this page).
                return Ok(None);
            }
            page = self.page(&entry.hash)?;
        }
        // `path` split to zero components: the root itself, which is the
        // tree, not an entry in it.
        Ok(None)
    }

    /// The page holding `dir`'s direct children: the root page for `b"/"`,
    /// otherwise the page reached by walking `dir`'s components (the dir
    /// entry itself must be a live Tree). `Ok(None)` = `dir` does not exist,
    /// or is not a Tree, in the base — the caller still merges delta
    /// children. A failed page load on the way is `Err`.
    fn resolve_dir_page(&self, dir: &[u8]) -> std::io::Result<Option<Arc<PageMap>>> {
        if dir == b"/" {
            return Ok(Some(self.page(&self.root)?));
        }
        let components = split_vpath_components(dir);
        if components.is_empty() {
            return Ok(None);
        }
        let last = components.len() - 1;
        let mut page = self.page(&self.root)?;
        for (index, name) in components.iter().enumerate() {
            let Some(entry) = page.get(*name) else {
                return Ok(None);
            };
            if index == last {
                return Ok(if entry.kind == EntryKind::Tree {
                    Some(self.page(&entry.hash)?)
                } else {
                    None
                });
            }
            if entry.kind != EntryKind::Tree {
                return Ok(None);
            }
            page = self.page(&entry.hash)?;
        }
        Ok(None)
    }
}

/// `"/a/b/c"` → `["a", "b", "c"]`; `"/"` splits to zero components (the
/// leading slash carries no name). Components are NOT validated here — a
/// malformed path simply misses in the pages, matching the eager map-lookup
/// behavior for the same input.
fn split_vpath_components(path: &[u8]) -> Vec<&[u8]> {
    path.strip_prefix(b"/")
        .unwrap_or(path)
        .split(|&byte| byte == b'/')
        .filter(|component| !component.is_empty())
        .collect()
}

/// The vpath join under `dir` (`tree_serialize`'s `child_vpath`).
fn join_vpath(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = child_prefix(dir);
    p.extend_from_slice(name);
    p
}

/// Direct children of `dir` in one sorted map: the bucket-step split
/// (`rsplit` at the last slash, parent == `dir`, non-empty name) with the
/// tombstones included raw. Shared by the eager-base and delta sides of
/// `children_lazy`.
fn map_direct_children(map: &BTreeMap<Vec<u8>, Entry>, dir: &[u8]) -> BTreeMap<Vec<u8>, Entry> {
    let prefix = child_prefix(dir);
    let mut out = BTreeMap::new();
    for (path, entry) in map
        .range(prefix.clone()..)
        .take_while(|(path, _)| path.starts_with(&prefix))
    {
        let (parent, name): (&[u8], &[u8]) = match path.iter().rposition(|&b| b == b'/') {
            None => (b"/", path),
            Some(0) => (b"/", path.get(1..).unwrap_or(&[])),
            Some(i) => (
                path.get(..i).unwrap_or(&[]),
                path.get(i + 1..).unwrap_or(&[]),
            ),
        };
        if !name.is_empty() && parent == dir {
            out.insert(name.to_vec(), *entry);
        }
    }
    out
}

pub struct WorkingTree {
    inner: Mutex<Inner>,
    /// Per-workspace control: serializes this tree's commit-side work
    /// (harvest apply, serialize, publish, rebuild) against itself while
    /// other workspaces proceed in parallel under the repository's shared
    /// control gate. Order: repository control -> this -> `inner`.
    control: Mutex<()>,
}

impl WorkingTree {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                base: None,
                lazy: None,
                base_root: None,
                base_index: ChildrenIndex::default(),
                delta: BTreeMap::new(),
                delta_index: ChildrenIndex::default(),
                source_origin_paths: BTreeSet::new(),
                base_authoritative: false,
                dirty_dirs: BTreeSet::new(),
                last_dir_hashes: None,
            }),
            control: Mutex::new(()),
        }
    }

    /// The per-workspace control lock (see the field docs for the order).
    pub(crate) fn control(&self) -> std::sync::MutexGuard<'_, ()> {
        self.control
            .lock()
            .expect("working tree control poisoned")
    }

    pub(crate) fn attach_lazy(
        &self,
        root: Hash,
        source: Arc<dyn BasePageSource>,
    ) -> std::io::Result<()> {
        self.attach_lazy_with_cache(root, source, LazyPageCache::from_env()?)
    }

    pub(crate) fn attach_lazy_locked(
        &self,
        root: Hash,
        source: Arc<dyn BasePageSource>,
    ) -> std::io::Result<()> {
        let _control = self.control();
        self.attach_lazy(root, source)
    }

    fn attach_lazy_with_cache(
        &self,
        root: Hash,
        source: Arc<dyn BasePageSource>,
        cache: LazyPageCache,
    ) -> std::io::Result<()> {
        let root_page = source.load_page(&root)?;
        cache.insert(root, Arc::new(root_page));
        let lazy = Arc::new(LazyBase {
            root,
            pages: Arc::new(cache),
            source,
        });
        let mut inner = self.lock();
        inner.base = None;
        inner.lazy = Some(lazy);
        inner.base_root = Some(root);
        inner.base_index = ChildrenIndex::default();
        inner.delta.clear();
        inner.delta_index.clear();
        inner.source_origin_paths.clear();
        inner.base_authoritative = true;
        inner.dirty_dirs.clear();
        inner.last_dir_hashes = None;
        Ok(())
    }

    #[cfg(test)]
    fn attach_lazy_with_capacity(
        &self,
        root: Hash,
        source: Arc<dyn BasePageSource>,
        capacity: usize,
    ) -> std::io::Result<()> {
        assert!(capacity > 0);
        self.attach_lazy_with_cache(root, source, LazyPageCache::new(Some(capacity)))
    }

    pub(crate) fn lookup_lazy(&self, path: &[u8]) -> std::io::Result<Option<Entry>> {
        let inner = self.lock();
        if let Some(entry) = inner.delta.get(path) {
            return Ok(Some(*entry));
        }
        if let Some(base) = &inner.base {
            return Ok(base.get(path).copied());
        }
        match &inner.lazy {
            Some(lazy) => lazy.lookup(path),
            None => Ok(None),
        }
    }

    pub(crate) fn children_lazy(&self, dir: &[u8]) -> std::io::Result<BTreeMap<Vec<u8>, Entry>> {
        let inner = self.lock();
        let mut children = if let Some(base) = &inner.base {
            map_direct_children(base, dir)
        } else if let Some(lazy) = &inner.lazy {
            match lazy.resolve_dir_page(dir)? {
                Some(page) => (*page).clone(),
                None => BTreeMap::new(),
            }
        } else {
            BTreeMap::new()
        };
        for (name, entry) in map_direct_children(&inner.delta, dir) {
            children.insert(name, entry);
        }
        Ok(children)
    }

    fn materialize_page(
        lazy: &LazyBase,
        hash: Hash,
        prefix: Vec<u8>,
        map: &mut BTreeMap<Vec<u8>, Entry>,
        visiting: &mut BTreeSet<Hash>,
    ) -> std::io::Result<()> {
        if !visiting.insert(hash) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("lazy base contains a tree cycle at {}", hash_to_hex(&hash)),
            ));
        }
        let page = lazy.page(&hash)?;
        for (name, entry) in page.iter() {
            let path = join_vpath(&prefix, name);
            map.insert(path.clone(), *entry);
            if entry.kind == EntryKind::Tree && entry.hash != ZERO_HASH {
                Self::materialize_page(lazy, entry.hash, path, map, visiting)?;
            }
        }
        visiting.remove(&hash);
        Ok(())
    }

    pub(crate) fn materialize_base(&self) -> std::io::Result<()> {
        let lazy = {
            let inner = self.lock();
            if inner.base.is_some() {
                return Ok(());
            }
            match &inner.lazy {
                Some(lazy) => lazy.clone(),
                None => return Ok(()),
            }
        };
        let mut map = BTreeMap::new();
        let mut visiting = BTreeSet::new();
        Self::materialize_page(&lazy, lazy.root, b"/".to_vec(), &mut map, &mut visiting)?;
        let mut inner = self.lock();
        if inner.base.is_some() {
            return Ok(());
        }
        if !Arc::ptr_eq(inner.lazy.as_ref().expect("lazy base must remain"), &lazy) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "lazy base changed during materialization; retry",
            ));
        }
        inner.base = Some(Arc::new(map));
        inner.lazy = None;
        inner.base_index = ChildrenIndex::default();
        Ok(())
    }

    /// p111: mark `path`'s parent dir mutated (the incremental commit's
    /// dirty-set hook). Cheap insurance: over-marking only recomputes.
    fn mark_dirty_locked(inner: &mut Inner, path: &[u8]) {
        if inner.last_dir_hashes.is_some() {
            inner.dirty_dirs.insert(parent_vpath(path));
        }
    }

    fn delta_insert_locked(inner: &mut Inner, path: Vec<u8>, entry: Entry) {
        let parent = parent_vpath(&path);
        if inner.delta_index.contains(&parent) {
            inner.delta_index.insert(&path, entry);
        }
        inner.delta.insert(path, entry);
    }

    fn delta_remove_locked(inner: &mut Inner, path: &[u8]) {
        let parent = parent_vpath(path);
        if inner.delta_index.contains(&parent) {
            inner.delta_index.remove(path);
        }
        inner.delta.remove(path);
    }

    fn lookup_raw_locked(inner: &Inner, path: &[u8]) -> Option<Entry> {
        // Delta fast path (spec rider 1): skip the probe when the overlay is
        // empty so the common post-freeze lookup pays one map find.
        if !inner.delta.is_empty() {
            if let Some(e) = inner.delta.get(path) {
                return Some(*e);
            }
        }
        if let Some(base) = inner.base.as_ref() {
            if let Some(e) = base.get(path) {
                return Some(*e);
            }
        }
        None
    }

    pub fn try_lookup(&self, path: &[u8]) -> std::io::Result<Option<Entry>> {
        Ok(match self.lookup_lazy(path)? {
            Some(entry) if entry.kind != EntryKind::Deleted => Some(entry),
            _ => None,
        })
    }

    /// Visible lookup: a Deleted entry (whiteout) is treated as absent.
    pub fn lookup(&self, path: &[u8]) -> Option<Entry> {
        self.try_lookup(path).expect("lazy base lookup failed")
    }

    pub fn try_lookup_raw(&self, path: &[u8]) -> std::io::Result<Option<Entry>> {
        self.lookup_lazy(path)
    }

    /// Raw lookup, whiteouts included.
    pub fn lookup_raw(&self, path: &[u8]) -> Option<Entry> {
        self.try_lookup_raw(path).expect("lazy base lookup failed")
    }

    /// Mirrors C++ `insert`: writes to the delta overlay.
    pub fn upsert(&self, path: &[u8], entry: Entry) {
        let mut inner = self.lock();
        Self::delta_insert_locked(&mut inner, path.to_vec(), entry);
        Self::mark_dirty_locked(&mut inner, path);
    }

    /// Records that the live source directory still contains this path. The
    /// marker survives overlay updates so a later unlink/rename leaves a
    /// whiteout even when the path was discovered after base publication.
    /// Only retains the marker when already authoritative (pre-authority
    /// removes always tombstone, so the marker is redundant there).
    pub fn insert_source(&self, path: &[u8], entry: Entry) {
        let mut inner = self.lock();
        Self::delta_insert_locked(&mut inner, path.to_vec(), entry);
        if inner.base_authoritative {
            inner.source_origin_paths.insert(path.to_vec());
        }
        Self::mark_dirty_locked(&mut inner, path);
    }

    pub fn try_remove(&self, path: &[u8]) -> std::io::Result<()> {
        self.materialize_base()?;
        let mut inner = self.lock();
        Self::remove_locked(&mut inner, path);
        Ok(())
    }

    pub fn remove(&self, path: &[u8]) {
        self.try_remove(path)
            .expect("lazy base materialization failed");
    }

    /// Tombstone hygiene (working_tree.cpp:47-63): once the base is
    /// authoritative, a path absent from both the base and live source
    /// needs no whiteout. Source-origin markers cover paths lazily
    /// discovered after the base was published.
    fn remove_locked(inner: &mut Inner, path: &[u8]) {
        if inner.base_authoritative {
            let in_base = inner
                .base
                .as_ref()
                .and_then(|b| b.get(path))
                .map(|e| e.kind != EntryKind::Deleted)
                .unwrap_or(false);
            if !in_base && !inner.source_origin_paths.contains(path) {
                Self::delta_remove_locked(inner, path);
                Self::mark_dirty_locked(inner, path);
                return;
            }
        }
        Self::delta_insert_locked(
            inner,
            path.to_vec(),
            Entry {
                kind: EntryKind::Deleted,
                hash: ZERO_HASH,
                mode: 0,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
        Self::mark_dirty_locked(inner, path);
    }

    fn rename_entry_locked(inner: &mut Inner, from: &[u8], to: &[u8]) {
        let Some(entry) = Self::lookup_raw_locked(inner, from) else {
            return;
        };
        Self::remove_locked(inner, from);
        if entry.kind == EntryKind::Deleted {
            // Moving a whiteout: route the destination through remove_locked
            // so a non-base path is hygienically erased (no spurious
            // tombstone) while a base path still receives its whiteout.
            // Mirrors rename_dir.
            Self::remove_locked(inner, to);
        } else {
            Self::delta_insert_locked(inner, to.to_vec(), entry);
            Self::mark_dirty_locked(inner, to);
        }
    }

    /// C++-parity rename for v1 entries, which carry no hardlink identity.
    /// Call [`Self::rename_entry_with_store`] for v2 trees where two distinct
    /// paths may name the same inode.
    pub fn rename_entry(&self, from: &[u8], to: &[u8]) {
        let mut inner = self.lock();
        Self::rename_entry_locked(&mut inner, from, to);
    }

    /// Hardlink-aware rename. POSIX requires renaming one existing hardlink
    /// over another name for the same inode to succeed without removing either
    /// path. Link identity lives in the attrs object, so the store is required;
    /// content or metadata equality alone is not sufficient because two
    /// independent files may be byte-identical.
    ///
    /// Missing or corrupt attrs are returned before any tree mutation.
    pub fn rename_entry_with_store(
        &self,
        store: &ObjectStore,
        from: &[u8],
        to: &[u8],
    ) -> Result<()> {
        if from == to {
            return Ok(());
        }

        let mut inner = self.lock();
        let Some(source) = Self::lookup_raw_locked(&inner, from) else {
            return Ok(());
        };

        if source.kind != EntryKind::Deleted {
            if let Some(destination) = Self::lookup_raw_locked(&inner, to) {
                if destination.kind != EntryKind::Deleted {
                    if let Some(source_id) = read_inode_id(store, &source)? {
                        if read_inode_id(store, &destination)? == Some(source_id) {
                            return Ok(());
                        }
                    }
                }
            }
        }

        Self::rename_entry_locked(&mut inner, from, to);
        Ok(())
    }

    pub fn try_rename_dir(&self, from: &[u8], to: &[u8]) -> std::io::Result<()> {
        self.materialize_base()?;
        let mut inner = self.lock();
        let mut scan = from.to_vec();
        if !scan.is_empty() && *scan.last().unwrap() != b'/' {
            scan.push(b'/');
        }

        // Collect the merged raw view under the prefix (delta wins), matching
        // the C++ to_move semantics (Deleted entries move too).
        let mut to_move: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
        if let Some(base) = inner.base.as_ref() {
            for (path, entry) in base.range(scan.clone()..) {
                if !path.starts_with(&scan) {
                    break;
                }
                to_move.insert(path.clone(), *entry);
            }
        }
        for (path, entry) in inner.delta.range(scan.clone()..) {
            if !path.starts_with(&scan) {
                break;
            }
            to_move.insert(path.clone(), *entry);
        }
        // The directory entry itself (no trailing slash) is matched exactly.
        if let Some(dir_e) = Self::lookup_raw_locked(&inner, from) {
            to_move.insert(from.to_vec(), dir_e);
        }

        for (path, entry) in to_move {
            Self::remove_locked(&mut inner, &path);
            let new_path: Vec<u8> = if path == from {
                to.to_vec()
            } else {
                // new_prefix + path.substr(old_prefix.size())
                let mut np = to.to_vec();
                np.extend_from_slice(&path[from.len()..]);
                np
            };
            if entry.kind == EntryKind::Deleted {
                // Moving a whiteout: it only matters if the destination path
                // exists in an authoritative base; remove_locked applies the
                // same hygiene decision for us.
                Self::remove_locked(&mut inner, &new_path);
            } else {
                Self::mark_dirty_locked(&mut inner, &new_path);
                Self::delta_insert_locked(&mut inner, new_path, entry);
            }
        }
        Ok(())
    }

    pub fn rename_dir(&self, from: &[u8], to: &[u8]) {
        self.try_rename_dir(from, to)
            .expect("lazy base materialization failed");
    }

    /// Two-pointer merge over the sorted key-ascending iterators `bit`/`dit`.
    /// Delta wins on equal keys; both iterators are consumed to exhaustion.
    fn merged_walk<'a>(
        mut bit: impl Iterator<Item = (&'a Vec<u8>, &'a Entry)>,
        mut dit: impl Iterator<Item = (&'a Vec<u8>, &'a Entry)>,
        f: &mut dyn FnMut(&[u8], &Entry),
    ) {
        let mut bcur = bit.next();
        let mut dcur = dit.next();
        while bcur.is_some() || dcur.is_some() {
            match (bcur, dcur) {
                (Some((bp, be)), Some((dp, de))) => match dp.as_slice().cmp(bp.as_slice()) {
                    std::cmp::Ordering::Less => {
                        f(dp.as_slice(), de);
                        dcur = dit.next();
                    }
                    std::cmp::Ordering::Greater => {
                        f(bp.as_slice(), be);
                        bcur = bit.next();
                    }
                    std::cmp::Ordering::Equal => {
                        // delta wins
                        f(dp.as_slice(), de);
                        bcur = bit.next();
                        dcur = dit.next();
                    }
                },
                (Some((bp, be)), None) => {
                    f(bp.as_slice(), be);
                    bcur = bit.next();
                }
                (None, Some((dp, de))) => {
                    f(dp.as_slice(), de);
                    dcur = dit.next();
                }
                (None, None) => break,
            }
        }
    }

    /// Two-pointer merge over `base` and `delta` (both sorted maps). Delta
    /// wins on equal keys. Lock held for the whole iteration.
    fn merged_for_each_locked(inner: &Inner, f: &mut dyn FnMut(&[u8], &Entry)) {
        // Iterate base entries (empty if there is no base) and delta entries
        // together. Both maps are sorted by unsigned byte order, so a
        // two-pointer merge yields ascending byte order with delta winning on
        // equal keys.
        Self::merged_walk(
            inner.base.as_deref().into_iter().flatten(),
            inner.delta.iter(),
            f,
        );
    }

    pub fn try_for_each_including_deleted(
        &self,
        f: &mut dyn FnMut(&[u8], &Entry),
    ) -> std::io::Result<()> {
        self.materialize_base()?;
        let inner = self.lock();
        Self::merged_for_each_locked(&inner, f);
        Ok(())
    }

    /// Merged iteration including Deleted whiteouts, ascending byte order,
    /// delta wins per key.
    pub fn for_each_including_deleted(&self, f: &mut dyn FnMut(&[u8], &Entry)) {
        self.try_for_each_including_deleted(f)
            .expect("lazy base materialization failed");
    }

    /// p111 (incremental commit): one lock hold = the merged-view snapshot
    /// + the reuse context (the dirty set is SWAPPED OUT — mutations during
    ///   the serialize land in a fresh set and are never covered by this
    ///   run; the reuse cache is Arc-cloned). A mutation can therefore never
    ///   be included in the snapshot without its dirty mark riding along.
    ///   None = no reuse (never serialized, or invalidated by set_base/fold).
    ///   Callers must serialize under the daemon's control lock (two
    ///   concurrent serializes would race the swap).
    ///
    /// p115: this is the full-walk FALLBACK now — the primary v2 path
    /// extracts with `serialize_dirs_context` (same atomic discipline, no
    /// O(tree) snapshot). Reachable here only when the kill switch is set,
    /// the cache is absent, or the caller needs `referenced_leaf_hashes`.
    pub(crate) fn serialize_context(&self) -> (Vec<(Vec<u8>, Entry)>, Option<SerializeReuse>) {
        let mut inner = self.lock();
        let mut snapshot = Vec::new();
        Self::merged_for_each_locked(&inner, &mut |p, e| snapshot.push((p.to_vec(), *e)));
        // Kill switch (opt-out while the p111 evidence chain is young): the
        // full walk, no reuse, no swap — and the cache stays installed, which
        // is still correct: reuse requires the dirty set, and mutations keep
        // marking while the cache exists.
        let disabled = incremental_commit_disabled();
        let reuse = if !disabled && inner.last_dir_hashes.is_some() {
            let dirty = std::mem::take(&mut inner.dirty_dirs);
            let cache = Arc::clone(inner.last_dir_hashes.as_ref().unwrap());
            Some(SerializeReuse { dirty, cache })
        } else {
            None
        };
        (snapshot, reuse)
    }

    /// p111: after a SUCCESSFUL v2 serialize, install this run's dir→hash
    /// map as the next serialize's reuse cache (dead dirs drop out — the
    /// map is exactly the dirs this serialize saw). The dirty set is not
    /// touched: it was swapped out at context time and has since collected
    /// only mutations this serialize did not cover.
    pub(crate) fn note_serialized(&self, map: BTreeMap<Vec<u8>, Hash>) {
        let mut inner = self.lock();
        inner.last_dir_hashes = Some(Arc::new(ReuseCache::new(map)));
    }

    /// p111: a failed serialize returns the swapped-out dirty set so no
    /// mutation mark is lost.
    pub(crate) fn note_serialize_failed(&self, dirty: BTreeSet<Vec<u8>>) {
        let mut inner = self.lock();
        inner.dirty_dirs.extend(dirty);
    }

    /// p115 (incremental commit stage 2): the O(dirty dirs + their ancestor
    /// chain) replacement for `serialize_context`'s O(tree) snapshot walk.
    /// Same atomic discipline, ONE lock hold: the dirty set is SWAPPED OUT
    /// and the reuse cache is Arc-cloned up front, so a mutation racing the
    /// extraction either lands wholly before it (entry visible, mark in the
    /// swapped-out set) or wholly after it (entry invisible, mark in the
    /// fresh set) — it can never be half-covered by this run. Callers must
    /// serialize under the daemon's control lock, as for
    /// `serialize_context`.
    ///
    /// Returns None (no swap, no side effects) when reuse is unavailable:
    /// the AGENTVFS_INCREMENTAL_COMMIT kill switch is set, or there is no
    /// cache (never serialized, or invalidated by set_base/fold_into_base).
    /// The caller then falls back to the full snapshot walk.
    ///
    /// Candidates are the dirty dirs plus all their ancestors up to and
    /// including "/" (a descendant change can reach the root's body through
    /// its Tree-child hashes). For each candidate the direct-children list
    /// is range-seeked under one lock hold with the full walk's bucket-step
    /// semantics (rsplit parent test — see
    /// `children_of_locked_with_malformed`), and the dir's serializability
    /// plus its prune list are recorded (see `DirExtract`). An empty dirty
    /// set yields an empty candidate map; the no-op decision (reuse
    /// cache["/"], zero writes) belongs to the encoder, which owns the
    /// cache lookup.
    pub(crate) fn serialize_dirs_context(&self) -> Option<SerializeDirsContext> {
        // Kill switch: the full walk, no extraction, no swap — and the
        // cache stays installed, which is still correct: reuse requires the
        // dirty set, and mutations keep marking while the cache exists.
        if incremental_commit_disabled() {
            return None;
        }
        let mut inner = self.lock();
        let Some(cache) = inner.last_dir_hashes.as_ref() else {
            // No reuse: never serialized, or invalidated by set_base/fold.
            return None;
        };
        let cache = Arc::clone(cache);
        // Swap the dirty set BEFORE any content is read (the discipline
        // that makes the race above impossible).
        let dirty = std::mem::take(&mut inner.dirty_dirs);

        // Candidate set: dirty dirs plus ancestors, deduped. Walking up
        // from a dir already seen can stop: an ancestor of a seen dir is
        // already enqueued (or is a seen dir itself).
        let mut wanted: BTreeSet<Vec<u8>> = BTreeSet::new();
        if !dirty.is_empty() {
            for d in &dirty {
                let mut cur = d.clone();
                loop {
                    if !wanted.insert(cur.clone()) {
                        break;
                    }
                    if cur.as_slice() == b"/" {
                        break;
                    }
                    let parent = parent_vpath(&cur);
                    if parent == cur {
                        break; // defensive: parent_vpath("/") == "/"
                    }
                    cur = parent;
                }
            }
            wanted.insert(b"/".to_vec());
        }

        let mut candidates: BTreeMap<Vec<u8>, DirExtract> = BTreeMap::new();
        for dir in &wanted {
            let mut malformed_children: BTreeSet<Vec<u8>> = BTreeSet::new();
            let children =
                Self::children_of_locked_with_malformed(&mut inner, dir, &mut malformed_children);
            // Live Tree entry AT the dir path itself (raw lookup: a
            // tombstone at the path is not a live tree).
            let is_live_tree = Self::lookup_raw_locked(&inner, dir)
                .map(|e| e.kind == EntryKind::Tree)
                .unwrap_or(false);
            // Serializable iff the full walk would have a bucket for this
            // dir: a live Tree path, or at least one non-skipped child.
            let serializable = is_live_tree
                || children
                    .iter()
                    .any(|(_, e)| !crate::tree_serialize::entry_is_skipped(e));

            let mut prune_prefixes = Vec::new();
            if serializable {
                // Encoded candidate: a cached direct-child dir whose name is
                // no longer among the Tree-kind children has lost the only
                // body that referenced it. It is skipped when it is itself a
                // candidate (re-encoded or pruned by its own rule this run),
                // and it only dies when NO merged entry remains below it —
                // entries below (tombstones included) mean the full walk
                // still buckets the subtree, so the cached hashes must
                // survive to stay a mirror of that walk's map.
                let tree_children: BTreeSet<&[u8]> = children
                    .iter()
                    .filter(|(_, e)| e.kind == EntryKind::Tree)
                    .map(|(n, _)| n.as_slice())
                    .collect();
                let pfx = child_prefix(dir);
                for k in cache.direct_child_dirs(dir) {
                    let rest = &k[pfx.len()..];
                    if tree_children.contains(rest) || wanted.contains(k) {
                        continue; // still referenced, or handled by its own rule
                    }
                    if !Self::has_entries_below_locked(&inner, k) {
                        prune_prefixes.push(CachePrune::Prefix(k.clone()));
                    }
                }
            } else {
                // Non-serializable: the full walk has no bucket for the dir
                // itself, so its own stale key goes (exact key only — deeper
                // cached dirs are the walk's business, see `CachePrune`).
                prune_prefixes.push(CachePrune::Key(dir.clone()));
            }
            candidates.insert(
                dir.clone(),
                DirExtract {
                    children,
                    malformed_children,
                    serializable,
                    prune_prefixes,
                },
            );
        }

        Some(SerializeDirsContext {
            candidates,
            dirty,
            cache,
        })
    }

    fn children_of_locked_with_malformed(
        inner: &mut Inner,
        dir: &[u8],
        malformed: &mut BTreeSet<Vec<u8>>,
    ) -> Vec<(Vec<u8>, Entry)> {
        if children_index_disabled() {
            return Self::children_of_locked_with_malformed_legacy(inner, dir, malformed);
        }
        let records = indexed_children_locked(inner, dir);
        let mut out = Vec::with_capacity(records.len());
        for record in records {
            if record.malformed {
                malformed.insert(record.name.clone());
            }
            out.push((record.name.clone(), record.entry));
        }
        out
    }

    /// Legacy range-walk reference, retained for the A/B switch and parity tests.
    fn children_of_locked_with_malformed_legacy(
        inner: &Inner,
        dir: &[u8],
        malformed: &mut BTreeSet<Vec<u8>>,
    ) -> Vec<(Vec<u8>, Entry)> {
        let prefix = child_prefix(dir);
        let mut out: Vec<(Vec<u8>, Entry)> = Vec::new();
        let bstart = prefix.clone();
        let dstart = prefix.clone();
        let pb = prefix.clone();
        let pd = prefix;
        let mut direct = |path: &[u8], e: &Entry| {
            // The bucket step's exact split (tree_serialize
            // serialize_from_snapshot: rsplit at the last slash, no-slash
            // falls back to parent b"/", empty names are skipped).
            let (parent, name): (&[u8], &[u8]) = match path.iter().rposition(|&b| b == b'/') {
                None => (b"/", path),
                Some(0) => (b"/", path.get(1..).unwrap_or(&[])),
                Some(i) => (
                    path.get(..i).unwrap_or(&[]),
                    path.get(i + 1..).unwrap_or(&[]),
                ),
            };
            if !name.is_empty() && parent == dir {
                // The walk's patch join for this child under `dir`; a raw
                // path that differs from it (malformed) can never be found
                // by that join — record the name so the encode mirrors the
                // walk's guaranteed miss instead of its empty-dir fallback.
                let join = child_vpath_bytes(dir, name);
                if path != join.as_slice() {
                    malformed.insert(name.to_vec());
                }
                out.push((name.to_vec(), *e));
            }
        };
        Self::merged_walk(
            inner
                .base
                .as_deref()
                .into_iter()
                .flat_map(move |m| m.range(bstart.clone()..))
                .take_while(move |(p, _)| p.starts_with(&pb)),
            inner
                .delta
                .range(dstart..)
                .take_while(move |(p, _)| p.starts_with(&pd)),
            &mut direct,
        );
        out
    }

    /// p115: whether ANY merged entry (tombstones included) lives strictly
    /// below `dir` (prefix `dir + "/"`). Decides whether a vanished cache
    /// key is truly dead: entries remaining means the full walk still has
    /// buckets below `dir` and the cached subtree hashes must survive; none
    /// means the walk's map drops the whole prefix.
    fn has_entries_below_locked(inner: &Inner, dir: &[u8]) -> bool {
        let prefix = child_prefix(dir);
        let mut found = false;
        let bstart = prefix.clone();
        let dstart = prefix.clone();
        let pb = prefix.clone();
        let pd = prefix;
        let mut probe = |_: &[u8], _: &Entry| {
            found = true;
        };
        Self::merged_walk(
            inner
                .base
                .as_deref()
                .into_iter()
                .flat_map(move |m| m.range(bstart.clone()..))
                .take_while(move |(p, _)| p.starts_with(&pb)),
            inner
                .delta
                .range(dstart..)
                .take_while(move |(p, _)| p.starts_with(&pd)),
            &mut probe,
        );
        found
    }

    /// Apply one successful incremental serialize to the cache snapshot
    /// extracted with it. Only the small overlay is cloned; the complete
    /// base is shared. The Arc identity is the epoch guard: a base swap or
    /// rebirth after extraction drops the stale result instead of layering
    /// it over an unrelated tree.
    pub(crate) fn note_serialized_incremental(
        &self,
        expected: &Arc<ReuseCache>,
        delta: BTreeMap<Vec<u8>, Hash>,
        prune: Vec<CachePrune>,
    ) {
        let mut inner = self.lock();
        let Some(current) = inner.last_dir_hashes.as_ref() else {
            return;
        };
        if !Arc::ptr_eq(expected, current) {
            return;
        }
        let next = expected.apply(delta, prune);
        inner.last_dir_hashes = Some(Arc::new(next));
    }

    /// p115 tests: the reuse cache's key set — the prune tests' window into
    /// which dir prefixes survived a commit (`clone_without_reuse`'s
    /// sibling).
    #[cfg(test)]
    pub(crate) fn reuse_cache_keys(&self) -> Vec<Vec<u8>> {
        let inner = self.lock();
        inner
            .last_dir_hashes
            .as_ref()
            .map(|cache| cache.materialize().into_keys().collect())
            .unwrap_or_default()
    }

    /// Tests: a copy of the whole reuse cache (None = not installed) —
    /// the rebuild-parity tests compare the reborn map against the full
    /// serializer's key for key and hash for hash.
    #[cfg(test)]
    pub(crate) fn reuse_cache_map(&self) -> Option<BTreeMap<Vec<u8>, Hash>> {
        let inner = self.lock();
        inner
            .last_dir_hashes
            .as_ref()
            .map(|cache| cache.materialize())
    }

    /// Direct-children variant of `for_each_including_deleted` (Phase 7.5):
    /// both maps are range-seeked to `dir`'s subtree prefix instead of being
    /// scanned whole — O(subtree), not O(tree) — and `f` fires only for
    /// direct children: the remainder after stripping `dir/` must be
    /// non-empty and slash-free (grandchildren are iterated past, not
    /// reported). Same lock discipline as `for_each_including_deleted` (one
    /// tree-lock hold). `dir` is a full path; root `b"/"` ranges over the
    /// whole tree, as before.
    pub fn try_for_each_child_including_deleted(
        &self,
        dir: &[u8],
        f: &mut dyn FnMut(&[u8], &Entry),
    ) -> std::io::Result<()> {
        if self.lock().lazy.is_some() {
            for (name, entry) in self.children_lazy(dir)? {
                let path = join_vpath(dir, &name);
                f(&path, &entry);
            }
            return Ok(());
        }
        self.materialize_base()?;
        let prefix: Vec<u8> = if dir == b"/" {
            b"/".to_vec()
        } else {
            let mut p = dir.to_vec();
            p.push(b'/');
            p
        };
        let mut inner = self.lock();
        if !children_index_disabled() {
            for record in indexed_children_locked(&mut inner, dir) {
                if !record.malformed {
                    f(&record.raw, &record.entry);
                }
            }
            return Ok(());
        }
        let bstart = prefix.clone();
        let dstart = prefix.clone();
        let pb = prefix.clone();
        let pd = prefix.clone();
        let mut direct = |path: &[u8], e: &Entry| {
            let name = &path[prefix.len()..];
            if !name.is_empty() && !name.contains(&b'/') {
                f(path, e);
            }
        };
        Self::merged_walk(
            inner
                .base
                .as_deref()
                .into_iter()
                .flat_map(move |m| m.range(bstart.clone()..))
                .take_while(move |(p, _)| p.starts_with(&pb)),
            inner
                .delta
                .range(dstart..)
                .take_while(move |(p, _)| p.starts_with(&pd)),
            &mut direct,
        );
        Ok(())
    }

    pub fn for_each_child_including_deleted(&self, dir: &[u8], f: &mut dyn FnMut(&[u8], &Entry)) {
        self.try_for_each_child_including_deleted(dir, f)
            .expect("lazy base children lookup failed");
    }

    pub fn try_for_each(&self, f: &mut dyn FnMut(&[u8], &Entry)) -> std::io::Result<()> {
        self.materialize_base()?;
        let inner = self.lock();
        Self::merged_for_each_locked(&inner, &mut |p, e| {
            if e.kind != EntryKind::Deleted {
                f(p, e);
            }
        });
        Ok(())
    }

    /// Visible iteration: skips Deleted whiteouts.
    pub fn for_each(&self, f: &mut dyn FnMut(&[u8], &Entry)) {
        self.try_for_each(f)
            .expect("lazy base materialization failed");
    }

    /// Phase 25 block-hybrid harvest: whether the authoritative base holds a
    /// non-Deleted entry at `path`. The harvest's stale-reconciliation guard
    /// mirrors `remove_locked`'s `in_base` test (a base-shadowing delta entry
    /// must never be silently erased — that would resurface base content the
    /// guest deleted, which overlayfs semantics say cannot happen; the caller
    /// turns this into a loud failure).
    pub(crate) fn try_base_contains(&self, path: &[u8]) -> std::io::Result<bool> {
        let inner = self.lock();
        if let Some(base) = &inner.base {
            return Ok(base
                .get(path)
                .is_some_and(|entry| entry.kind != EntryKind::Deleted));
        }
        if let Some(lazy) = &inner.lazy {
            return Ok(lazy
                .lookup(path)?
                .is_some_and(|entry| entry.kind != EntryKind::Deleted));
        }
        Ok(false)
    }

    pub(crate) fn base_contains(&self, path: &[u8]) -> bool {
        self.try_base_contains(path)
            .expect("lazy base lookup failed")
    }

    /// Phase 25 block-hybrid harvest: iterate DELTA entries only (whiteouts
    /// included), ascending byte order. The harvest's stale-entry
    /// reconciliation scans exactly the layer it writes.
    pub(crate) fn for_each_delta(&self, f: &mut dyn FnMut(&[u8], &Entry)) {
        let inner = self.lock();
        for (p, e) in &inner.delta {
            f(p, e);
        }
    }

    /// True while the overlay carries any uncommitted delta entry (whiteouts
    /// included — a tombstone is pending state too). The GC gate keys on
    /// this: a live workspace with pending state refuses compaction, since
    /// drained-and-fsynced delta objects stay reachable from no ref.
    pub fn has_pending_delta(&self) -> bool {
        let inner = self.lock();
        !inner.delta.is_empty()
    }

    /// write_blob support (`workspace.rs`): ONE tree-lock hold decides from
    /// the merged view — a missing or tombstoned path receives `entry`
    /// verbatim, a live Tree entry is preserved untouched (existing directory
    /// metadata wins), and a live non-Tree entry is refused. The caller
    /// holds the repository control lock, so the verdict cannot be
    /// invalidated between the write path's conflict scan and this call.
    pub(crate) fn ensure_directory_entry(&self, path: &[u8], entry: Entry) -> std::io::Result<()> {
        self.materialize_base()?;
        let mut inner = self.lock();
        match Self::lookup_raw_locked(&inner, path) {
            Some(existing) if existing.kind == EntryKind::Tree => Ok(()),
            Some(existing) if existing.kind != EntryKind::Deleted => Err(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                format!(
                    "agentvfs: '{}' is a live {:?}; a directory component is required",
                    String::from_utf8_lossy(path),
                    existing.kind
                ),
            )),
            _ => {
                Self::delta_insert_locked(&mut inner, path.to_vec(), entry);
                Self::mark_dirty_locked(&mut inner, path);
                Ok(())
            }
        }
    }

    /// Path-scoped restore mutation: `plan` sees the merged overlay view
    /// (whiteouts included) under the tree lock and returns the paths to
    /// remove, the entries to upsert, and an arbitrary carry-back value.
    /// The plan must be validation-complete BEFORE it returns mutation
    /// lists — a mid-apply failure would leave the overlay half-mutated.
    /// Removes run through `remove_locked` (tombstone hygiene), upserts
    /// through `delta_insert_locked` plus dirty marking, so the overlay
    /// bookkeeping matches the public `remove`/`upsert` exactly.
    pub fn restore_apply<T>(
        &self,
        plan: impl FnOnce(
            &BTreeMap<Vec<u8>, Entry>,
        ) -> std::io::Result<(Vec<Vec<u8>>, Vec<(Vec<u8>, Entry)>, T)>,
    ) -> std::io::Result<T> {
        self.materialize_base()?;
        let mut inner = self.lock();
        let mut view: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
        Self::merged_for_each_locked(&inner, &mut |path, entry| {
            view.insert(path.to_vec(), *entry);
        });
        let (removes, upserts, value) = plan(&view)?;
        for path in &removes {
            Self::remove_locked(&mut inner, path);
        }
        for (path, entry) in upserts {
            Self::mark_dirty_locked(&mut inner, &path);
            Self::delta_insert_locked(&mut inner, path, entry);
        }
        Ok(value)
    }

    /// Publishes `map` as the new immutable authoritative base; the delta
    /// and source-origin markers are cleared (working_tree.cpp:229-235).
    pub fn set_base(&self, map: BTreeMap<Vec<u8>, Entry>) {
        let mut inner = self.lock();
        Self::publish_base_locked(&mut inner, map);
    }

    /// Phase 5 rollback support: build and publish a new base under a
    /// single lock hold. `build` runs with the tree lock held, so a racing
    /// mutation blocks for the rebuild instead of being acknowledged to the
    /// guest and then silently discarded by the publish. On build error the
    /// tree is left pristine (same contract as `rebuild_working_tree`).
    pub fn set_base_locked<E>(
        &self,
        build: impl FnOnce() -> std::result::Result<BTreeMap<Vec<u8>, Entry>, E>,
    ) -> std::result::Result<(), E> {
        let mut inner = self.lock();
        let map = build()?;
        Self::publish_base_locked(&mut inner, map);
        Ok(())
    }

    /// Rebuild-only publish: `set_base` plus the dir→hash map installed as
    /// the reuse cache in the SAME lock hold. The caller must have read the
    /// hashes from exactly the tree `map` was built from (`build_base_map`'s
    /// DFS) — the cache claims base content equality, so any other pairing
    /// would let a clean dir reuse a hash for content it does not carry.
    /// `dir_hashes = None` degrades to a cache-off rebuild publish (v1 trees
    /// keep the cache-off first commit); `root` records the base's origin in
    /// either case (`merkle_snapshot`'s identity half).
    pub(crate) fn set_base_with_reuse(
        &self,
        root: &Hash,
        map: BTreeMap<Vec<u8>, Entry>,
        dir_hashes: Option<BTreeMap<Vec<u8>, Hash>>,
    ) {
        let mut inner = self.lock();
        Self::publish_base_with_reuse_locked(
            &mut inner,
            Some(*root),
            map,
            dir_hashes.map(|map| Arc::new(ReuseCache::new(map))),
        );
    }

    /// The locked counterpart: `build` produces the (entries, dir_hashes)
    /// pair under the tree lock (the rollback contract — a racing mutation
    /// blocks instead of being discarded) and both publish atomically, with
    /// `root` recorded as the base's origin.
    pub(crate) fn set_base_locked_with_reuse<E>(
        &self,
        root: &Hash,
        build: impl FnOnce() -> std::result::Result<RebuiltBase, E>,
    ) -> std::result::Result<(), E> {
        self.set_base_locked_with_reuse_checked(root, build, |_| Ok(()))
    }

    /// Swap the immutable base while preserving the delta and its indexes.
    /// The caller must prove that replaying those entries on `root` is the
    /// intended conflict-free continuation; this primitive performs no merge.
    pub(crate) fn rebase_locked<E>(
        &self,
        root: &Hash,
        build: impl FnOnce() -> std::result::Result<RebuiltBase, E>,
    ) -> std::result::Result<(), E> {
        let mut inner = self.lock();
        let (map, _dir_hashes) = build()?;
        inner.base_index = ChildrenIndex::default();
        inner.base = Some(Arc::new(map));
        inner.lazy = None;
        inner.base_root = Some(*root);
        inner.base_authoritative = true;
        // Delta entries may be clean against the old base but still need to
        // be encoded over this one; a fresh full serialization is required.
        inner.last_dir_hashes = None;
        Ok(())
    }

    pub(crate) fn set_base_locked_with_reuse_checked<E>(
        &self,
        root: &Hash,
        build: impl FnOnce() -> std::result::Result<RebuiltBase, E>,
        check: impl FnOnce(BTreeMap<Vec<u8>, Entry>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let mut inner = self.lock();
        let mut live = BTreeMap::new();
        Self::merged_for_each_locked(&inner, &mut |path, entry| {
            if path != b"/" {
                live.insert(path.to_vec(), *entry);
            }
        });
        check(live)?;
        let (map, dir_hashes) = build()?;
        Self::publish_base_with_reuse_locked(
            &mut inner,
            Some(*root),
            map,
            dir_hashes.map(|map| Arc::new(ReuseCache::new(map))),
        );
        Ok(())
    }

    fn publish_base_locked(inner: &mut Inner, map: BTreeMap<Vec<u8>, Entry>) {
        Self::publish_base_with_reuse_locked(inner, None, map, None);
    }

    /// The shared publish tail. A `None` root is the historical base swap:
    /// no origin identity, cache invalidated (only a serialize may mint one).
    /// The rebuild's `Some(root)` rides the same clears — delta, source
    /// markers, authority flip, dirty set — so the reborn cache and the root
    /// identity sit on exactly the post-`set_base` state, and the next
    /// mutation marks dirty again (mark_dirty_locked's `is_some()` gate).
    fn publish_base_with_reuse_locked(
        inner: &mut Inner,
        root: Option<Hash>,
        map: BTreeMap<Vec<u8>, Entry>,
        reuse: Option<Arc<ReuseCache>>,
    ) {
        inner.base_index = ChildrenIndex::default();
        inner.base = Some(Arc::new(map));
        inner.lazy = None;
        inner.base_root = root;
        inner.delta.clear();
        inner.delta_index.clear();
        inner.source_origin_paths.clear();
        inner.base_authoritative = true;
        // p111: the base swap invalidates the incremental commit's reuse.
        inner.last_dir_hashes = reuse;
        inner.dirty_dirs.clear();
    }

    /// Live-tree Merkle prep: one lock hold yields the rebuilt base's root,
    /// the shared base map (Arc clone) and a private copy of the pending
    /// delta (tombstones and session entries included — the caller merges).
    /// None unless the base is authoritative AND was published from an
    /// explicit CAS root: set_base/fold_into_base republications and an
    /// in-progress source walk have no root identity to answer for. The
    /// snapshot is read-only state for the caller; serialize/commit never
    /// move the root. Production caller: the no-pack rollback's live-Merkle
    /// fast path (`AgentVfs::rollback_with_delta_opts`, pack_rb=false).
    pub(crate) fn try_merkle_snapshot(&self) -> std::io::Result<Option<MerkleSnapshot>> {
        self.materialize_base()?;
        let inner = self.lock();
        if !inner.base_authoritative {
            return Ok(None);
        }
        let Some(root) = inner.base_root else {
            return Ok(None);
        };
        let Some(base) = inner.base.as_ref().cloned() else {
            return Ok(None);
        };
        Ok(Some((root, base, inner.delta.clone())))
    }

    #[cfg(test)]
    pub(crate) fn merkle_snapshot(&self) -> Option<MerkleSnapshot> {
        self.try_merkle_snapshot()
            .expect("lazy base materialization failed")
    }

    /// Raw base-origin root for stale-view checks (merkle_snapshot folds the
    /// authority gate into None; this distinguishes the two gates).
    pub fn base_root(&self) -> Option<Hash> {
        let inner = self.lock();
        inner.base_root
    }

    #[cfg(test)]
    pub(crate) fn base_root_for_test(&self) -> Option<Hash> {
        self.base_root()
    }

    #[doc(hidden)]
    pub fn lazy_is_materialized_for_test(&self) -> bool {
        self.lock().base.is_some()
    }

    #[cfg(test)]
    fn lazy_page_cache_len_for_test(&self) -> Option<usize> {
        self.lock().lazy.as_ref().map(|lazy| lazy.pages.len())
    }

    /// Folds delta into the base and publishes the result as the new
    /// authoritative base. O(1) move when the base is empty (fresh mount);
    /// O(base + delta) merge otherwise (working_tree.cpp:237-249).
    pub fn try_fold_into_base(&self) -> std::io::Result<()> {
        self.materialize_base()?;
        let mut inner = self.lock();
        let needs_merge = match inner.base.as_deref() {
            None => false,
            Some(b) => !b.is_empty(),
        };
        let map = if !needs_merge {
            std::mem::take(&mut inner.delta)
        } else {
            let mut merged = (**inner.base.as_ref().unwrap()).clone();
            for (k, v) in inner.delta.iter() {
                merged.insert(k.clone(), *v);
            }
            merged
        };
        Self::publish_base_with_reuse_locked(&mut inner, None, map, None);
        Ok(())
    }

    pub fn fold_into_base(&self) {
        self.try_fold_into_base()
            .expect("lazy base materialization failed");
    }

    /// A source walk makes base misses unsafe until the walk completes and
    /// `fold_into_base` atomically republishes an authoritative snapshot.
    pub fn begin_source_walk(&self) {
        let mut inner = self.lock();
        inner.base_authoritative = false;
    }

    /// p111: the incremental-commit oracle's arm — a clone that forgets the
    /// reuse cache, so serializing it takes the full walk on identical
    /// content. Tests assert incremental root == this clone's root.
    #[cfg(test)]
    pub(crate) fn clone_without_reuse(&self) -> Self {
        let c = self.clone();
        c.lock().last_dir_hashes = None;
        c
    }

    /// Raw bytes of a `Path` (deviation 3: vpaths are arbitrary bytes like
    /// `b"/usr/bin/git"`, root `b"/"`).
    pub fn path_bytes(p: &Path) -> Vec<u8> {
        use std::os::unix::ffi::OsStrExt;
        p.as_os_str().as_bytes().to_vec()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .expect("WorkingTree mutex poisoned in lock()")
    }
}

/// Shared vpath rule for workspace writes and path restore: absolute, no
/// empty components, no `.`/`..` components, never the root itself (the root
/// is the tree, not an entry in it).
pub(crate) fn validate_vpath(path: &[u8]) -> std::io::Result<()> {
    let problem = if path.is_empty() || path.first() != Some(&b'/') {
        Some("must be absolute (leading '/')")
    } else if path == b"/" {
        Some("the tree root is not an entry")
    } else if path.last() == Some(&b'/') || path.windows(2).any(|pair| pair == b"//") {
        Some("empty path components are not allowed")
    } else if path
        .get(1..)
        .unwrap_or(&[])
        .split(|&byte| byte == b'/')
        .any(|component| component == b"." || component == b"..")
    {
        Some("'.' and '..' are not allowed")
    } else {
        None
    };
    match problem {
        None => Ok(()),
        Some(problem) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "agentvfs: path '{}': {problem}",
                String::from_utf8_lossy(path)
            ),
        )),
    }
}

/// The proper ancestors of a validated absolute path (`/a/b/c` → `/a`,
/// `/a/b`), shortest first.
pub(crate) fn vpath_ancestors(path: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (index, byte) in path.iter().enumerate().skip(1) {
        if *byte == b'/' {
            out.push(path[..index].to_vec());
        }
    }
    out
}

impl Default for WorkingTree {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for WorkingTree {
    /// Shares the immutable base while copying this branch's private overlay
    /// and source-walk lifecycle state, matching C++ `WorkingTree::clone()`.
    /// p111: the dirty set and the reuse cache describe content, so they
    /// clone verbatim (a clone's future mutations mark on top).
    fn clone(&self) -> Self {
        let inner = self.lock();
        Self {
            inner: Mutex::new(Inner {
                base: inner.base.clone(),
                lazy: inner.lazy.clone(),
                base_root: inner.base_root,
                base_index: inner.base_index.clone(),
                delta: inner.delta.clone(),
                delta_index: inner.delta_index.clone(),
                source_origin_paths: inner.source_origin_paths.clone(),
                base_authoritative: inner.base_authoritative,
                dirty_dirs: inner.dirty_dirs.clone(),
                last_dir_hashes: inner.last_dir_hashes.clone(),
            }),
            control: Mutex::new(()),
        }
    }
}

fn live_entries_locked(inner: &Inner) -> Vec<(Vec<u8>, Entry)> {
    let mut entries = Vec::new();
    WorkingTree::merged_for_each_locked(inner, &mut |p, e| {
        if e.kind != EntryKind::Deleted {
            entries.push((p.to_vec(), *e));
        }
    });
    entries
}

fn update_link_group_with_resolver<F>(
    wt: &WorkingTree,
    path: &[u8],
    new_hash: Hash,
    mut resolve_group: F,
) -> Result<usize>
where
    F: FnMut(&Entry) -> Result<Option<Hash>>,
{
    let entry = wt
        .try_lookup_raw(path)?
        .filter(|e| e.kind != EntryKind::Deleted)
        .ok_or_else(|| {
            CasError::InvalidInput(format!(
                "update_link_group: path {} not present",
                String::from_utf8_lossy(path)
            ))
        })?;
    if resolve_group(&entry)?.is_none() {
        wt.upsert(
            path,
            Entry {
                hash: new_hash,
                ..entry
            },
        );
        return Ok(1);
    }
    wt.materialize_base()?;
    // One lock covers target resolution, the coherent member scan, and every
    // delta mutation. A concurrent unlink/rename therefore happens wholly
    // before or wholly after this group update; it cannot be overwritten by a
    // stale member snapshot.
    let mut inner = wt.lock();
    let entry = WorkingTree::lookup_raw_locked(&inner, path)
        .filter(|e| e.kind != EntryKind::Deleted)
        .ok_or_else(|| {
            CasError::InvalidInput(format!(
                "update_link_group: path {} not present",
                String::from_utf8_lossy(path)
            ))
        })?;

    let Some(target) = resolve_group(&entry)? else {
        WorkingTree::delta_insert_locked(
            &mut inner,
            path.to_vec(),
            Entry {
                hash: new_hash,
                ..entry
            },
        );
        WorkingTree::mark_dirty_locked(&mut inner, path);
        return Ok(1);
    };

    // Resolve every live entry before mutating anything. Missing/corrupt attrs
    // abort the operation, leaving the entire group unchanged.
    let live_entries = live_entries_locked(&inner);
    let mut members = Vec::new();
    for (member_path, member_entry) in live_entries {
        if resolve_group(&member_entry)? == Some(target) {
            members.push((member_path, member_entry));
        }
    }

    for (member_path, member_entry) in &members {
        WorkingTree::delta_insert_locked(
            &mut inner,
            member_path.clone(),
            Entry {
                hash: new_hash,
                ..*member_entry
            },
        );
        WorkingTree::mark_dirty_locked(&mut inner, member_path);
    }

    Ok(members.len())
}

fn link_count_with_resolver<F>(wt: &WorkingTree, path: &[u8], mut resolve_group: F) -> Result<usize>
where
    F: FnMut(&Entry) -> Result<Option<Hash>>,
{
    let entry = wt
        .try_lookup_raw(path)?
        .filter(|e| e.kind != EntryKind::Deleted)
        .ok_or_else(|| {
            CasError::InvalidInput(format!(
                "link_count: path {} not present",
                String::from_utf8_lossy(path)
            ))
        })?;
    if resolve_group(&entry)?.is_none() {
        return Ok(1);
    }
    wt.materialize_base()?;
    let inner = wt.lock();
    let entry = WorkingTree::lookup_raw_locked(&inner, path)
        .filter(|e| e.kind != EntryKind::Deleted)
        .ok_or_else(|| {
            CasError::InvalidInput(format!(
                "link_count: path {} not present",
                String::from_utf8_lossy(path)
            ))
        })?;
    let Some(target) = resolve_group(&entry)? else {
        return Ok(1);
    };

    let mut count = 0usize;
    for (_member_path, member_entry) in live_entries_locked(&inner) {
        if resolve_group(&member_entry)? == Some(target) {
            count += 1;
        }
    }
    Ok(count)
}

/// Write-through-any-path-updates-all (deviation 7: `WorkingTree` holds no
/// `ObjectStore` reference, so the store is threaded in as a parameter).
///
/// Resolves the entry's group identity via `read_shared_id` — `Some(id)`
/// only for marked hardlink-group members (the `agentvfs.shared` xattr), so
/// plain files upsert just their own path. Otherwise collect every LIVE
/// (non-Deleted) working-tree path whose resolved shared id equals the
/// target, and upsert each with `hash = new_hash` while preserving its own
/// `mode`/`uid`/`gid`/`attrs` (the id and the shared marker ride the attrs
/// block, so group identity is stable across the content change). Returns
/// the number of updated entries.
///
/// O(tree) per group write is acceptable for Phase 2 — a group index (path →
/// id) is a Phase 3+ optimization that collapses this to O(members).
pub fn update_link_group(
    wt: &WorkingTree,
    store: &ObjectStore,
    path: &[u8],
    new_hash: Hash,
) -> Result<usize> {
    update_link_group_with_resolver(wt, path, new_hash, |entry| read_shared_id(store, entry))
}

/// `st_nlink`: the group's LIVE (non-Deleted) path count. A path with no
/// shared marker reports 1 (itself) — plain files never pay the scan.
pub fn link_count(wt: &WorkingTree, store: &ObjectStore, path: &[u8]) -> Result<usize> {
    link_count_with_resolver(wt, path, |entry| read_shared_id(store, entry))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob_entry() -> Entry {
        Entry {
            kind: EntryKind::Blob,
            hash: crate::hash::object_hash(b"blob", b"x"),
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }

    fn tree_entry() -> Entry {
        Entry {
            kind: EntryKind::Tree,
            hash: crate::hash::object_hash(b"tree", b"x"),
            mode: 0o40755,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }

    // Phase 7.5: `for_each_child_including_deleted` reports exactly the direct
    // children (O(subtree) range seek), never grandchildren, lexicographic
    // neighbors, or the rest of the tree.
    #[test]
    fn for_each_child_visits_only_direct_children() {
        let wt = WorkingTree::new();
        let mut base = BTreeMap::new();
        base.insert(b"/a/b/f4".to_vec(), blob_entry());
        wt.set_base(base); // authoritative
        for i in 0..10_000 {
            wt.upsert(format!("/bulk/f{i}").as_bytes(), blob_entry());
        }
        wt.upsert(b"/bulk", tree_entry());
        wt.upsert(b"/a", tree_entry());
        wt.upsert(b"/a/b", tree_entry());
        wt.upsert(b"/a/b/f1", blob_entry());
        wt.upsert(b"/a/b/f2", blob_entry());
        wt.upsert(b"/a/b/f3", blob_entry());
        wt.upsert(b"/a/b/sub", tree_entry());
        wt.upsert(b"/a/b/sub/g1", blob_entry()); // grandchild — not reported
        wt.upsert(b"/a/b2/x", blob_entry()); // lexicographic neighbor — not reported
        wt.upsert(b"/a/b-backup/y", blob_entry()); // neighbor — not reported
        wt.remove(b"/a/b/f4"); // whiteout (present in base)

        let mut saw: Vec<(Vec<u8>, EntryKind)> = Vec::new();
        wt.for_each_child_including_deleted(b"/a/b", &mut |p, e| {
            saw.push((p.to_vec(), e.kind));
        });
        let paths: Vec<&[u8]> = saw.iter().map(|(p, _)| p.as_slice()).collect();
        assert_eq!(
            paths,
            vec![
                b"/a/b/f1".as_slice(),
                b"/a/b/f2",
                b"/a/b/f3",
                b"/a/b/f4",
                b"/a/b/sub"
            ],
            "exactly the direct children (subdirs included), ascending, \
             subtree-bounded — the grandchild /a/b/sub/g1 is not reported"
        );
        assert_eq!(
            saw[3],
            (b"/a/b/f4".to_vec(), EntryKind::Deleted),
            "base entry deleted in delta is reported as a tombstone"
        );

        // Root ranges over the whole tree but still reports only its direct
        // children.
        let mut root: Vec<Vec<u8>> = Vec::new();
        wt.for_each_child_including_deleted(b"/", &mut |p, _| root.push(p.to_vec()));
        assert_eq!(root, vec![b"/a".to_vec(), b"/bulk".to_vec()]);
    }

    // Same tree, both walkers: the children walker must agree with the full
    // scan + direct-child filtering on every entry it reports.
    #[test]
    fn for_each_child_matches_full_scan_filtered() {
        let wt = WorkingTree::new();
        let mut base = BTreeMap::new();
        base.insert(b"/d/keep".to_vec(), blob_entry());
        base.insert(b"/d/gone".to_vec(), blob_entry());
        wt.set_base(base);
        wt.upsert(b"/d/new", blob_entry());
        wt.upsert(b"/d/sub/deep", blob_entry()); // grandchild
        wt.remove(b"/d/gone");

        let mut full: Vec<(Vec<u8>, EntryKind)> = Vec::new();
        wt.for_each_including_deleted(&mut |p, e| {
            let rest = p.strip_prefix(b"/d/".as_slice());
            if let Some(name) = rest {
                if !name.is_empty() && !name.contains(&b'/') {
                    full.push((p.to_vec(), e.kind));
                }
            }
        });
        let mut ranged: Vec<(Vec<u8>, EntryKind)> = Vec::new();
        wt.for_each_child_including_deleted(b"/d", &mut |p, e| {
            ranged.push((p.to_vec(), e.kind));
        });
        assert_eq!(full, ranged);
        assert_eq!(ranged.len(), 3); // gone(Deleted), keep, new
    }

    #[test]
    fn insert_lookup_remove_basic() {
        let wt = WorkingTree::new();
        wt.upsert(b"/a", blob_entry());
        assert!(wt.lookup(b"/a").is_some());
        wt.remove(b"/a");
        // pre-authoritative: remove always leaves a whiteout
        assert!(wt.lookup(b"/a").is_none());
        let mut saw_deleted = false;
        wt.for_each_including_deleted(&mut |p, e| {
            if p == b"/a" {
                saw_deleted = e.kind == EntryKind::Deleted;
            }
        });
        assert!(saw_deleted, "tombstone must be present pre-authoritative");
    }

    #[test]
    fn tombstone_hygiene_after_authoritative() {
        // working_tree.cpp:47-63: once authoritative, removing a path that is
        // neither in base nor a source origin just erases the delta entry.
        let wt = WorkingTree::new();
        wt.set_base(BTreeMap::new()); // authoritative, empty base
        wt.upsert(b"/tmp-x", blob_entry());
        wt.remove(b"/tmp-x");
        let mut found = false;
        wt.for_each_including_deleted(&mut |p, _| {
            if p == b"/tmp-x" {
                found = true;
            }
        });
        assert!(!found, "delta-only path removal must erase outright");

        // path present in base -> whiteout kept
        let mut base = BTreeMap::new();
        base.insert(b"/keep".to_vec(), blob_entry());
        wt.set_base(base);
        wt.remove(b"/keep");
        let mut kinds = Vec::new();
        wt.for_each_including_deleted(&mut |p, e| {
            if p == b"/keep" {
                kinds.push(e.kind);
            }
        });
        assert_eq!(kinds, vec![EntryKind::Deleted]);
        assert!(wt.lookup(b"/keep").is_none());
    }

    #[test]
    fn source_origin_paths_keep_whiteouts() {
        let wt = WorkingTree::new();
        wt.set_base(BTreeMap::new()); // authoritative
        wt.insert_source(b"/src", blob_entry()); // records origin (authoritative)
        wt.remove(b"/src");
        let mut found_deleted = false;
        wt.for_each_including_deleted(&mut |p, e| {
            if p == b"/src" {
                found_deleted = e.kind == EntryKind::Deleted;
            }
        });
        assert!(
            found_deleted,
            "source-origin path removal must leave a whiteout"
        );
    }

    #[test]
    fn delta_wins_and_iteration_is_byte_sorted() {
        let wt = WorkingTree::new();
        let mut base = BTreeMap::new();
        base.insert(b"/b".to_vec(), blob_entry());
        base.insert(
            b"/d".to_vec(),
            Entry {
                kind: EntryKind::Symlink,
                ..blob_entry()
            },
        );
        wt.set_base(base);
        let mut marker = blob_entry();
        marker.mode = 0o100777; // distinguishable
        wt.upsert(b"/b", marker); // shadows base
        wt.upsert(b"/a", blob_entry());
        let mut seen: Vec<(Vec<u8>, u32)> = Vec::new();
        wt.for_each_including_deleted(&mut |p, e| seen.push((p.to_vec(), e.mode)));
        assert_eq!(
            seen.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
            vec![b"/a".to_vec(), b"/b".to_vec(), b"/d".to_vec()]
        );
        assert_eq!(seen[1].1, 0o100777, "delta must shadow base");
    }

    #[test]
    fn rename_entry_and_dir_move_subtrees() {
        let wt = WorkingTree::new();
        wt.set_base(BTreeMap::new());
        wt.upsert(b"/dir/f1", blob_entry());
        wt.upsert(b"/dir/sub/f2", blob_entry());
        wt.rename_dir(b"/dir", b"/moved");
        assert!(wt.lookup(b"/dir/f1").is_none());
        assert!(wt.lookup(b"/dir/sub/f2").is_none());
        assert!(wt.lookup(b"/moved/f1").is_some());
        assert!(wt.lookup(b"/moved/sub/f2").is_some());
    }

    #[test]
    fn clone_shares_base_and_copies_private_state() {
        let wt = WorkingTree::new();
        let mut base = BTreeMap::new();
        base.insert(b"/base".to_vec(), blob_entry());
        wt.set_base(base);
        wt.upsert(b"/delta", blob_entry());
        wt.insert_source(b"/source", blob_entry());

        let child = wt.clone();
        {
            let parent_inner = wt.lock();
            let child_inner = child.lock();
            let parent_base = parent_inner.base.as_ref().expect("parent base");
            let child_base = child_inner.base.as_ref().expect("child base");
            assert!(Arc::ptr_eq(parent_base, child_base));
            assert_eq!(parent_inner.delta, child_inner.delta);
            assert_eq!(
                parent_inner.source_origin_paths,
                child_inner.source_origin_paths
            );
            assert_eq!(
                parent_inner.base_authoritative,
                child_inner.base_authoritative
            );
        }

        child.upsert(b"/child-only", blob_entry());
        wt.remove(b"/base");
        child.remove(b"/source");

        assert!(wt.lookup(b"/child-only").is_none());
        assert!(child.lookup(b"/base").is_some());
        assert_eq!(
            child.lookup_raw(b"/source").map(|entry| entry.kind),
            Some(EntryKind::Deleted)
        );
        assert!(wt.lookup(b"/source").is_some());
    }

    fn assert_children_index_parity(wt: &WorkingTree) {
        let mut inner = wt.lock();
        for dir in [b"/".as_slice(), b"/a", b"//a", b"/a/b", b"/new", b"bare"] {
            let mut expected_malformed = BTreeSet::new();
            let expected = WorkingTree::children_of_locked_with_malformed_legacy(
                &inner,
                dir,
                &mut expected_malformed,
            );
            let records = indexed_children_locked(&mut inner, dir);
            let mut actual_malformed = BTreeSet::new();
            let actual: Vec<(Vec<u8>, Entry)> = records
                .into_iter()
                .map(|record| {
                    if record.malformed {
                        actual_malformed.insert(record.name.clone());
                    }
                    (record.name.clone(), record.entry)
                })
                .collect();
            assert_eq!(actual, expected, "children mismatch at {dir:?}");
            assert_eq!(
                actual_malformed, expected_malformed,
                "malformed mismatch at {dir:?}"
            );
        }
    }

    #[test]
    fn children_index_matches_legacy_on_mixed_malformed_paths() {
        let wt = WorkingTree::new();
        let mut base = BTreeMap::new();
        for path in [
            b"/a".as_slice(),
            b"/a/b",
            b"/a/b/c",
            b"//a",
            b"//a/b",
            b"/z",
            b"bare",
            b"/trail/",
        ] {
            base.insert(path.to_vec(), tree_entry());
        }
        wt.set_base(base);
        wt.upsert(b"//a", tree_entry());
        wt.upsert(b"/new", blob_entry());
        wt.remove(b"/a/b/c");
        assert_children_index_parity(&wt);
        wt.rename_dir(b"/a", b"/");
        assert_children_index_parity(&wt);
        wt.fold_into_base();
        assert_children_index_parity(&wt);
    }

    #[test]
    fn stale_reuse_epoch_drops_incremental_result() {
        let wt = WorkingTree::new();
        wt.set_base([(b"/a".to_vec(), tree_entry())].into_iter().collect());
        wt.note_serialized([(b"/".to_vec(), ZERO_HASH)].into_iter().collect());
        wt.upsert(b"/a/b", tree_entry());
        let ctx = wt.serialize_dirs_context().expect("reuse context");
        wt.set_base([(b"/new".to_vec(), tree_entry())].into_iter().collect());
        wt.note_serialized([(b"/new".to_vec(), ZERO_HASH)].into_iter().collect());
        wt.note_serialized_incremental(
            &ctx.cache,
            [(b"/stale".to_vec(), ZERO_HASH)].into_iter().collect(),
            Vec::new(),
        );
        assert_eq!(
            wt.reuse_cache_keys(),
            vec![b"/new".to_vec()],
            "an extraction from the old base must not mutate the new epoch"
        );
    }

    #[test]
    fn randomized_parity_vs_reference_model() {
        // Port of test_working_tree_delta.cpp's RefModel test: 5000 ops,
        // seeds 42 and 1337. Model: pre-authority removes leave whiteouts,
        // post-authority removes follow base/source-origin visibility.
        for seed in [42u64, 1337u64] {
            let mut rng = XorShift(seed);
            let wt = WorkingTree::new();
            let mut model_base: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
            let mut model_delta: BTreeMap<Vec<u8>, Option<Entry>> = BTreeMap::new();
            // phase 1: pre-authoritative ops
            for _ in 0..2000 {
                let p = format!("/p{}", rng.next() % 50).into_bytes();
                if rng.next() % 3 == 0 {
                    wt.remove(&p);
                    model_delta.insert(p, None);
                } else {
                    let e = blob_entry();
                    wt.upsert(&p, e);
                    model_delta.insert(p, Some(e));
                }
            }
            // publish base
            let mut merged = model_base.clone();
            // NOTE: brief literally had `model_delta.drain()`, but
            // BTreeMap::drain is unstable/nightly-only on Rust 1.94.0 stable.
            // `std::mem::take` is the stable idiom with identical semantics:
            // empty the map, yield all entries by value. (See report.)
            for (p, v) in std::mem::take(&mut model_delta) {
                match v {
                    Some(e) => {
                        merged.insert(p, e);
                    }
                    None => {
                        merged.remove(&p);
                    }
                }
            }
            wt.set_base(merged.clone());
            model_base = merged;
            let mut origins: std::collections::BTreeSet<Vec<u8>> = Default::default();
            // phase 2: post-authoritative ops
            for _ in 0..3000 {
                let p = format!("/q{}", rng.next() % 60).into_bytes();
                match rng.next() % 4 {
                    0 => {
                        wt.remove(&p);
                        let in_base = model_base.contains_key(&p);
                        if !in_base && !origins.contains(&p) {
                            model_delta.remove(&p);
                        } else {
                            model_delta.insert(p, None);
                        }
                    }
                    1 => {
                        let e = blob_entry();
                        wt.insert_source(&p, e);
                        origins.insert(p.clone());
                        model_delta.insert(p, Some(e));
                    }
                    _ => {
                        let e = blob_entry();
                        wt.upsert(&p, e);
                        model_delta.insert(p, Some(e));
                    }
                }
            }
            // compare full iteration
            let mut expected: Vec<(Vec<u8>, Option<EntryKind>)> = Vec::new();
            for (p, e) in model_base.iter() {
                expected.push((p.clone(), Some(e.kind)));
            }
            for (p, v) in model_delta.iter() {
                let kind = v.map(|e| e.kind).unwrap_or(EntryKind::Deleted);
                // delta wins
                if let Some(slot) = expected.iter_mut().find(|(ep, _)| ep == p) {
                    slot.1 = Some(kind);
                } else {
                    expected.push((p.clone(), Some(kind)));
                }
            }
            expected.sort();
            let mut actual: Vec<(Vec<u8>, Option<EntryKind>)> = Vec::new();
            wt.for_each_including_deleted(&mut |p, e| actual.push((p.to_vec(), Some(e.kind))));
            assert_eq!(actual, expected, "seed {seed}: iteration parity");
        }
    }

    struct XorShift(u64);
    impl XorShift {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }

    // Live-tree Merkle prep: base_root exists only for rebuild publications.
    // new(), set_base and fold_into_base all leave it None, so
    // merkle_snapshot answers None even though the base is authoritative.
    #[test]
    fn base_root_is_none_without_a_rebuild_publication() {
        let wt = WorkingTree::new();
        assert_eq!(wt.base_root_for_test(), None);
        assert_eq!(wt.merkle_snapshot(), None);

        let mut base = BTreeMap::new();
        base.insert(b"/d".to_vec(), tree_entry());
        wt.set_base(base);
        assert_eq!(wt.base_root_for_test(), None);
        assert_eq!(wt.merkle_snapshot(), None, "authoritative but rootless");

        wt.upsert(b"/d/f", blob_entry());
        wt.fold_into_base();
        assert_eq!(wt.base_root_for_test(), None);
        assert_eq!(wt.merkle_snapshot(), None, "fold clears the root identity");
    }
}

#[cfg(test)]
mod link_tests {
    use super::update_link_group_with_resolver;
    use crate::attrs::{read_inode_id, AttrsBlock};
    use crate::hash::{object_hash, Hash};
    use crate::object_store::ObjectStore;
    use crate::working_tree::{Entry, EntryKind, WorkingTree};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Barrier,
    };

    fn tmp() -> (tempfile::TempDir, ObjectStore) {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::new(d.path());
        s.init_layout().unwrap();
        (d, s)
    }

    /// An attrs block carrying a group id AND the `agentvfs.shared` marker —
    /// the group scan discriminates on the marker (plain entries carry a
    /// bare id and never scan).
    fn shared_block(s: &ObjectStore, id: Hash) -> Hash {
        crate::attrs::write_attrs_block(
            s,
            &AttrsBlock {
                xattrs: vec![(crate::attrs::XATTR_SHARED.to_vec(), vec![])],
                device: None,
                inode_id: Some(id),
            },
        )
        .unwrap()
    }

    #[test]
    fn shared_inode_id_defines_the_group() {
        // Phase 14 semantics: a hardlink group IS the set of live entries
        // carrying the same inode id. The id is an opaque minted value —
        // stable for the group's whole life (membership changes never
        // re-derive it); two independent files with identical content carry
        // distinct ids because their creation paths differ (attrs.rs
        // derive_inode_id tests pin that side).
        let (_d, s) = tmp();
        let content = object_hash(b"blob", b"data");
        let gid = Hash([7; 32]);
        let attrs = shared_block(&s, gid);
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        for m in [b"/a".to_vec(), b"/b".to_vec()] {
            wt.upsert(
                &m,
                Entry {
                    kind: EntryKind::Blob,
                    hash: content,
                    mode: 0o100644,
                    uid: 0,
                    gid: 0,
                    attrs: Some(attrs),
                },
            );
        }
        assert_eq!(crate::working_tree::link_count(&wt, &s, b"/a").unwrap(), 2);
        // an entry with a different id — same content, marked shared too —
        // is NOT a member
        let other = shared_block(&s, Hash([8; 32]));
        wt.upsert(
            b"/c",
            Entry {
                kind: EntryKind::Blob,
                hash: content,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: Some(other),
            },
        );
        assert_eq!(crate::working_tree::link_count(&wt, &s, b"/a").unwrap(), 2);
        assert_eq!(crate::working_tree::link_count(&wt, &s, b"/c").unwrap(), 1);
    }

    #[test]
    fn write_through_one_path_updates_all_members() {
        let (_d, s) = tmp();
        let content = object_hash(b"blob", b"shared");
        let members = [b"/a".to_vec(), b"/usr/bin/b".to_vec(), b"/c".to_vec()];
        let gid = Hash([7; 32]);
        let attrs = shared_block(&s, gid);
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        for m in &members {
            wt.upsert(
                m,
                Entry {
                    kind: EntryKind::Blob,
                    hash: content,
                    mode: 0o100644,
                    uid: 0,
                    gid: 0,
                    attrs: Some(attrs),
                },
            );
        }
        assert_eq!(crate::working_tree::link_count(&wt, &s, b"/a").unwrap(), 3);
        let newc = object_hash(b"blob", b"edited");
        let n = crate::working_tree::update_link_group(&wt, &s, b"/usr/bin/b", newc).unwrap();
        assert_eq!(n, 3);
        for m in &members {
            assert_eq!(
                wt.lookup(m).unwrap().hash,
                newc,
                "{:?} not updated",
                String::from_utf8_lossy(m)
            );
        }
    }

    #[test]
    fn unlink_one_member_keeps_rest_of_group() {
        let (_d, s) = tmp();
        let content = object_hash(b"blob", b"shared");
        let members = [b"/a".to_vec(), b"/b".to_vec(), b"/c".to_vec()];
        let gid = Hash([7; 32]);
        let attrs = shared_block(&s, gid);
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        for m in &members {
            wt.upsert(
                m,
                Entry {
                    kind: EntryKind::Blob,
                    hash: content,
                    mode: 0o100644,
                    uid: 0,
                    gid: 0,
                    attrs: Some(attrs),
                },
            );
        }
        wt.remove(b"/b");
        assert_eq!(crate::working_tree::link_count(&wt, &s, b"/a").unwrap(), 2);
        // write still propagates to the surviving members only
        let newc = object_hash(b"blob", b"v2");
        assert_eq!(
            crate::working_tree::update_link_group(&wt, &s, b"/c", newc).unwrap(),
            2
        );
        assert_eq!(wt.lookup(b"/a").unwrap().hash, newc);
        assert!(wt.lookup(b"/b").is_none());
    }

    #[test]
    fn ungrouped_path_updates_only_itself() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        wt.upsert(
            b"/solo",
            Entry {
                kind: EntryKind::Blob,
                hash: object_hash(b"blob", b"x"),
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
        let n =
            crate::working_tree::update_link_group(&wt, &s, b"/solo", object_hash(b"blob", b"y"))
                .unwrap();
        assert_eq!(n, 1);
        assert!(read_inode_id(&s, &wt.lookup(b"/solo").unwrap())
            .unwrap()
            .is_none());
    }

    #[test]
    fn group_update_is_atomic_against_concurrent_unlink() {
        let wt = Arc::new(WorkingTree::new());
        wt.set_base(Default::default());
        let old_hash = object_hash(b"blob", b"old");
        let new_hash = object_hash(b"blob", b"new");
        let group = Hash([9; 32]);
        let attrs_a = Hash([1; 32]);
        let attrs_b = Hash([2; 32]);
        let make_entry = |attrs| Entry {
            kind: EntryKind::Blob,
            hash: old_hash,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: Some(attrs),
        };
        wt.upsert(b"/a", make_entry(attrs_a));
        wt.upsert(b"/b", make_entry(attrs_b));

        // Pause group resolution while the updater owns the tree lock. The
        // remover announces that it is about to call remove(), then blocks on
        // that same lock. Therefore the only valid ordering is: complete the
        // entire group update, then unlink /b. A stale snapshot implementation
        // would be able to reinsert /b after the unlink.
        let scan_reached = Arc::new(Barrier::new(2));
        let remove_attempted = Arc::new(AtomicBool::new(false));
        let remove_tree = Arc::clone(&wt);
        let remove_barrier = Arc::clone(&scan_reached);
        let remove_flag = Arc::clone(&remove_attempted);
        let remover = std::thread::spawn(move || {
            remove_barrier.wait();
            remove_flag.store(true, Ordering::SeqCst);
            remove_tree.remove(b"/b");
        });

        let update_barrier = Arc::clone(&scan_reached);
        let update_flag = Arc::clone(&remove_attempted);
        let updated = update_link_group_with_resolver(
            &wt,
            b"/a",
            new_hash,
            |entry| -> crate::error::Result<Option<Hash>> {
                if entry.attrs == Some(attrs_b) {
                    update_barrier.wait();
                    while !update_flag.load(Ordering::SeqCst) {
                        std::thread::yield_now();
                    }
                }
                Ok(Some(group))
            },
        )
        .unwrap();
        remover.join().unwrap();

        assert_eq!(updated, 2);
        assert_eq!(wt.lookup(b"/a").unwrap().hash, new_hash);
        assert!(wt.lookup(b"/b").is_none());
    }

    #[test]
    fn missing_member_attrs_abort_update_and_link_count() {
        let (_d, s) = tmp();
        let content = object_hash(b"blob", b"shared");
        let new_content = object_hash(b"blob", b"edited");
        let gid = Hash([7; 32]);
        let attrs_a = crate::attrs::write_attrs_block(
            &s,
            &AttrsBlock {
                xattrs: vec![
                    (b"user.a".to_vec(), b"1".to_vec()),
                    (crate::attrs::XATTR_SHARED.to_vec(), vec![]),
                ],
                device: None,
                inode_id: Some(gid),
            },
        )
        .unwrap();
        let attrs_b = crate::attrs::write_attrs_block(
            &s,
            &AttrsBlock {
                xattrs: vec![
                    (b"user.b".to_vec(), b"2".to_vec()),
                    (crate::attrs::XATTR_SHARED.to_vec(), vec![]),
                ],
                device: None,
                inode_id: Some(gid),
            },
        )
        .unwrap();
        assert_ne!(attrs_a, attrs_b);

        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        let make_entry = |attrs| Entry {
            kind: EntryKind::Blob,
            hash: content,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: Some(attrs),
        };
        wt.upsert(b"/a", make_entry(attrs_a));
        wt.upsert(b"/b", make_entry(attrs_b));
        std::fs::remove_file(s.object_path(&attrs_b)).unwrap();

        assert!(crate::working_tree::update_link_group(&wt, &s, b"/a", new_content).is_err());
        assert_eq!(wt.lookup(b"/a").unwrap().hash, content);
        assert_eq!(wt.lookup(b"/b").unwrap().hash, content);
        assert!(crate::working_tree::link_count(&wt, &s, b"/a").is_err());
    }

    #[test]
    fn hardlink_rename_is_noop_but_identical_files_are_not_conflated() {
        let (_d, s) = tmp();
        let content = object_hash(b"blob", b"same bytes");
        let gid = Hash([7; 32]);
        let attrs_a = crate::attrs::write_attrs_block(
            &s,
            &AttrsBlock {
                xattrs: vec![
                    (b"user.a".to_vec(), b"1".to_vec()),
                    (crate::attrs::XATTR_SHARED.to_vec(), vec![]),
                ],
                device: None,
                inode_id: Some(gid),
            },
        )
        .unwrap();
        let attrs_b = crate::attrs::write_attrs_block(
            &s,
            &AttrsBlock {
                xattrs: vec![
                    (b"user.b".to_vec(), b"2".to_vec()),
                    (crate::attrs::XATTR_SHARED.to_vec(), vec![]),
                ],
                device: None,
                inode_id: Some(gid),
            },
        )
        .unwrap();
        assert_ne!(attrs_a, attrs_b);

        let linked = WorkingTree::new();
        linked.set_base(Default::default());
        let linked_entry = |attrs| Entry {
            kind: EntryKind::Blob,
            hash: content,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: Some(attrs),
        };
        linked.upsert(b"/a", linked_entry(attrs_a));
        linked.upsert(b"/b", linked_entry(attrs_b));
        linked.rename_entry_with_store(&s, b"/a", b"/b").unwrap();
        assert!(linked.lookup(b"/a").is_some());
        assert!(linked.lookup(b"/b").is_some());
        assert_eq!(
            crate::working_tree::link_count(&linked, &s, b"/a").unwrap(),
            2
        );

        // Same content and the same attrs object are insufficient evidence of
        // inode identity when the attrs block has no inode id record.
        let plain_attrs = crate::attrs::write_attrs_block(
            &s,
            &AttrsBlock {
                xattrs: vec![(b"user.same".to_vec(), b"value".to_vec())],
                device: None,
                inode_id: None,
            },
        )
        .unwrap();
        let separate = WorkingTree::new();
        separate.set_base(Default::default());
        let separate_entry = Entry {
            kind: EntryKind::Blob,
            hash: content,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: Some(plain_attrs),
        };
        separate.upsert(b"/a", separate_entry);
        separate.upsert(b"/b", separate_entry);
        separate.rename_entry_with_store(&s, b"/a", b"/b").unwrap();
        assert!(separate.lookup(b"/a").is_none());
        assert!(separate.lookup(b"/b").is_some());
    }
}

#[cfg(test)]
mod lazy_tests {
    use super::*;
    use crate::hash::object_hash;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct MockLoader {
        pages: Mutex<HashMap<Hash, PageMap>>,
        calls: AtomicUsize,
        corrupt: Mutex<Option<Hash>>,
    }

    impl MockLoader {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn reset_calls(&self) {
            self.calls.store(0, Ordering::SeqCst);
        }
    }

    impl BasePageSource for MockLoader {
        fn load_page(&self, hash: &Hash) -> std::io::Result<PageMap> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.corrupt.lock().unwrap().as_ref() == Some(hash) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "corrupt page",
                ));
            }
            self.pages
                .lock()
                .unwrap()
                .get(hash)
                .cloned()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "missing page"))
        }
    }

    fn hash_for(name: &str) -> Hash {
        object_hash(b"tree", name.as_bytes())
    }

    fn entry(kind: EntryKind, hash: Hash) -> Entry {
        Entry {
            kind,
            hash,
            mode: 0,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }

    fn fixture() -> (Arc<MockLoader>, Hash, Hash, Hash, Entry) {
        let loader = Arc::new(MockLoader::default());
        let root = hash_for("root");
        let dir = hash_for("dir");
        let nested = hash_for("nested");
        let leaf = entry(EntryKind::Blob, object_hash(b"blob", b"leaf"));
        let root_file = entry(EntryKind::Blob, object_hash(b"blob", b"root-file"));
        loader.pages.lock().unwrap().insert(
            root,
            BTreeMap::from([
                (b"dir".to_vec(), entry(EntryKind::Tree, dir)),
                (b"root-file".to_vec(), root_file),
            ]),
        );
        loader.pages.lock().unwrap().insert(
            dir,
            BTreeMap::from([
                (b"nested".to_vec(), entry(EntryKind::Tree, nested)),
                (b"gone".to_vec(), entry(EntryKind::Deleted, ZERO_HASH)),
            ]),
        );
        loader
            .pages
            .lock()
            .unwrap()
            .insert(nested, BTreeMap::from([(b"leaf".to_vec(), leaf)]));
        (loader, root, dir, nested, leaf)
    }

    #[test]
    fn lazy_lookup_loads_only_path_pages_and_negative_stops_at_parent() {
        let (loader, root, _, _, leaf) = fixture();
        let tree = WorkingTree::new();
        tree.attach_lazy_with_capacity(root, loader.clone(), 1024)
            .unwrap();
        assert_eq!(loader.calls(), 1, "attach validates only the root page");
        loader.reset_calls();

        assert_eq!(tree.lookup_lazy(b"/dir/nested/leaf").unwrap(), Some(leaf));
        assert_eq!(
            loader.calls(),
            2,
            "dir and nested are loaded after the cached root"
        );
        assert_eq!(tree.lookup_lazy(b"/dir/nested/leaf").unwrap(), Some(leaf));
        assert_eq!(loader.calls(), 2, "the second lookup is cached");

        let negative = WorkingTree::new();
        negative
            .attach_lazy_with_capacity(root, loader.clone(), 1024)
            .unwrap();
        loader.reset_calls();
        assert_eq!(negative.lookup_lazy(b"/dir/missing").unwrap(), None);
        assert_eq!(
            loader.calls(),
            1,
            "a negative needs only its uncached parent page"
        );
        assert_eq!(negative.lookup_lazy(b"/dir/file/child").unwrap(), None);
    }

    #[test]
    fn lazy_children_merge_one_page_with_delta() {
        let (loader, root, _, _, _) = fixture();
        let tree = WorkingTree::new();
        tree.attach_lazy_with_capacity(root, loader.clone(), 1024)
            .unwrap();
        loader.reset_calls();
        tree.upsert(b"/dir/local", entry(EntryKind::Blob, hash_for("local")));

        let children = tree.children_lazy(b"/dir").unwrap();
        assert_eq!(loader.calls(), 1, "only the uncached dir page, not nested");
        assert_eq!(
            children
                .keys()
                .map(|name| name.as_slice())
                .collect::<Vec<_>>(),
            vec![
                b"gone".as_slice(),
                b"local".as_slice(),
                b"nested".as_slice()
            ]
        );
        assert_eq!(
            children.get(b"local".as_slice()).unwrap().kind,
            EntryKind::Blob
        );
        assert_eq!(
            children.get(b"gone".as_slice()).unwrap().kind,
            EntryKind::Deleted
        );
        assert!(tree.children_lazy(b"/dir/nope/deeper").unwrap().is_empty());
    }

    #[test]
    fn materialize_matches_eager_map_and_preserves_delta() {
        let (loader, root, dir, nested, leaf) = fixture();
        let tree = WorkingTree::new();
        tree.attach_lazy_with_capacity(root, loader.clone(), 1024)
            .unwrap();
        tree.upsert(b"/pending", entry(EntryKind::Blob, hash_for("pending")));
        loader.reset_calls();

        tree.materialize_base().unwrap();
        assert_eq!(loader.calls(), 2, "only the unopened dir and nested pages");
        let Some((_, base, delta)) = tree.merkle_snapshot() else {
            panic!("lazy materialization must install an eager base")
        };
        let expected = BTreeMap::from([
            (b"/dir".to_vec(), entry(EntryKind::Tree, dir)),
            (b"/dir/gone".to_vec(), entry(EntryKind::Deleted, ZERO_HASH)),
            (b"/dir/nested".to_vec(), entry(EntryKind::Tree, nested)),
            (b"/dir/nested/leaf".to_vec(), leaf),
            (
                b"/root-file".to_vec(),
                entry(EntryKind::Blob, object_hash(b"blob", b"root-file")),
            ),
        ]);
        assert_eq!(*base, expected);
        assert!(delta.contains_key(b"/pending".as_slice()));
        assert!(tree.lookup(b"/dir/nested/leaf").is_some());
        tree.materialize_base().unwrap();
        assert_eq!(loader.calls(), 2, "an eager base never re-materializes");

        let clone = tree.clone();
        clone.materialize_base().unwrap();
        assert_eq!(loader.calls(), 2, "clones share immutable pages");
    }

    #[test]
    fn missing_corrupt_and_cycle_fail_without_publishing_partial_state() {
        let (loader, root, _, nested, _) = fixture();
        let tree = WorkingTree::new();
        tree.attach_lazy_with_capacity(root, loader.clone(), 1024)
            .unwrap();
        loader.pages.lock().unwrap().remove(&nested);
        assert_eq!(
            tree.lookup_lazy(b"/dir/nested/leaf").unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert_eq!(
            tree.materialize_base().unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(!tree.lazy_is_materialized_for_test());

        *loader.corrupt.lock().unwrap() = Some(nested);
        assert_eq!(
            tree.materialize_base().unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(!tree.lazy_is_materialized_for_test());

        *loader.corrupt.lock().unwrap() = None;
        loader.pages.lock().unwrap().insert(
            root,
            BTreeMap::from([(b"loop".to_vec(), entry(EntryKind::Tree, root))]),
        );
        let cycle = WorkingTree::new();
        cycle
            .attach_lazy_with_capacity(root, loader.clone(), 1024)
            .unwrap();
        let error = cycle.materialize_base().unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{error:?}");
    }

    #[test]
    fn lazy_bounded_cache_evicts_lru_and_reloads_correctly() {
        let (loader, root, _, _, leaf) = fixture();
        let tree = WorkingTree::new();
        tree.attach_lazy_with_capacity(root, loader.clone(), 2)
            .unwrap();
        loader.reset_calls();

        assert_eq!(tree.lookup_lazy(b"/dir/nested/leaf").unwrap(), Some(leaf));
        assert_eq!(loader.calls(), 2);
        assert_eq!(tree.lazy_page_cache_len_for_test(), Some(2));
        assert_eq!(
            tree.lookup_lazy(b"/root-file").unwrap().unwrap().kind,
            EntryKind::Blob
        );
        assert_eq!(loader.calls(), 3, "the three-page path evicted the root");
        assert_eq!(tree.lazy_page_cache_len_for_test(), Some(2));
        assert!(tree.lookup_lazy(b"/root-file").unwrap().is_some());
        assert_eq!(loader.calls(), 3, "a cache hit does not reload the root");

        assert_eq!(tree.lookup_lazy(b"/dir/nested/leaf").unwrap(), Some(leaf));
        assert_eq!(
            loader.calls(),
            5,
            "evicted dir and nested pages reload exactly once"
        );
        assert_eq!(tree.lazy_page_cache_len_for_test(), Some(2));
    }

    #[test]
    fn lazy_cap_one_retries_failures_and_materializes_with_pending_delta() {
        let (loader, root, _, nested, leaf) = fixture();
        let tree = WorkingTree::new();
        tree.attach_lazy_with_capacity(root, loader.clone(), 1)
            .unwrap();
        *loader.corrupt.lock().unwrap() = Some(nested);
        loader.reset_calls();

        assert_eq!(
            tree.lookup_lazy(b"/dir/nested/leaf").unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(tree.lazy_page_cache_len_for_test(), Some(1));
        let failed_calls = loader.calls();
        *loader.corrupt.lock().unwrap() = None;
        assert_eq!(tree.lookup_lazy(b"/dir/nested/leaf").unwrap(), Some(leaf));
        assert!(
            loader.calls() > failed_calls,
            "a failed page load is never cached"
        );
        assert_eq!(tree.lazy_page_cache_len_for_test(), Some(1));

        tree.upsert(b"/pending", entry(EntryKind::Blob, hash_for("pending")));
        loader.reset_calls();
        tree.materialize_base().unwrap();
        assert_eq!(loader.calls(), 3, "cap one reloads each uncached ancestor");
        assert!(tree.lazy_is_materialized_for_test());
        assert_eq!(tree.lookup_lazy(b"/dir/nested/leaf").unwrap(), Some(leaf));
        let (_, _, delta) = tree.merkle_snapshot().unwrap();
        assert!(delta.contains_key(b"/pending".as_slice()));
    }
}

#[cfg(test)]
mod lazy_commit_tests {
    use super::*;
    use crate::repository::Repository;
    use crate::tree_serialize::{rebuild_working_tree, serialize_working_tree_v2};
    use crate::workspace::Deployment;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingStore {
        source: StorePageSource,
        calls: AtomicUsize,
    }

    impl CountingStore {
        fn new(store: Arc<ObjectStore>) -> Self {
            Self {
                source: StorePageSource::new(store),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn reset(&self) {
            self.calls.store(0, Ordering::SeqCst);
        }
    }

    impl BasePageSource for CountingStore {
        fn load_page(&self, hash: &Hash) -> std::io::Result<PageMap> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.source.load_page(hash)
        }
    }

    #[test]
    fn first_lazy_commit_is_eager_and_second_reuses_the_complete_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ObjectStore::new_pack(&tmp.path().join("store"));
        store.init_layout().unwrap();
        let repo = Arc::new(Repository::new(store));
        let workspace = repo
            .workspace_create("main", None, Deployment::Host)
            .unwrap();
        workspace.write_blob(b"/dir/base", b"base").unwrap();
        let base = workspace.commit(&Default::default()).unwrap().commit;
        let root = repo.store().tree_root_for_ref(&base).unwrap();
        let source = Arc::new(CountingStore::new(repo.store_arc()));
        let lazy = WorkingTree::new();
        lazy.attach_lazy_with_capacity(root, source.clone(), 1024)
            .unwrap();

        let entry = Entry {
            kind: EntryKind::Blob,
            hash: repo.store().write_blob(b"new").unwrap(),
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        };
        lazy.upsert(b"/new", entry);
        source.reset();
        let lazy_root = serialize_working_tree_v2(&lazy, repo.store(), &mut Vec::new(), None)
            .expect("first lazy commit must use the full fallback");
        let first_calls = source.calls();

        let eager = WorkingTree::new();
        rebuild_working_tree(&root, repo.store(), &eager).unwrap();
        eager.upsert(b"/new", entry);
        let eager_root = serialize_working_tree_v2(&eager, repo.store(), &mut Vec::new(), None)
            .expect("eager oracle");
        assert_eq!(lazy_root, eager_root);
        assert!(first_calls > 0, "the first lazy commit must walk the base");

        let second = Entry {
            hash: repo.store().write_blob(b"second").unwrap(),
            ..entry
        };
        lazy.upsert(b"/second", second);
        source.reset();
        let second_root = serialize_working_tree_v2(&lazy, repo.store(), &mut Vec::new(), None)
            .expect("second lazy commit must use the complete reuse cache");
        let second_calls = source.calls();
        assert!(
            second_calls < first_calls,
            "second commit must not re-read the whole base"
        );
        eager.upsert(b"/second", second);
        let eager_second = serialize_working_tree_v2(&eager, repo.store(), &mut Vec::new(), None)
            .expect("second eager oracle");
        assert_eq!(second_root, eager_second);
    }
}
