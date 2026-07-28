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

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::attrs::read_link_group;
use crate::error::{CasError, Result};
use crate::hash::{Hash, ZERO_HASH};
use crate::object_store::ObjectStore;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: EntryKind,
    pub hash: Hash,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub attrs: Option<Hash>,
}

struct Inner {
    base: Option<Arc<BTreeMap<Vec<u8>, Entry>>>,
    delta: BTreeMap<Vec<u8>, Entry>,
    /// Paths known to remain present in source_root but not necessarily in
    /// base. Markers are folded away once their entries become base content.
    source_origin_paths: BTreeSet<Vec<u8>>,
    base_authoritative: bool,
}

pub struct WorkingTree {
    inner: Mutex<Inner>,
}

impl WorkingTree {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                base: None,
                delta: BTreeMap::new(),
                source_origin_paths: BTreeSet::new(),
                base_authoritative: false,
            }),
        }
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

    /// Visible lookup: a Deleted entry (whiteout) is treated as absent.
    pub fn lookup(&self, path: &[u8]) -> Option<Entry> {
        let inner = self.lock();
        match Self::lookup_raw_locked(&inner, path) {
            Some(e) if e.kind != EntryKind::Deleted => Some(e),
            _ => None,
        }
    }

    /// Raw lookup, whiteouts included.
    pub fn lookup_raw(&self, path: &[u8]) -> Option<Entry> {
        let inner = self.lock();
        Self::lookup_raw_locked(&inner, path)
    }

    /// Mirrors C++ `insert`: writes to the delta overlay.
    pub fn upsert(&self, path: &[u8], entry: Entry) {
        let mut inner = self.lock();
        inner.delta.insert(path.to_vec(), entry);
    }

    /// Records that the live source directory still contains this path. The
    /// marker survives overlay updates so a later unlink/rename leaves a
    /// whiteout even when the path was discovered after base publication.
    /// Only retains the marker when already authoritative (pre-authority
    /// removes always tombstone, so the marker is redundant there).
    pub fn insert_source(&self, path: &[u8], entry: Entry) {
        let mut inner = self.lock();
        inner.delta.insert(path.to_vec(), entry);
        if inner.base_authoritative {
            inner.source_origin_paths.insert(path.to_vec());
        }
    }

    pub fn remove(&self, path: &[u8]) {
        let mut inner = self.lock();
        Self::remove_locked(&mut inner, path);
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
                inner.delta.remove(path);
                return;
            }
        }
        inner.delta.insert(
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
    }

    pub fn rename_entry(&self, from: &[u8], to: &[u8]) {
        let mut inner = self.lock();
        let Some(entry) = Self::lookup_raw_locked(&inner, from) else {
            return;
        };
        Self::remove_locked(&mut inner, from);
        if entry.kind == EntryKind::Deleted {
            // Moving a whiteout: route the destination through remove_locked
            // so a non-base path is hygienically erased (no spurious
            // tombstone) while a base path still receives its whiteout.
            // Mirrors rename_dir.
            Self::remove_locked(&mut inner, to);
        } else {
            inner.delta.insert(to.to_vec(), entry);
        }
    }

    pub fn rename_dir(&self, from: &[u8], to: &[u8]) {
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
                inner.delta.insert(new_path, entry);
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
        let mut bit = inner.base.as_deref().into_iter().flatten();
        let mut dit = inner.delta.iter();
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

    /// Merged iteration including Deleted whiteouts, ascending byte order,
    /// delta wins per key.
    pub fn for_each_including_deleted(&self, f: &mut dyn FnMut(&[u8], &Entry)) {
        let inner = self.lock();
        Self::merged_for_each_locked(&inner, f);
    }

    /// Visible iteration: skips Deleted whiteouts.
    pub fn for_each(&self, f: &mut dyn FnMut(&[u8], &Entry)) {
        let inner = self.lock();
        Self::merged_for_each_locked(&inner, &mut |p, e| {
            if e.kind != EntryKind::Deleted {
                f(p, e);
            }
        });
    }

    /// Publishes `map` as the new immutable authoritative base; the delta
    /// and source-origin markers are cleared (working_tree.cpp:229-235).
    pub fn set_base(&self, map: BTreeMap<Vec<u8>, Entry>) {
        let mut inner = self.lock();
        inner.base = Some(Arc::new(map));
        inner.delta.clear();
        inner.source_origin_paths.clear();
        inner.base_authoritative = true;
    }

    /// Folds delta into the base and publishes the result as the new
    /// authoritative base. O(1) move when the base is empty (fresh mount);
    /// O(base + delta) merge otherwise (working_tree.cpp:237-249).
    pub fn fold_into_base(&self) {
        let mut inner = self.lock();
        let needs_merge = match inner.base.as_deref() {
            None => false,
            Some(b) => !b.is_empty(),
        };
        if !needs_merge {
            // Empty (or absent) base: move delta wholesale into a fresh base.
            let delta = std::mem::take(&mut inner.delta);
            inner.base = Some(Arc::new(delta));
        } else {
            let mut merged = (**inner.base.as_ref().unwrap()).clone();
            for (k, v) in inner.delta.iter() {
                merged.insert(k.clone(), *v);
            }
            inner.base = Some(Arc::new(merged));
            inner.delta.clear();
        }
        inner.source_origin_paths.clear();
        inner.base_authoritative = true;
    }

    /// A source walk makes base misses unsafe until the walk completes and
    /// `fold_into_base` atomically republishes an authoritative snapshot.
    pub fn begin_source_walk(&self) {
        let mut inner = self.lock();
        inner.base_authoritative = false;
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

impl Default for WorkingTree {
    fn default() -> Self {
        Self::new()
    }
}

/// Write-through-any-path-updates-all (deviation 7: `WorkingTree` holds no
/// `ObjectStore` reference, so the store is threaded in as a parameter).
///
/// Resolves the entry's link group via `read_link_group`. If the path has no
/// group, upsert just that path with the new hash and return 1. Otherwise
/// collect every LIVE (non-Deleted) working-tree path whose resolved group id
/// equals the target, and upsert each with `hash = new_hash` while preserving
/// its own `mode`/`uid`/`gid`/`attrs`. Returns the number of updated entries.
///
/// O(tree) per group write is acceptable for Phase 2 — a group index (path →
/// group-id) is a Phase 3+ optimization that collapses this to O(members).
pub fn update_link_group(
    wt: &WorkingTree,
    store: &ObjectStore,
    path: &[u8],
    new_hash: Hash,
) -> Result<usize> {
    // Resolve the target group id from the named path.
    let Some(target) = read_link_group(store, &wt.lookup(path).ok_or_else(|| {
        CasError::InvalidInput(format!(
            "update_link_group: path {} not present",
            String::from_utf8_lossy(path)
        ))
    })?)?
    else {
        // No group → upsert just this path (preserve its metadata, only the
        // hash changes).
        let e = wt.lookup(path).ok_or_else(|| {
            CasError::InvalidInput(format!(
                "update_link_group: path {} vanished",
                String::from_utf8_lossy(path)
            ))
        })?;
        wt.upsert(
            path,
            Entry {
                hash: new_hash,
                ..e
            },
        );
        return Ok(1);
    };

    // Collect live members of the target group. We cannot upsert during
    // `for_each_including_deleted` (it holds the lock), so collect first.
    let mut members: Vec<(Vec<u8>, Entry)> = Vec::new();
    wt.for_each_including_deleted(&mut |p, e| {
        if e.kind == EntryKind::Deleted {
            return; // tombstones are not live members
        }
        // read_link_group is a CAS read; safe to perform inside the callback
        // because it takes the store lock, not the tree lock. Ignore decode
        // errors on foreign attrs blocks (no group on read failure → skip).
        if let Ok(Some(g)) = read_link_group(store, e) {
            if g == target {
                members.push((p.to_vec(), *e));
            }
        }
    });

    for (p, e) in &members {
        // Only the hash changes; mode/uid/gid/attrs are preserved.
        wt.upsert(
            p,
            Entry {
                hash: new_hash,
                ..*e
            },
        );
    }

    Ok(members.len())
}

/// `st_nlink`: the group's LIVE (non-Deleted) path count. A path with no
/// group reports 1 (itself).
pub fn link_count(wt: &WorkingTree, store: &ObjectStore, path: &[u8]) -> Result<usize> {
    let entry = wt.lookup(path).ok_or_else(|| {
        CasError::InvalidInput(format!(
            "link_count: path {} not present",
            String::from_utf8_lossy(path)
        ))
    })?;
    let Some(target) = read_link_group(store, &entry)? else {
        return Ok(1);
    };

    let mut count = 0usize;
    wt.for_each_including_deleted(&mut |_p, e| {
        if e.kind == EntryKind::Deleted {
            return;
        }
        if let Ok(Some(g)) = read_link_group(store, e) {
            if g == target {
                count += 1;
            }
        }
    });
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob_entry() -> Entry {
        Entry { kind: EntryKind::Blob, hash: crate::hash::object_hash(b"blob", b"x"),
                mode: 0o100644, uid: 0, gid: 0, attrs: None }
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
            if p == b"/a" { saw_deleted = e.kind == EntryKind::Deleted; }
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
        wt.for_each_including_deleted(&mut |p, _| if p == b"/tmp-x" { found = true; });
        assert!(!found, "delta-only path removal must erase outright");

        // path present in base -> whiteout kept
        let mut base = BTreeMap::new();
        base.insert(b"/keep".to_vec(), blob_entry());
        wt.set_base(base);
        wt.remove(b"/keep");
        let mut kinds = Vec::new();
        wt.for_each_including_deleted(&mut |p, e| if p == b"/keep" { kinds.push(e.kind); });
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
            if p == b"/src" { found_deleted = e.kind == EntryKind::Deleted; }
        });
        assert!(found_deleted, "source-origin path removal must leave a whiteout");
    }

    #[test]
    fn delta_wins_and_iteration_is_byte_sorted() {
        let wt = WorkingTree::new();
        let mut base = BTreeMap::new();
        base.insert(b"/b".to_vec(), blob_entry());
        base.insert(b"/d".to_vec(), Entry { kind: EntryKind::Symlink, ..blob_entry() });
        wt.set_base(base);
        let mut marker = blob_entry();
        marker.mode = 0o100777; // distinguishable
        wt.upsert(b"/b", marker); // shadows base
        wt.upsert(b"/a", blob_entry());
        let mut seen: Vec<(Vec<u8>, u32)> = Vec::new();
        wt.for_each_including_deleted(&mut |p, e| seen.push((p.to_vec(), e.mode)));
        assert_eq!(seen.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
                   vec![b"/a".to_vec(), b"/b".to_vec(), b"/d".to_vec()]);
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
                if rng.next() % 3 == 0 { wt.remove(&p); model_delta.insert(p, None); }
                else { let e = blob_entry(); wt.upsert(&p, e); model_delta.insert(p, Some(e)); }
            }
            // publish base
            let mut merged = model_base.clone();
            // NOTE: brief literally had `model_delta.drain()`, but
            // BTreeMap::drain is unstable/nightly-only on Rust 1.94.0 stable.
            // `std::mem::take` is the stable idiom with identical semantics:
            // empty the map, yield all entries by value. (See report.)
            for (p, v) in std::mem::take(&mut model_delta) {
                match v { Some(e) => { merged.insert(p, e); } None => { merged.remove(&p); } }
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
                        if !in_base && !origins.contains(&p) { model_delta.remove(&p); }
                        else { model_delta.insert(p, None); }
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
            x ^= x << 13; x ^= x >> 7; x ^= x << 17;
            self.0 = x; x
        }
    }
}

