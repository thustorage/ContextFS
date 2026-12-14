//! Inode table: nodeid allocation, identity keys, FORGET refcounting, and the
//! generation machinery. Phase 3 of the AgentVFS design
//! (docs/superpowers/specs/2026-07-29-agentvfs-phase3-filesystem-design.md).
//!
//! Nodeids are u64 allocated from a monotonic counter starting at 2;
//! [`ROOT_ID`] = 1 is the mount root. Nodeids are never reused: a nodeid is
//! retired only when its node is deleted (unlink/rename-over) and its
//! counters drain. u64 does not wrap in practice; on exhaustion the table
//! returns EMFILE rather than wrapping.
//!
//! Identity keys (one node per *file*, not per *path*):
//!   - base-backed node -> [`NodeKey::Base`] (RAFS hardlinks share one ino,
//!     so image hardlinks alias to one node);
//!   - overlay node     -> [`NodeKey::Overlay`] keyed by the entry's Phase 14
//!     inode id (minted at creation, stored in the attrs side-table, and
//!     propagated to hardlink members at `link()`, so group members alias to
//!     one node). The id is invariant under rename — a rename therefore does
//!     ZERO identity-table work (Phase 14, the multi-worker race fix: a
//!     resolve racing a rename computes the same key from the moved entry's
//!     attrs before and after the move).
//!
//! Refcount discipline: a positive lookup and the create-family replies take
//! one ref; readdirplus takes one ref per returned child; plain readdir takes
//! none. `forget` subtracts saturating — a mismatch is logged, never a panic
//! (the count is guest-controlled). A DELETED node is evicted when
//! `nlookup == 0 && open_handles == 0`; a forget landing while handles are
//! open leaves a zombie that the last `release` re-checks. A LIVE node is
//! never evicted: the nodeid is the guest-visible st_ino, and inode-number
//! stability for a live path is required POSIX behavior (git's merge
//! cleanliness check compares st_ino against the index record — a recycled
//! nodeid reads as a phantom local modification; gate14 v8rel). The table is
//! therefore bounded by the live tree plus not-yet-drained deleted zombies.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::hash::Hash;
use crate::working_tree::Entry as WtEntry;

/// FUSE root nodeid (`FUSE_ROOT_ID`).
pub const ROOT_ID: u64 = 1;

/// Identity key of a node (the reverse map), one node per *file*.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NodeKey {
    /// Base-backed node, keyed by RAFS inode number.
    Base(u64),
    /// Overlay node, keyed by the entry's inode id (attrs side-table tag 4).
    /// Invariant under rename — the id rides the entry, not the path.
    Overlay(Hash),
    /// Overlay node whose id is SHARED by ≥2 live entries (a hardlink
    /// group). Same id space as `Overlay` — the variant only mirrors the
    /// entry's `agentvfs.shared` marker so `sever_node` (survivor scan) and
    /// `overlay_stat` (nlink) can discriminate groups without a tree scan.
    /// Flips `Overlay` → `OverlayShared` at `link()` and back when the
    /// group shrinks to one member, always inside the identity-lock
    /// section; the id VALUE never changes.
    OverlayShared(Hash),
}

/// Where a node's content and attributes are read from. Flips from `Base` to
/// `Overlay` in place on copy-up; nodeid and lookup state are preserved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backing {
    /// Reads go to the RAFS image (by inode number, rename-proof).
    Base(u64),
    /// Reads go to the CAS via the WorkingTree entry at `Node::path`.
    Overlay,
}

/// One inode-table entry. Cloned freely: the table never hands out references
/// past its mutex, so every accessor returns an owned snapshot.
///
/// Serde (Phase 6): the whole node rides the fork state blob verbatim —
/// generations restored exactly, never bumped (the tree is byte-identical at
/// the fork boundary, so equal generations are correct and keep the kernel's
/// caches valid across the fork).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    /// Nodeid.
    pub id: u64,
    /// Identity key (reverse-map index).
    pub key: NodeKey,
    /// Current path from the mount root (WorkingTree convention: `/a/b`,
    /// root `/`). Re-pointed by renames and by fresh alias lookups.
    pub path: Vec<u8>,
    /// RAFS-side resolution path: where the base fallback looks this node up
    /// in the image. Equals `path` except under a renamed base directory,
    /// where it keeps pointing at the pre-rename location (the base-prefix
    /// rule; the renamed dir itself anchors its `rafs_path` in the attrs
    /// side-table so it survives node eviction).
    pub rafs_path: Vec<u8>,
    /// Current content source.
    pub backing: Backing,
    /// Kernel lookup refs (lookup, readdirplus, create-family replies).
    pub nlookup: u64,
    /// Entry generation, started at 1; bumped per the spec's rules (content
    /// change, attribute change, link-count change, Phase 5 rollback).
    pub generation: u64,
    /// Open file/dir handles; keeps deleted-but-open and forget-while-open
    /// nodes resolvable.
    pub open_handles: u32,
    /// Unlinked/replaced while still open or looked up. Deleted nodes are
    /// dropped from the reverse map (their identity is retired) and stay
    /// reachable by nodeid only, until both counters drain.
    pub deleted: bool,
    /// Snapshot of the last live WorkingTree entry, taken at deletion time.
    /// Deleted overlay nodes serve getattr/readlink/read-fallback from it
    /// (their WorkingTree path is tombstoned). `None` for base-backed nodes,
    /// which read from the immutable image instead.
    pub deleted_entry: Option<WtEntry>,
    /// The entry's mtime was set by a guest SETATTR (file_update_time
    /// writeback or an explicit utimens): the commit path must keep the
    /// guest's value instead of stamping host-now — the guest's cached stat
    /// (and anything it recorded, e.g. git's index) holds exactly that
    /// value, and a daemon re-stamp reads as a phantom modification after a
    /// TTL-expired revalidation (the gate14 stash/pop race; the guest clock
    /// lags the host after a snapshot/restore, so the skew is seconds, not
    /// nanoseconds). Runtime-semantics flag; rides the fork state blob like
    /// the generation counter (defaults false for pre-field blobs).
    #[serde(default)]
    pub mtime_from_guest: bool,
    /// Phase 17 opendir cache: child-set mutation version, bumped by the
    /// create/unlink/rename-class ops on the resolved parent node (never by
    /// content/attr writes — the snapshot's `type_` reads only immutable
    /// file-type bits). Rides the fork state blob (the mtime_from_guest
    /// precedent: defaults 0 for pre-field blobs) so a forked child's
    /// versions continue from the parent's exactly.
    #[serde(default)]
    pub dir_version: u64,
    /// Phase 21 writable DAX: the node's content is mirrored by a
    /// daemon-owned flat scratch file (`<store>/dax-scratch/<id>`) so a
    /// DAX-marked file stays DAX-marked across copy-up and its guest window
    /// mappings target the scratch instead of the read-only blobcache. Set
    /// at the copy-up backing flip, inside that flip's identity section.
    /// Rides the fork state blob verbatim (the mtime_from_guest precedent:
    /// defaults false for pre-field blobs — accurate, a pre-v3 capture has
    /// no scratches); the scratch FILE is re-materialized from CAS content
    /// on demand (`dax_scratch_ensure`), never serialized.
    #[serde(default)]
    pub scratch: bool,
    /// Phase 17 opendir snapshot cache: the last opendir-built merged child
    /// list plus the (dir_version, tree epoch) it was built under. Served
    /// across opendirs while both counters match. Lifecycle is the node's:
    /// eviction (deleted+drained), `install`, and `clear` drop it with the
    /// node — exactly the invalidation boundary; `bump_dir_version` clears
    /// it eagerly, p81 `bump_and_patch` amends it in place. p72 A2: an
    /// installed slot holds one open-handle pin per
    /// entry nodeid (dropped wherever the slot drops) so fh==0 readdir
    /// pagination — no opendir handle to pin through — cannot lose a
    /// drain-evicted child between pages.
    /// Runtime-only: skipped from the fork state blob (a restored daemon
    /// rebuilds lazily; `restore_state`'s epoch bump stale-checks anything
    /// the install kept). Fork tests never arm the cache, so the Phase 6
    /// byte-exact state oracle is unaffected.
    #[serde(skip)]
    pub dir_cache: Option<DirCacheSlot>,
}