#[cfg(test)]
mod link_tests {
    use crate::attrs::{derive_link_group_id, read_link_group, AttrsBlock};
    use crate::hash::object_hash;
    use crate::object_store::ObjectStore;
    use crate::working_tree::{Entry, EntryKind, WorkingTree};

    fn tmp() -> (tempfile::TempDir, ObjectStore) {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::new(d.path());
        s.init_layout().unwrap();
        (d, s)
    }

    #[test]
    fn group_id_is_deterministic_and_membership_scoped() {
        let content = object_hash(b"blob", b"data");
        let g1 = derive_link_group_id(&content, &[b"/a".to_vec(), b"/b".to_vec()]);
        let g2 = derive_link_group_id(&content, &[b"/b".to_vec(), b"/a".to_vec()]); // order-indep
        assert_eq!(g1, g2);
        // adding a member changes the id (membership IS the identity)
        let g3 = derive_link_group_id(&content, &[b"/a".to_vec(), b"/b".to_vec(), b"/0".to_vec()]);
        assert_ne!(g1, g3);
        // same content, disjoint path sets -> distinct ids (no false merge)
        let g4 = derive_link_group_id(&content, &[b"/x".to_vec(), b"/y".to_vec()]);
        assert_ne!(g1, g4);
    }

    #[test]
    fn write_through_one_path_updates_all_members() {
        let (_d, s) = tmp();
        let content = object_hash(b"blob", b"shared");
        let members = [b"/a".to_vec(), b"/usr/bin/b".to_vec(), b"/c".to_vec()];
        let gid = derive_link_group_id(&content, &members);
        let attrs = crate::attrs::write_attrs_block(&s, &AttrsBlock {
            xattrs: vec![], device: None, link_group: Some(gid) }).unwrap();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        for m in &members {
            wt.upsert(m, Entry { kind: EntryKind::Blob, hash: content,
                                 mode: 0o100644, uid: 0, gid: 0, attrs: Some(attrs) });
        }
        assert_eq!(crate::working_tree::link_count(&wt, &s, b"/a").unwrap(), 3);
        let newc = object_hash(b"blob", b"edited");
        let n = crate::working_tree::update_link_group(&wt, &s, b"/usr/bin/b", newc).unwrap();
        assert_eq!(n, 3);
        for m in &members {
            assert_eq!(wt.lookup(m).unwrap().hash, newc, "{:?} not updated", String::from_utf8_lossy(m));
        }
    }