/// Phase 17 opendir cache payload (see `Node::dir_cache`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirCacheSlot {
    /// `Node::dir_version` at build time.
    pub version: u64,
    /// AgentVfs tree epoch at build time (rollback/restore boundary).
    pub epoch: u64,
    /// The merged child list (name, nodeid, dtype triples).
    pub entries: std::sync::Arc<Vec<DirSnapEntry>>,
}

/// One opendir-snapshot entry: merged child list record — name, nodeid,
/// dirent type. Lives in vfs.rs's `DirHandle` (serialized into the Phase 6
/// fork state blob — the kernel holds readdir cookies indexing it) and in
/// the Phase 17 `DirCacheSlot` (runtime-only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirSnapEntry {
    /// Child name (single path component).
    pub name: Vec<u8>,
    /// Child nodeid (pinned per open dir handle; never reused — monotone).
    pub nodeid: u64,
    /// `libc::DT_*` dirent type (from the mode's immutable file-type bits).
    pub type_: u32,
}

/// p81 (patch instead of drop): the exact child-set change a mutation op
/// applies to one parent dir, handed to `bump_and_patch` so the cached
/// snapshot is amended in place instead of dropped. Every variant carries
/// only what the caller already knows (the child name, its freshly
/// allocated/stable nodeid, its dtype) — no tree re-read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirCacheDelta {
    /// A child appeared under `name` (create/mkdir/mknod/symlink/link, or
    /// the rename destination). Pins the child nodeid like install does.
    Insert {
        /// Child name (single path component).
        name: Vec<u8>,
        /// Child nodeid (freshly allocated, or rename-stable).
        nodeid: u64,
        /// `libc::DT_*` dirent type (immutable file-type bits).
        dtype: u32,
    },
    /// A child left the child set under `name` (unlink/rmdir, or the rename
    /// source). Unpins the removed entry's nodeid like drop does.
    Remove {
        /// Child name (single path component).
        name: Vec<u8>,
    },
}

#[derive(Default)]
struct Inner {
    by_id: HashMap<u64, Node>,
    by_key: HashMap<NodeKey, u64>,
    /// Next candidate nodeid. Starts at 2 (root is 1); never decreases.
    next: u64,
    /// Total nodes ever allocated, root included. Monotone: the difference
    /// `allocated - live` counts retired nodeids (no-reuse auditing in the
    /// forget-stress test).
    allocated: u64,
}

/// `HashMap<u64, Node>` + `HashMap<NodeKey, u64>` under one `Mutex` (all
/// table ops are short; contention is not a Phase 3 concern). Lock order:
/// the table is always taken *before* WorkingTree and ObjectStore locks, and
/// table methods never touch the other two, so the order cannot invert.
pub struct InodeTable {
    inner: Mutex<Inner>,
}

impl InodeTable {
    /// A fresh table holding only the root node (nodeid 1, one lookup ref —
    /// the kernel owes exactly one forget at unmount).
    pub fn new(root_rafs_ino: u64) -> Self {
        let root = Node {
            id: ROOT_ID,
            key: NodeKey::Base(root_rafs_ino),
            path: b"/".to_vec(),
            rafs_path: b"/".to_vec(),
            backing: Backing::Base(root_rafs_ino),
            nlookup: 1,
            generation: 1,
            open_handles: 0,
            deleted: false,
            deleted_entry: None,
            mtime_from_guest: false,
            dir_version: 0,
            scratch: false,
            dir_cache: None,
        };
        let mut inner = Inner {
            next: ROOT_ID + 1,
            allocated: 1,
            ..Default::default()
        };
        inner.by_key.insert(root.key.clone(), ROOT_ID);
        inner.by_id.insert(ROOT_ID, root);
        Self {
            inner: Mutex::new(inner),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("InodeTable mutex poisoned")
    }

    /// Owned snapshot of a node by nodeid.
    pub fn get(&self, id: u64) -> Option<Node> {
        self.lock().by_id.get(&id).cloned()
    }

    /// Owned snapshot of a node by identity key.
    pub fn get_by_key(&self, key: &NodeKey) -> Option<Node> {
        let inner = self.lock();
        inner
            .by_key
            .get(key)
            .and_then(|id| inner.by_id.get(id))
            .cloned()
    }

    /// Get-or-allocate by identity key. On a hit the live node's path is
    /// re-pointed to the resolution's (`path`, `rafs_path`): for shared
    /// identities (image hardlinks, link groups) the most recent lookup path
    /// is the one copy-up must materialize. Deleted nodes are absent from the
    /// reverse map, so a hit is always a live node. `take_ref` adds one
    /// kernel lookup ref. Returns `(node, created)`; EMFILE on nodeid
    /// exhaustion (never wraps).
    pub fn get_or_alloc(
        &self,
        key: NodeKey,
        path: &[u8],
        rafs_path: &[u8],
        backing: Backing,
        take_ref: bool,
    ) -> std::io::Result<(Node, bool)> {
        let mut inner = self.lock();
        if let Some(id) = inner.by_key.get(&key).copied() {
            let node = inner.by_id.get_mut(&id).ok_or_else(|| {
                // Reverse map and forward map disagree — table bug, not
                // guest-reachable in practice; EIO, never a panic.
                std::io::Error::from_raw_os_error(libc::EIO)
            })?;
            if !node.deleted {
                node.path = path.to_vec();
                node.rafs_path = rafs_path.to_vec();
            }
            if take_ref {
                node.nlookup = node.nlookup.saturating_add(1);
            }
            return Ok((node.clone(), false));
        }
        if inner.next == u64::MAX {
            return Err(std::io::Error::from_raw_os_error(libc::EMFILE));
        }
        let id = inner.next;
        inner.next += 1;
        inner.allocated += 1;
        let node = Node {
            id,
            key: key.clone(),
            path: path.to_vec(),
            rafs_path: rafs_path.to_vec(),
            backing,
            nlookup: u64::from(take_ref),
            generation: 1,
            open_handles: 0,
            deleted: false,
            deleted_entry: None,
            mtime_from_guest: false,
            dir_version: 0,
            scratch: false,
            dir_cache: None,
        };
        inner.by_key.insert(key, id);
        inner.by_id.insert(id, node.clone());
        Ok((node, true))
    }

    /// One more kernel lookup ref on an existing node (dot-entry lookups).
    pub fn add_lookup(&self, id: u64) {
        let mut inner = self.lock();
        if let Some(node) = inner.by_id.get_mut(&id) {
            node.nlookup = node.nlookup.saturating_add(1);
        }
    }

    /// `forget(ino, n)`: subtract `n` lookup refs (saturating; a mismatch is
    /// logged, never a panic — the count is guest-controlled), then evict if
    /// both counters drained.
    pub fn forget(&self, id: u64, n: u64) {
        let mut inner = self.lock();
        let Some(node) = inner.by_id.get_mut(&id) else {
            // Forget for an unknown/evicted nodeid: guest-controlled, log only.
            eprintln!("agentvfs: forget for unknown nodeid {id} (n={n})");
            return;
        };
        if node.nlookup < n {
            eprintln!(
                "agentvfs: forget underflow on nodeid {id}: nlookup {} < {n}",
                node.nlookup
            );
        }
        node.nlookup = node.nlookup.saturating_sub(n);
        Self::evict_if_drained(&mut inner, id);
    }

    /// One more open handle on the node.
    pub fn open_handle(&self, id: u64) {
        let mut inner = self.lock();
        if let Some(node) = inner.by_id.get_mut(&id) {
            node.open_handles = node.open_handles.saturating_add(1);
        }
    }

    /// Pin a directory snapshot's nodes under one table lock acquisition.
    pub fn open_handles<'a>(&self, ids: impl IntoIterator<Item = &'a u64>) {
        let mut inner = self.lock();
        for id in ids {
            if let Some(node) = inner.by_id.get_mut(id) {
                node.open_handles = node.open_handles.saturating_add(1);
            }
        }
    }