    #[test]
    fn unlink_one_member_keeps_rest_of_group() {
        let (_d, s) = tmp();
        let content = object_hash(b"blob", b"shared");
        let members = [b"/a".to_vec(), b"/b".to_vec(), b"/c".to_vec()];
        let gid = derive_link_group_id(&content, &members);
        let attrs = crate::attrs::write_attrs_block(&s, &AttrsBlock {
            xattrs: vec![], device: None, link_group: Some(gid) }).unwrap();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        for m in &members {
            wt.upsert(m, Entry { kind: EntryKind::Blob, hash: content,
                                 mode: 0o100644, uid: 0, gid: 0, attrs: Some(attrs) });
        }
        wt.remove(b"/b");
        assert_eq!(crate::working_tree::link_count(&wt, &s, b"/a").unwrap(), 2);
        // write still propagates to the surviving members only
        let newc = object_hash(b"blob", b"v2");
        assert_eq!(crate::working_tree::update_link_group(&wt, &s, b"/c", newc).unwrap(), 2);
        assert_eq!(wt.lookup(b"/a").unwrap().hash, newc);
        assert!(wt.lookup(b"/b").is_none());
    }

    #[test]
    fn ungrouped_path_updates_only_itself() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        wt.upsert(b"/solo", Entry { kind: EntryKind::Blob, hash: object_hash(b"blob", b"x"),
                                    mode: 0o100644, uid: 0, gid: 0, attrs: None });
        let n = crate::working_tree::update_link_group(&wt, &s, b"/solo", object_hash(b"blob", b"y")).unwrap();
        assert_eq!(n, 1);
        assert!(read_link_group(&s, &wt.lookup(b"/solo").unwrap()).unwrap().is_none());
    }
}