    /// Release directory-snapshot pins under one table lock acquisition.
    pub fn close_handles<'a>(&self, ids: impl IntoIterator<Item = &'a u64>) {
        let mut inner = self.lock();
        for id in ids {
            let Some(node) = inner.by_id.get_mut(id) else {
                continue;
            };
            if node.open_handles == 0 {
                eprintln!("agentvfs: release without open on nodeid {id}");
            }
            node.open_handles = node.open_handles.saturating_sub(1);
            Self::evict_if_drained(&mut inner, *id);
        }
    }

    /// One fewer open handle; the last close re-checks eviction (zombie rule).
    pub fn close_handle(&self, id: u64) {
        let mut inner = self.lock();
        let Some(node) = inner.by_id.get_mut(&id) else {
            return;
        };
        if node.open_handles == 0 {
            eprintln!("agentvfs: release without open on nodeid {id}");
        }
        node.open_handles = node.open_handles.saturating_sub(1);
        Self::evict_if_drained(&mut inner, id);
    }

    /// Mark a node deleted (unlinked/replaced while open or looked up) and
    /// retire its identity key from the reverse map; the node stays resolvable
    /// by nodeid until both counters drain (and is evicted at once when they
    /// already have). `snapshot` is the last live WorkingTree entry for
    /// overlay nodes (`None` for base-backed nodes).
    pub fn mark_deleted(&self, id: u64, snapshot: Option<WtEntry>) {
        let mut inner = self.lock();
        if let Some(node) = inner.by_id.get_mut(&id) {
            if node.deleted {
                return;
            }
            node.deleted = true;
            node.deleted_entry = snapshot;
            let key = node.key.clone();
            inner.by_key.remove(&key);
        }
        Self::evict_if_drained(&mut inner, id);
    }

    /// Re-key a live node. The only surviving re-key transitions are the
    /// copy-up flip (`Base` -> `Overlay`) and the group-membership flips
    /// (`Overlay` <-> `OverlayShared`, same id — `link()` marks the entry
    /// shared; the last-but-one unlink unmarks it). Identity is otherwise
    /// rename-invariant. Reverse map updated, nodeid and lookup state
    /// unchanged; runs inside the caller's identity-lock section (Phase 14
    /// protocol).
    pub fn rekey(&self, id: u64, new_key: NodeKey) {
        let mut inner = self.lock();
        if let Some(node) = inner.by_id.get_mut(&id) {
            if node.deleted {
                return;
            }
            let old = std::mem::replace(&mut node.key, new_key.clone());
            inner.by_key.remove(&old);
            inner.by_key.insert(new_key, id);
        }
    }

    /// Flip the content source in place (copy-up). Nodeid and lookup state
    /// are preserved; all aliases see the flip.
    pub fn set_backing(&self, id: u64, backing: Backing) {
        let mut inner = self.lock();
        if let Some(node) = inner.by_id.get_mut(&id) {
            node.backing = backing;
        }
    }

    /// Re-point a live node's path (group-member re-pointing after unlink).
    /// Path-only: identity keys are rename-invariant (Phase 14), so no key
    /// work happens here.
    pub fn update_path(&self, id: u64, new_path: &[u8]) {
        let mut inner = self.lock();
        if let Some(node) = inner.by_id.get_mut(&id) {
            if node.deleted {
                return;
            }
            node.path = new_path.to_vec();
        }
    }

    /// Rename: rewrite the path prefix of every live node at or under `from`.
    /// Path-only (Phase 14): identity keys are keyed by inode id, which is
    /// rename-invariant, so this is a pure path-cache refresh — no reverse-
    /// map work. `rafs_path` is deliberately NOT rewritten — base content
    /// stays at the pre-rename location (the base-prefix rule). Generation
    /// is not bumped (identity and content are unchanged). Runs inside the
    /// rename's identity-lock section, so resolvers cannot observe a
    /// half-rewritten path set. Returns the number of nodes rewritten.
    pub fn rewrite_prefix(&self, from: &[u8], to: &[u8]) -> usize {
        let mut inner = self.lock();
        let mut moved: Vec<(u64, Vec<u8>)> = Vec::new();
        for (id, node) in inner.by_id.iter() {
            if node.deleted {
                continue;
            }
            let suffix = if node.path == from
                || (node.path.len() > from.len()
                    && node.path.starts_with(from)
                    && node.path.get(from.len()) == Some(&b'/'))
            {
                Some(&node.path[from.len()..])
            } else {
                None
            };
            if let Some(suffix) = suffix {
                let mut new_path = to.to_vec();
                new_path.extend_from_slice(suffix);
                moved.push((*id, new_path));
            }
        }
        let count = moved.len();
        for (id, new_path) in moved {
            if let Some(node) = inner.by_id.get_mut(&id) {
                node.path = new_path;
            }
        }
        count
    }

    /// Generation bump for one node (content/attribute change).
    pub fn bump_generation(&self, id: u64) {
        let mut inner = self.lock();
        if let Some(node) = inner.by_id.get_mut(&id) {
            node.generation = node.generation.saturating_add(1);
        }
    }

    /// Mark the node's mtime as guest-owned (a SETATTR applied it): staged
    /// commits then keep the entry's mtime instead of re-stamping (see the
    /// field doc on Node).
    pub fn set_mtime_from_guest(&self, id: u64) {
        let mut inner = self.lock();
        if let Some(node) = inner.by_id.get_mut(&id) {
            node.mtime_from_guest = true;
        }
    }

    /// Is the node's mtime guest-owned?
    pub fn mtime_from_guest(&self, id: u64) -> bool {
        self.lock().by_id.get(&id).map(|n| n.mtime_from_guest).unwrap_or(false)
    }

    /// Phase 21 writable DAX: set/clear the node's scratch-backed flag (see
    /// `Node::scratch`). Called at the copy-up backing flip, inside that
    /// flip's identity-lock section, so a guest SETUPMAPPING racing the flip
    /// either sees the old base-backed node or the scratch-backed overlay —
    /// never an overlay node without scratch backing (that class is the
    /// gate13 v32 ENOSYS bug).
    pub fn set_scratch(&self, id: u64, on: bool) {
        let mut inner = self.lock();
        if let Some(node) = inner.by_id.get_mut(&id) {
            node.scratch = on;
        }
    }

    /// Phase 5 hook: bump the generation of every node matching `pred`
    /// (rollback/branch operations invalidate exactly the entries whose
    /// content or attributes changed between tree revisions).
    pub fn bump_generations(&self, pred: &dyn Fn(&Node) -> bool) {
        let mut inner = self.lock();
        for node in inner.by_id.values_mut() {
            if pred(node) {
                node.generation = node.generation.saturating_add(1);
            }
        }
    }

    /// Phase 38: ids of the live nodes matching `pred` (a scan for the
    /// swap-orphan sweep — the caller then `mark_deleted`s each, reusing
    /// that method's key-retire + drain-evict semantics exactly).
    pub fn live_ids_matching(&self, pred: &dyn Fn(&Node) -> bool) -> Vec<u64> {
        let inner = self.lock();
        inner
            .by_id
            .values()
            .filter(|n| !n.deleted && pred(n))
            .map(|n| n.id)
            .collect()
    }

    /// Nodeids for DELETED (swap-drained, not yet forgotten) nodes matching
    /// `pred` — the notify parent fallback (p124): a swap that collapses an
    /// overlay dir sweeps its node deleted-and-draining, but the GUEST's id
    /// namespace is the daemon's historical ids (it holds that very inode
    /// cached), so a draining node's id is still the correct invalidation
    /// target; a guest that already forgot it no-ops the record.
    pub fn deleted_ids_matching(&self, pred: &dyn Fn(&Node) -> bool) -> Vec<u64> {
        let inner = self.lock();
        inner
            .by_id
            .values()
            .filter(|n| n.deleted && pred(n))
            .map(|n| n.id)
            .collect()
    }

    /// Phase 17 opendir cache: bump a dir's child-set version and drop its
    /// cached snapshot. Called by the create/unlink/rename-class ops on the
    /// resolved parent node (rename: both parents). Content/attr writes never
    /// bump — the snapshot carries only name/nodeid/dtype triples, and dtype
    /// reads the mode's immutable file-type bits.
    pub fn bump_dir_version(&self, id: u64) {
        let mut inner = self.lock();
        let old = inner.by_id.get_mut(&id).map(|node| {
            node.dir_version = node.dir_version.saturating_add(1);
            // p72 A2: the slot's pins drop with it.
            node.dir_cache.take()
        });
        if let Some(Some(slot)) = old {
            Self::unpin_snapshot(&mut inner, &slot.entries);
        }
    }

    /// p81 (patch instead of drop): bump a dir's child-set version AND
    /// apply the mutation's exact child-set `deltas` to the cached snapshot
    /// under the same lock hold, so the very next fh0 readdir HITS with an
    /// EXACT listing (Phase-4 visibility: a created child appears, a
    /// removed one does not). A slice (not one delta) so a same-dir rename
    /// patches Remove+Insert in ONE bump — no window where the moved child
    /// is listed under neither name. No slot: the bump alone is the pre-p81
    /// drop. The slot's version rides the bump (epoch untouched — a patch
    /// is not a restore/rollback). Pin discipline mirrors install/drop:
    /// Insert pins the child nodeid (`pin_snapshot`), Remove unpins the
    /// removed entry's nodeid and re-checks drain eviction
    /// (`unpin_snapshot`); a same-name occupant is replaced in place and
    /// its pin moves to the new nodeid.
    pub fn bump_and_patch(&self, id: u64, deltas: &[DirCacheDelta]) {
        let mut inner = self.lock();
        // Bump + take the slot first: the pin section also needs &mut Inner.
        let (version, slot) = match inner.by_id.get_mut(&id) {
            Some(node) => {
                node.dir_version = node.dir_version.saturating_add(1);
                (node.dir_version, node.dir_cache.take())
            }
            None => return,
        };
        let Some(mut slot) = slot else {
            // Nothing to patch — the bump is the pre-p81 drop.
            return;
        };
        let (mut pinned, mut unpinned) = (Vec::new(), Vec::new());
        {
            let entries = std::sync::Arc::make_mut(&mut slot.entries);
            for delta in deltas {
                match delta {
                    DirCacheDelta::Insert { name, nodeid, dtype } => {
                        let e = DirSnapEntry {
                            name: name.clone(),
                            nodeid: *nodeid,
                            type_: *dtype,
                        };
                        match entries.iter().position(|x| x.name == *name) {
                            // Same nodeid (create-over keeping the identity):
                            // dtype refresh only, the pin is unchanged.
                            Some(pos) if entries[pos].nodeid == *nodeid => {
                                entries[pos].type_ = *dtype;
                            }
                            // A different nodeid held the name (create-over
                            // of a base occupant, rename-over): the pin
                            // moves.
                            Some(pos) => {
                                let old = entries.remove(pos);
                                entries.insert(pos, e.clone());
                                pinned.push(e);
                                unpinned.push(old);
                            }
                            None => {
                                entries.push(e.clone());
                                pinned.push(e);
                            }
                        }
                    }
                    DirCacheDelta::Remove { name } => {
                        // Absent name (a raced patch already dropped it):
                        // the listing stays exact, the version still bumps.
                        if let Some(pos) = entries.iter().position(|x| x.name == *name) {
                            unpinned.push(entries.remove(pos));
                        }
                    }
                }
            }
        }
        // The patched snapshot is valid under the freshly bumped version.
        slot.version = version;
        Self::unpin_snapshot(&mut inner, &unpinned);
        Self::pin_snapshot(&mut inner, &pinned);
        if let Some(node) = inner.by_id.get_mut(&id) {
            node.dir_cache = Some(slot);
        }
    }

    /// Phase 17 opendir cache: conditionally install a freshly built snapshot
    /// — only when the dir's version still equals `expect_version` and the
    /// node is live (fail-closed: a raced mutation discards the build instead
    /// of caching a stale list; the next opendir rebuilds).
    /// p72 A2 (no_opendir): an installed slot now PINS its entry nodeids
    /// (one open-handle ref each, dropped when the slot drops) — fh==0
    /// readdir pagination has no opendir handle to hold them, and an
    /// unpinned snapshot-only child could drain-evict between pages (the
    /// lost-entry-per-page class).
    pub fn cache_dir_snapshot(
        &self,
        id: u64,
        expect_version: u64,
        epoch: u64,
        entries: std::sync::Arc<Vec<DirSnapEntry>>,
    ) {
        let mut inner = self.lock();
        // Validate + extract the old slot first: the pin section also needs
        // &mut Inner, so the node borrow must end before it.
        let old_slot = match inner.by_id.get_mut(&id) {
            Some(node) if !node.deleted && node.dir_version == expect_version => {
                node.dir_cache.take()
            }
            // fail-closed: a raced mutation discards the build
            _ => return,
        };
        if let Some(old) = old_slot {
            Self::unpin_snapshot(&mut inner, &old.entries);
        }
        Self::pin_snapshot(&mut inner, &entries);
        if let Some(node) = inner.by_id.get_mut(&id) {
            node.dir_cache = Some(DirCacheSlot {
                version: expect_version,
                epoch,
                entries,
            });
        }
    }

    /// p72 A2: one open-handle pin per cached entry nodeid (skipped when the
    /// child already left the table between build and install — the fh0
    /// readers skip it via node lookup, the plain-readdir name is the
    /// sanctioned stale entry).
    fn pin_snapshot(inner: &mut Inner, entries: &[DirSnapEntry]) {
        for e in entries {
            if let Some(n) = inner.by_id.get_mut(&e.nodeid) {
                n.open_handles = n.open_handles.saturating_add(1);
            }
        }
    }

    fn unpin_snapshot(inner: &mut Inner, entries: &[DirSnapEntry]) {
        for e in entries {
            if let Some(n) = inner.by_id.get_mut(&e.nodeid) {
                n.open_handles = n.open_handles.saturating_sub(1);
            }
            // Mirror close_handle: an entry whose last ref was the slot's
            // pin drains and (when deleted) evicts here.
            Self::evict_if_drained(inner, e.nodeid);
        }
    }

    /// Live (allocated, not yet evicted) node count.
    pub fn len(&self) -> usize {
        self.lock().by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total nodes ever allocated, root included (monotone; used together
    /// with `len` by the forget-stress test to prove no nodeid reuse:
    /// `allocated - len` is exactly the count of retired nodeids).
    pub fn allocated_count(&self) -> u64 {
        self.lock().allocated
    }

    /// Next candidate nodeid (monotone; starts at 2). Phase 6 serializes it
    /// verbatim so a forked child keeps the parent's nodeid space.
    pub fn next_id(&self) -> u64 {
        self.lock().next
    }

    /// Phase 6 fork restore: a table built wholesale from a serialized state
    /// blob. `by_id` comes from the node list, `by_key` is rebuilt from the
    /// NON-deleted nodes only (deleted nodes retired their keys at deletion
    /// time and stay reachable by nodeid only), and the counters install
    /// verbatim — nodeids and generations continue exactly where the parent
    /// left off.
    pub fn restore(nodes: Vec<Node>, next: u64, allocated: u64) -> Self {
        let mut by_id = HashMap::with_capacity(nodes.len());
        let mut by_key = HashMap::with_capacity(nodes.len());
        for node in nodes {
            if !node.deleted {
                by_key.insert(node.key.clone(), node.id);
            }
            by_id.insert(node.id, node);
        }
        Self {
            inner: Mutex::new(Inner {
                by_id,
                by_key,
                next,
                allocated,
            }),
        }
    }

    /// Phase 6 fork restore: install another table's state wholesale,
    /// replacing this table's nodes, reverse map, and counters under one
    /// lock hold. The source is consumed (it is always the freshly built
    /// `restore` output, so no lock-order concern: only this table's mutex
    /// is ever taken).
    pub fn install(&self, other: InodeTable) {
        let src = other.inner.into_inner().expect("InodeTable mutex poisoned");
        *self.lock() = src;
    }

    /// All nodes, owned snapshots (tests and diagnostics).
    pub fn snapshot_all(&self) -> Vec<Node> {
        self.lock().by_id.values().cloned().collect()
    }

    /// Drop every node (destroy). Nodeids are not reused afterwards either —
    /// the counter keeps advancing.
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.by_id.clear();
        inner.by_key.clear();
    }

    fn evict_if_drained(inner: &mut Inner, id: u64) {
        // Drain eviction applies to DELETED nodes only. A live node whose
        // counters drain stays in both maps: the nodeid is the guest-visible
        // st_ino, and POSIX inode-number stability requires that a
        // forget/re-lookup cycle on a live, unmodified path return the same
        // nodeid. Without this, a guest that drops a TTL-expired dentry and
        // re-looks-up sees a fresh st_ino for an untouched file, and git's
        // merge cleanliness check (st_ino vs the index record) reads it as a
        // local modification — the gate14 v8rel release-only stash/pop
        // divergence ("Your local changes would be overwritten" on a file no
        // one wrote). Nodeids are still never reused: a lingering live node
        // retires only via mark_deleted (unlink/rename-over), which is where
        // a path's identity genuinely changes.
        let drained = inner
            .by_id
            .get(&id)
            .map(|n| n.nlookup == 0 && n.open_handles == 0 && n.deleted)
            .unwrap_or(false);
        if drained {
            // The identity key was already retired by mark_deleted.
            // p72 A2: an evicted node's cache slot unpins its entries.
            if let Some(node) = inner.by_id.remove(&id) {
                if let Some(slot) = node.dir_cache {
                    Self::unpin_snapshot(inner, &slot.entries);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlay_key(p: &[u8]) -> NodeKey {
        // Phase 14: overlay keys are inode ids (32-byte hashes), not paths.
        // Tests derive a deterministic stand-in from the path bytes.
        NodeKey::Overlay(crate::hash::object_hash(b"inode", p))
    }

    #[test]
    fn root_exists_with_one_ref() {
        let t = InodeTable::new(42);
        let root = t.get(ROOT_ID).expect("root");
        assert_eq!(root.nlookup, 1);
        assert_eq!(root.generation, 1);
        assert_eq!(root.backing, Backing::Base(42));
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn alloc_hit_and_forget_drain_keeps_live_node() {
        let t = InodeTable::new(1);
        let (a, created) = t
            .get_or_alloc(overlay_key(b"/a"), b"/a", b"/a", Backing::Overlay, true)
            .unwrap();
        assert!(created);
        let (b, created) = t
            .get_or_alloc(overlay_key(b"/a"), b"/a", b"/a", Backing::Overlay, true)
            .unwrap();
        assert!(!created);
        assert_eq!(a.id, b.id);
        assert_eq!(t.get(a.id).unwrap().nlookup, 2);
        t.forget(a.id, 1);
        assert_eq!(t.get(a.id).unwrap().nlookup, 1);
        t.forget(a.id, 1);
        // st_ino stability: a drained LIVE node lingers, and a re-lookup of
        // the same path returns the same nodeid.
        assert!(t.get(a.id).is_some(), "drained live node must linger");
        let (c, created) = t
            .get_or_alloc(overlay_key(b"/a"), b"/a", b"/a", Backing::Overlay, true)
            .unwrap();
        assert!(!created);
        assert_eq!(c.id, a.id);
        // Deletion retires the identity: the drained zombie evicts and the
        // next alloc for the path gets a fresh nodeid.
        t.mark_deleted(a.id, None);
        assert!(t.get(a.id).is_some(), "deleted zombie with a live ref stays");
        t.forget(a.id, 1);
        assert!(t.get(a.id).is_none(), "drained deleted node evicts");
        let (d, created) = t
            .get_or_alloc(overlay_key(b"/a"), b"/a", b"/a", Backing::Overlay, true)
            .unwrap();
        assert!(created);
        assert_ne!(d.id, a.id);
        assert_eq!(t.allocated_count(), 3); // root + a + d (b/c were hits)
    }

    #[test]
    fn forget_relookup_returns_same_nodeid_for_live_path() {
        // gate14 v8rel regression (release-nydusd stash/pop race): a forget
        // that drains a LIVE node, followed by a re-lookup of the same path,
        // must return the SAME nodeid (st_ino stability); a fresh nodeid is
        // read by git's merge cleanliness check as a phantom local change.
        let t = InodeTable::new(1);
        let (a, _) = t
            .get_or_alloc(overlay_key(b"/f"), b"/f", b"/f", Backing::Overlay, true)
            .unwrap();
        t.forget(a.id, 1);
        let (b, created) = t
            .get_or_alloc(overlay_key(b"/f"), b"/f", b"/f", Backing::Overlay, true)
            .unwrap();
        assert!(!created, "live path must resolve to the same node");
        assert_eq!(b.id, a.id, "st_ino changed across forget/re-lookup");

        // Same stability for a base-backed node.
        let (x, _) = t
            .get_or_alloc(NodeKey::Base(9), b"/g", b"/g", Backing::Base(9), true)
            .unwrap();
        t.forget(x.id, 1);
        let (y, created) = t
            .get_or_alloc(NodeKey::Base(9), b"/g", b"/g", Backing::Base(9), true)
            .unwrap();
        assert!(!created && y.id == x.id);
    }

    #[test]
    fn zombie_until_last_handle_closes() {
        let t = InodeTable::new(1);
        let (n, _) = t
            .get_or_alloc(overlay_key(b"/z"), b"/z", b"/z", Backing::Overlay, true)
            .unwrap();
        t.open_handle(n.id);
        t.mark_deleted(n.id, None);
        t.forget(n.id, 1);
        assert!(
            t.get(n.id).is_some(),
            "forget with open handle keeps the deleted zombie"
        );
        t.close_handle(n.id);
        assert!(t.get(n.id).is_none(), "last close drains the deleted zombie");
    }

    #[test]
    fn batch_handle_pinning_matches_single_calls() {
        let t = InodeTable::new(1);
        let (a, _) = t
            .get_or_alloc(overlay_key(b"/a"), b"/a", b"/a", Backing::Overlay, true)
            .unwrap();
        let (b, _) = t
            .get_or_alloc(overlay_key(b"/b"), b"/b", b"/b", Backing::Overlay, true)
            .unwrap();
        t.open_handles(&[a.id, b.id, a.id]);
        assert_eq!(t.get(a.id).unwrap().open_handles, 2);
        assert_eq!(t.get(b.id).unwrap().open_handles, 1);

        t.mark_deleted(a.id, None);
        t.forget(a.id, 1);
        t.close_handles(&[a.id, b.id, a.id]);
        assert!(t.get(a.id).is_none(), "the final duplicate close evicts the zombie");
        assert_eq!(t.get(b.id).unwrap().open_handles, 0);
    }

    #[test]
    fn dir_cache_install_bump_and_fail_closed() {
        // Phase 17 opendir cache (gate17 C2): conditional install, eager
        // clear on bump, fail-closed on version mismatch / deleted node,
        // and the serde-skip format claim.
        let t = InodeTable::new(42);
        let snap = std::sync::Arc::new(vec![DirSnapEntry {
            name: b"a".to_vec(),
            nodeid: 7,
            type_: libc::DT_REG as u32,
        }]);
        t.cache_dir_snapshot(ROOT_ID, 0, 0, snap.clone());
        let n = t.get(ROOT_ID).unwrap();
        let slot = n.dir_cache.as_ref().expect("installed");
        assert_eq!(slot.version, 0);
        assert_eq!(slot.epoch, 0);
        assert!(std::sync::Arc::ptr_eq(&slot.entries, &snap));

        // Stale expect_version: discarded (fail-closed), the live slot stays.
        let stale = std::sync::Arc::new(Vec::new());
        t.cache_dir_snapshot(ROOT_ID, 99, 0, stale);
        assert_eq!(t.get(ROOT_ID).unwrap().dir_cache.as_ref().unwrap().entries.len(), 1);

        // Bump: version +1 and the slot cleared eagerly.
        t.bump_dir_version(ROOT_ID);
        let n = t.get(ROOT_ID).unwrap();
        assert_eq!(n.dir_version, 1);
        assert!(n.dir_cache.is_none());

        // Deleted node: install refused.
        let (d, _) = t
            .get_or_alloc(overlay_key(b"/d"), b"/d", b"/d", Backing::Overlay, true)
            .unwrap();
        t.mark_deleted(d.id, None);
        t.cache_dir_snapshot(d.id, d.dir_version, 0, snap.clone());
        assert!(t.get(d.id).unwrap().dir_cache.is_none());

        // Format claim: dir_cache is serde-skip (runtime-only); dir_version
        // rides the blob additively (the mtime_from_guest precedent).
        let v = serde_json::to_value(t.get(ROOT_ID).unwrap()).unwrap();
        assert!(v.get("dir_cache").is_none());
        assert_eq!(v.get("dir_version").unwrap(), 1);
    }

    #[test]
    fn mark_deleted_retires_key_but_keeps_node() {
        let t = InodeTable::new(1);
        let (n, _) = t
            .get_or_alloc(overlay_key(b"/d"), b"/d", b"/d", Backing::Overlay, true)
            .unwrap();
        t.mark_deleted(n.id, None);
        assert!(t.get_by_key(&overlay_key(b"/d")).is_none());
        assert!(t.get(n.id).is_some());
        // a fresh alloc for the same path gets a new nodeid
        let (m, created) = t
            .get_or_alloc(overlay_key(b"/d"), b"/d", b"/d", Backing::Overlay, true)
            .unwrap();
        assert!(created);
        assert_ne!(m.id, n.id);
    }

    #[test]
    fn rewrite_prefix_moves_paths_but_never_keys() {
        // Phase 14: identity keys are rename-invariant — the rewrite is a
        // pure path-cache refresh (Base keys and Overlay(id) keys both
        // untouched); rafs_path is NOT rewritten either (base-prefix rule).
        let t = InodeTable::new(1);
        let (a, _) = t
            .get_or_alloc(overlay_key(b"/old/f"), b"/old/f", b"/old/f", Backing::Overlay, true)
            .unwrap();
        let (b, _) = t
            .get_or_alloc(
                NodeKey::Base(9),
                b"/old/base",
                b"/old/base",
                Backing::Base(9),
                true,
            )
            .unwrap();
        let n = t.rewrite_prefix(b"/old", b"/new");
        assert_eq!(n, 2);
        let a2 = t.get(a.id).unwrap();
        assert_eq!(a2.path, b"/new/f");
        assert_eq!(a2.key, overlay_key(b"/old/f"), "overlay key must not move");
        // the reverse map still resolves the unmoved key to the same node
        assert_eq!(t.get_by_key(&overlay_key(b"/old/f")).unwrap().id, a.id);
        let b2 = t.get(b.id).unwrap();
        assert_eq!(b2.path, b"/new/base");
        assert_eq!(b2.rafs_path, b"/old/base");
        assert_eq!(b2.key, NodeKey::Base(9));
    }

    #[test]
    fn forget_underflow_saturates_and_logs() {
        let t = InodeTable::new(1);
        let (n, _) = t
            .get_or_alloc(overlay_key(b"/u"), b"/u", b"/u", Backing::Overlay, true)
            .unwrap();
        t.forget(n.id, 100); // must not panic: saturates to zero...
        assert_eq!(t.get(n.id).unwrap().nlookup, 0);
        // ...and the node LINGERS (live: st_ino stability); a deleted node
        // would evict here.
        t.mark_deleted(n.id, None);
        assert!(t.get(n.id).is_none());
        t.forget(9999, 1); // unknown nodeid: log only, no panic
    }

    #[test]
    fn restore_rebuilds_by_key_from_live_nodes_only() {
        let t = InodeTable::new(1);
        let (live, _) = t
            .get_or_alloc(overlay_key(b"/live"), b"/live", b"/live", Backing::Overlay, true)
            .unwrap();
        let (dead, _) = t
            .get_or_alloc(overlay_key(b"/dead"), b"/dead", b"/dead", Backing::Overlay, true)
            .unwrap();
        t.open_handle(dead.id);
        t.mark_deleted(dead.id, None); // zombie: key retired, node kept
        let nodes = t.snapshot_all();
        let (next, allocated) = (t.next_id(), t.allocated_count());

        let r = InodeTable::restore(nodes, next, allocated);
        assert_eq!(r.next_id(), next);
        assert_eq!(r.allocated_count(), allocated);
        assert_eq!(r.len(), 3); // root + live + the deleted zombie
        // Live node resolves by key; the deleted zombie only by nodeid.
        assert_eq!(r.get_by_key(&overlay_key(b"/live")).unwrap().id, live.id);
        assert!(r.get_by_key(&overlay_key(b"/dead")).is_none());
        let dead2 = r.get(dead.id).unwrap();
        assert!(dead2.deleted);
        assert_eq!(dead2.open_handles, 1);

        // install moves the built state into an existing table wholesale.
        let t2 = InodeTable::new(7);
        t2.install(r);
        assert_eq!(t2.next_id(), next);
        assert_eq!(t2.get_by_key(&overlay_key(b"/live")).unwrap().id, live.id);
        // t2's own root (Base(7)) is gone; the restored root is Base(1).
        assert_eq!(t2.get(1).unwrap().key, NodeKey::Base(1));
    }

    #[test]
    fn dir_cache_slot_pins_entries_and_unpins_on_every_drop() {
        // p72 A2: an installed slot holds one open-handle pin per entry
        // nodeid; bump (mutation invalidation) and eviction both drop the
        // pins, and a child whose last ref was the pin drain-evicts.
        let t = InodeTable::new(1);
        let (dir, _) = t
            .get_or_alloc(overlay_key(b"/d"), b"/d", b"/d", Backing::Overlay, true)
            .unwrap();
        let (a, _) = t
            .get_or_alloc(overlay_key(b"/d/a"), b"/d/a", b"/d/a", Backing::Overlay, true)
            .unwrap();
        let (b, _) = t
            .get_or_alloc(overlay_key(b"/d/b"), b"/d/b", b"/d/b", Backing::Overlay, true)
            .unwrap();
        let entries = std::sync::Arc::new(vec![
            DirSnapEntry { name: b"a".to_vec(), nodeid: a.id, type_: 8 },
            DirSnapEntry { name: b"b".to_vec(), nodeid: b.id, type_: 8 },
        ]);
        let (oa, ob) = (
            t.get(a.id).unwrap().open_handles,
            t.get(b.id).unwrap().open_handles,
        );

        let v = t.get(dir.id).unwrap().dir_version;
        t.cache_dir_snapshot(dir.id, v, 1, entries.clone());
        assert_eq!(t.get(a.id).unwrap().open_handles, oa + 1, "pin at install");
        assert_eq!(t.get(b.id).unwrap().open_handles, ob + 1);

        // Mutation invalidation unpins.
        t.bump_dir_version(dir.id);
        assert!(t.get(dir.id).unwrap().dir_cache.is_none());
        assert_eq!(t.get(a.id).unwrap().open_handles, oa, "unpin on bump");

        // Reinstall, then evict the DIR (deleted + drained): the slot's
        // pins drop with the node...
        let v = t.get(dir.id).unwrap().dir_version;
        t.cache_dir_snapshot(dir.id, v, 1, entries);
        assert_eq!(t.get(a.id).unwrap().open_handles, oa + 1);
        t.mark_deleted(dir.id, None);
        t.forget(dir.id, 1);
        assert!(t.get(dir.id).is_none(), "deleted+drained dir evicts");
        assert_eq!(t.get(a.id).unwrap().open_handles, oa, "eviction unpins");

        // ...and a DELETED child whose last ref was the pin drain-evicts on
        // unpin (the mirror of close_handle).
        let (c, _) = t
            .get_or_alloc(overlay_key(b"/d2/c"), b"/d2/c", b"/d2/c", Backing::Overlay, true)
            .unwrap();
        let (d2, _) = t
            .get_or_alloc(overlay_key(b"/d2"), b"/d2", b"/d2", Backing::Overlay, true)
            .unwrap();
        let entries2 = std::sync::Arc::new(vec![DirSnapEntry {
            name: b"c".to_vec(),
            nodeid: c.id,
            type_: 8,
        }]);
        let v = t.get(d2.id).unwrap().dir_version;
        t.cache_dir_snapshot(d2.id, v, 1, entries2);
        t.mark_deleted(c.id, None);
        t.forget(c.id, 1);
        assert!(t.get(c.id).is_some(), "cache pin keeps the deleted child");
        t.bump_dir_version(d2.id);
        assert!(t.get(c.id).is_none(), "unpin drain-evicts the deleted child");
    }

    #[test]
    fn bump_and_patch_amends_slot_and_balances_pins() {
        // p81: the mutation bump patches the cached snapshot in place — the
        // slot stays installed under the bumped version (the next readdir
        // HITS) with install/drop-exact pin accounting.
        let t = InodeTable::new(1);
        let (dir, _) = t
            .get_or_alloc(overlay_key(b"/d"), b"/d", b"/d", Backing::Overlay, true)
            .unwrap();
        let (a, _) = t
            .get_or_alloc(overlay_key(b"/d/a"), b"/d/a", b"/d/a", Backing::Overlay, true)
            .unwrap();
        let (b, _) = t
            .get_or_alloc(overlay_key(b"/d/b"), b"/d/b", b"/d/b", Backing::Overlay, true)
            .unwrap();
        let entries = std::sync::Arc::new(vec![DirSnapEntry {
            name: b"a".to_vec(),
            nodeid: a.id,
            type_: 8,
        }]);
        let v = t.get(dir.id).unwrap().dir_version;
        t.cache_dir_snapshot(dir.id, v, 7, entries);
        let (oa, ob) = (
            t.get(a.id).unwrap().open_handles,
            t.get(b.id).unwrap().open_handles,
        );

        // Insert: entry appended, child pinned, slot valid under v+1.
        t.bump_and_patch(
            dir.id,
            &[DirCacheDelta::Insert {
                name: b"b".to_vec(),
                nodeid: b.id,
                dtype: 8,
            }],
        );
        let n = t.get(dir.id).unwrap();
        assert_eq!(n.dir_version, v + 1);
        let slot = n.dir_cache.as_ref().expect("patch keeps the slot");
        assert_eq!(slot.version, v + 1, "patched slot hits under the new version");
        assert_eq!(slot.epoch, 7, "a patch is not a restore/rollback");
        assert_eq!(slot.entries.len(), 2);
        assert_eq!(t.get(b.id).unwrap().open_handles, ob + 1, "Insert pins");
        assert_eq!(t.get(a.id).unwrap().open_handles, oa);

        // Remove: entry gone, pin dropped.
        t.bump_and_patch(
            dir.id,
            &[DirCacheDelta::Remove {
                name: b"a".to_vec(),
            }],
        );
        let n = t.get(dir.id).unwrap();
        assert_eq!(n.dir_version, v + 2);
        let slot = n.dir_cache.as_ref().unwrap();
        assert_eq!(slot.entries.len(), 1);
        assert_eq!(slot.entries[0].name, b"b".to_vec());
        assert_eq!(t.get(a.id).unwrap().open_handles, oa - 1, "Remove unpins");
        // The unpin mirrors close_handle: a deleted child whose last ref
        // was the pin drain-evicts.
        t.mark_deleted(a.id, None);
        t.forget(a.id, 1);
        assert!(t.get(a.id).is_none(), "unpinned deleted child drain-evicts");

        // Same-name replace (create-over / rename-over): the pin moves to
        // the new nodeid.
        let (b2, _) = t
            .get_or_alloc(overlay_key(b"/d/b2"), b"/d/b2", b"/d/b2", Backing::Overlay, true)
            .unwrap();
        let ob2 = t.get(b2.id).unwrap().open_handles;
        t.bump_and_patch(
            dir.id,
            &[DirCacheDelta::Insert {
                name: b"b".to_vec(),
                nodeid: b2.id,
                dtype: 4,
            }],
        );
        let n = t.get(dir.id).unwrap();
        let slot = n.dir_cache.as_ref().unwrap();
        assert_eq!(slot.entries.len(), 1);
        assert_eq!(slot.entries[0].nodeid, b2.id);
        assert_eq!(slot.entries[0].type_, 4);
        assert_eq!(t.get(b.id).unwrap().open_handles, ob, "old occupant unpinned");
        assert_eq!(t.get(b2.id).unwrap().open_handles, ob2 + 1, "new occupant pinned");

        // Same-name, same nodeid (create-over keeping the identity): dtype
        // refresh only, the pin is net-zero.
        t.bump_and_patch(
            dir.id,
            &[DirCacheDelta::Insert {
                name: b"b".to_vec(),
                nodeid: b2.id,
                dtype: 8,
            }],
        );
        assert_eq!(t.get(b2.id).unwrap().open_handles, ob2 + 1, "net-zero pin");
        assert_eq!(t.get(dir.id).unwrap().dir_cache.as_ref().unwrap().entries[0].type_, 8);

        // Rename shape: Remove+Insert in ONE bump (same-dir rename).
        let (c, _) = t
            .get_or_alloc(overlay_key(b"/d/c"), b"/d/c", b"/d/c", Backing::Overlay, true)
            .unwrap();
        let oc = t.get(c.id).unwrap().open_handles;
        let before = t.get(dir.id).unwrap().dir_version;
        t.bump_and_patch(
            dir.id,
            &[
                DirCacheDelta::Remove {
                    name: b"b".to_vec(),
                },
                DirCacheDelta::Insert {
                    name: b"c".to_vec(),
                    nodeid: c.id,
                    dtype: 8,
                },
            ],
        );
        let n = t.get(dir.id).unwrap();
        assert_eq!(n.dir_version, before + 1, "one bump for the whole delta set");
        let slot = n.dir_cache.as_ref().unwrap();
        assert_eq!(slot.entries.len(), 1);
        assert_eq!(slot.entries[0].name, b"c".to_vec());
        assert_eq!(t.get(b2.id).unwrap().open_handles, ob2, "moved-out child unpinned");
        assert_eq!(t.get(c.id).unwrap().open_handles, oc + 1, "moved-in child pinned");

        // No slot: the bump alone is the pre-p81 drop.
        let (dir2, _) = t
            .get_or_alloc(overlay_key(b"/d2x"), b"/d2x", b"/d2x", Backing::Overlay, true)
            .unwrap();
        let w2 = t.get(dir2.id).unwrap().dir_version;
        t.bump_and_patch(
            dir2.id,
            &[DirCacheDelta::Insert {
                name: b"x".to_vec(),
                nodeid: c.id,
                dtype: 8,
            }],
        );
        let n2 = t.get(dir2.id).unwrap();
        assert_eq!(n2.dir_version, w2 + 1);
        assert!(n2.dir_cache.is_none(), "no slot to patch stays slot-less");
        // The slot-less delta pinned nothing.
        assert_eq!(t.get(c.id).unwrap().open_handles, oc + 1);
    }
}
