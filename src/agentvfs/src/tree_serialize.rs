//! Tree object serialization, v1 format. Ports src/cas/tree_serialize.cpp.
//! v1 body: count_u32_le || per entry (sorted by name bytes):
//!   name_len_u16_le || name || mode_u32_le || kind_u8 || hash_32
//! No padding. Tombstones (Deleted) are serialized; Blob/Symlink entries
//! with ZERO_HASH are skipped (never materialized).
#![deny(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, Hash, ZERO_HASH};
use crate::object_store::ObjectStore;
use crate::working_tree::{Entry, EntryKind, WorkingTree};

/// Splits `s` at the LAST occurrence of `sep`, returning `(before, after)`
/// with `sep` removed from both halves. Mirrors C++ `path.rfind('/')` used by
/// the parent/name split in `serialize_working_tree`. Written with `.iter()`
/// (no `[..idx]` slicing) so the module's `#![deny(clippy::indexing_slicing)]`
/// holds without an `#[allow]` escape.
fn rsplit_byte(s: &[u8], sep: u8) -> Option<(&[u8], &[u8])> {
    let idx = s.iter().rposition(|&b| b == sep)?;
    let (before, rest) = s.split_at(idx);
    Some((before, rest.get(1..).unwrap_or(&[])))
}

pub fn serialize_tree_v1(children: &[(Vec<u8>, Entry)]) -> Vec<u8> {
    let mut sorted: Vec<&(Vec<u8>, Entry)> = children.iter().collect();
    // std::string::operator< = unsigned byte compare; BTreeMap<Vec<u8>> matches.
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut buf = (sorted.len() as u32).to_le_bytes().to_vec();
    for (name, e) in sorted {
        buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
        buf.extend_from_slice(name);
        buf.extend_from_slice(&e.mode.to_le_bytes());
        buf.push(e.kind as u8);
        buf.extend_from_slice(&e.hash.0);
    }
    buf
}

pub fn deserialize_tree_entries(body: &[u8]) -> Result<Vec<(Vec<u8>, Entry)>> {
    // v2 dispatch lands here in Task 12 (magic b"AVT2").
    deserialize_tree_entries_v1(body)
}

fn deserialize_tree_entries_v1(body: &[u8]) -> Result<Vec<(Vec<u8>, Entry)>> {
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize| -> Result<&[u8]> {
        if *pos + n > body.len() {
            return Err(CasError::Corrupt("tree body truncated".into()));
        }
        let s = body.get(*pos..*pos + n).ok_or_else(|| {
            CasError::Corrupt("tree body truncated".into())
        })?;
        *pos += n;
        Ok(s)
    };
    let count = u32::from_le_bytes(take(&mut pos, 4)?.try_into().map_err(|_| {
        CasError::Corrupt("tree count field".into())
    })?);
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let name_len = u16::from_le_bytes(take(&mut pos, 2)?.try_into().map_err(|_| {
            CasError::Corrupt("name_len field".into())
        })?) as usize;
        let name = take(&mut pos, name_len)?.to_vec();
        let mode = u32::from_le_bytes(take(&mut pos, 4)?.try_into().map_err(|_| {
            CasError::Corrupt("mode field".into())
        })?);
        // `take(.., 1)?` yields `&[u8]`; `.first()` collapses the empty/multi
        // cases into `None` (take already guarantees length 1, but the slice
        // type can't prove it, so the brief's `[k]` pattern is non-exhaustive).
        // Semantics identical to the brief's match on the single byte.
        let kind = match take(&mut pos, 1)?.first() {
            Some(0) => EntryKind::Blob,
            Some(1) => EntryKind::Tree,
            Some(2) => EntryKind::Symlink,
            Some(3) => EntryKind::Deleted,
            Some(k) => {
                return Err(CasError::Corrupt(format!("unknown entry kind {k}")))
            }
            None => return Err(CasError::Corrupt("tree body truncated".into())),
        };
        let mut h = [0u8; 32];
        h.copy_from_slice(take(&mut pos, 32)?);
        out.push((name, Entry { kind, hash: Hash(h), mode, uid: 0, gid: 0, attrs: None }));
    }
    if pos != body.len() {
        return Err(CasError::Corrupt("trailing bytes after tree entries".into()));
    }
    Ok(out)
}

/// Serializes a `WorkingTree` into a tree-object DAG rooted at the returned
/// hash. Ports `tree_serialize.cpp:65-158`.
///
/// Layout: collect every (parent_vpath → children) pair into `dirs`; every
/// Tree path is added even when childless so empty directories survive. Dirs
/// are processed deepest-first so each Tree child's hash can be patched from
/// the already-computed child-tree hash before that directory's body is
/// written. Children are sorted by unsigned byte compare on name inside
/// `serialize_tree_v1`, matching the C++ `std::string` ordering.
pub fn serialize_working_tree_v1(
    wt: &WorkingTree,
    store: &ObjectStore,
    written_hashes: &mut Vec<Hash>,
    referenced_leaf_hashes: Option<&mut Vec<Hash>>,
) -> Result<Hash> {
    // dirs: parent_vpath → Vec<(name, entry)>. BTreeMap<Vec<u8>> matches the
    // C++ std::map<std::string> unsigned-byte ordering, though ordering here is
    // only used to derive dir_paths; the per-dir sort happens in serialize_tree_v1.
    let mut dirs: std::collections::BTreeMap<Vec<u8>, Vec<(Vec<u8>, Entry)>> =
        std::collections::BTreeMap::new();

    let mut leaves: Option<&mut Vec<Hash>> = referenced_leaf_hashes;

    // Pass 1: walk the merged view (including Deleted) and bucket each entry
    // under its parent vpath (tree_serialize.cpp:73-98).
    wt.for_each_including_deleted(&mut |path, entry| {
        // Skip rule (:73-77): never-materialized Blob/Symlink entries are
        // dropped. Tombstones (Deleted) and Tree entries pass through.
        if (entry.kind == EntryKind::Blob || entry.kind == EntryKind::Symlink)
            && entry.hash == ZERO_HASH
        {
            return;
        }

        // rsplit_byte('/') mirrors the C++ rfind('/'): splits at the LAST
        // slash. parent of b"/a/b" is b"/a"; parent of b"/a" is b"/"
        // (rsplit yields before=b"/"); a path with no slash falls back to
        // parent=b"/" (shouldn't happen for well-formed vpaths). Uses a
        // helper instead of `path[..idx]` slicing so the deny-indexing lint
        // holds without an `#[allow]` escape.
        let (parent, name): (Vec<u8>, Vec<u8>) = match rsplit_byte(path, b'/') {
            Some(([], after)) => (b"/".to_vec(), after.to_vec()),
            Some((before, after)) => (before.to_vec(), after.to_vec()),
            None => (b"/".to_vec(), path.to_vec()),
        };
        if name.is_empty() {
            return; // :91
        }
        // referenced_leaf_hashes: Blob/Symlink with a real hash (:92-96).
        if let Some(out) = leaves.as_deref_mut() {
            if (entry.kind == EntryKind::Blob || entry.kind == EntryKind::Symlink)
                && entry.hash != ZERO_HASH
            {
                out.push(entry.hash);
            }
        }
        dirs.entry(parent).or_default().push((name, *entry));
    });

    // dir_hashes accumulates each directory's published tree hash.
    let mut dir_hashes: std::collections::BTreeMap<Vec<u8>, Hash> =
        std::collections::BTreeMap::new();

    // Seed dir_paths with every parent seen so far (:102-103).
    let mut dir_paths: Vec<Vec<u8>> = dirs.keys().cloned().collect();

    // Pass 2 (:104-111): every visible Tree path becomes a directory even when
    // it has no children of its own (empty-dir survival). Visible iteration
    // (for_each) is correct: a Deleted directory entry is not a directory.
    wt.for_each(&mut |path, entry| {
        if entry.kind == EntryKind::Tree && !dirs.contains_key(path) {
            dirs.insert(path.to_vec(), Vec::new());
            dir_paths.push(path.to_vec());
        }
    });

    // Process deepest-first (:112-113) so a Tree child's hash is already in
    // dir_hashes when its parent directory is encoded. Ties (same byte length)
    // can never be in an ancestor relationship, so the unstable sort is safe.
    dir_paths.sort_by_key(|p| std::cmp::Reverse(p.len()));

    for dir in &dir_paths {
        // Borrow children for this dir; default to empty if absent (defensive —
        // dir_paths only contains keys we inserted into dirs above).
        let children = dirs.get_mut(dir).expect("dir_paths entry missing in dirs");
        // Before encoding: validate every child name fits u16 (:brief). The C++
        // silently truncates name.size() into uint16_t; Rust refuses instead.
        for (name, _e) in children.iter() {
            if name.len() > u16::MAX as usize {
                return Err(CasError::InvalidInput(format!(
                    "entry name length {} exceeds u16 maximum in directory {}",
                    name.len(),
                    String::from_utf8_lossy(dir)
                )));
            }
        }
        // Patch each Tree child's hash from the child directory's hash (:117-125).
        for (name, entry) in children.iter_mut() {
            if entry.kind == EntryKind::Tree {
                let child_path: Vec<u8> = if dir.as_slice() == b"/" {
                    let mut p = b"/".to_vec();
                    p.extend_from_slice(name);
                    p
                } else {
                    let mut p = dir.clone();
                    p.push(b'/');
                    p.extend_from_slice(name);
                    p
                };
                if let Some(child_hash) = dir_hashes.get(&child_path) {
                    entry.hash = *child_hash;
                }
            }
        }
        // Encode and write. The C++ uses ZERO_HASH as a write-failure sentinel
        // with a side-channel error string; the Rust ObjectStore returns
        // Result<Hash>, so just propagate the error.
        let body = serialize_tree_v1(children);
        let h = store.write_tree(&body)?;
        written_hashes.push(h);
        dir_hashes.insert(dir.clone(), h);
    }

    // Root = the "/" directory's hash if any entry was serialized at all
    // (:143-144); otherwise write an explicit empty root tree (:145-157).
    if let Some(root_hash) = dir_hashes.get(b"/".as_slice()) {
        Ok(*root_hash)
    } else {
        let body = serialize_tree_v1(&[]);
        let h = store.write_tree(&body)?;
        written_hashes.push(h);
        Ok(h)
    }
}

/// Rebuilds a `WorkingTree` from a serialized root tree via explicit-stack
/// DFS. On success publishes the rebuilt map via `wt.set_base` (authoritative
/// base, empty delta); on ANY failure returns `Err` with `wt` untouched.
/// Ports `tree_serialize.cpp:160-218`.
///
/// Error mapping (verbatim, matched by `checkpoint.cpp:188`):
///   read_tree failure → stat the object file:
///     - not-found       → `CasError::Missing("tree object missing: <hex>")`
///     - stat error      → `"failed to inspect tree object: <hex>: <msg>"`
///     - otherwise       → `CasError::Unreadable("tree object unreadable: <hex>")`
///   parse failure       → `CasError::Corrupt("corrupt tree object: <hex>")`
pub fn rebuild_working_tree(root: &Hash, store: &ObjectStore, wt: &WorkingTree) -> Result<()> {
    // Scratch map accumulates every entry (including Deleted tombstones); only
    // published on full success (:166, :216).
    let mut scratch: std::collections::BTreeMap<Vec<u8>, Entry> =
        std::collections::BTreeMap::new();

    struct DirWork {
        hash: Hash,
        prefix: Vec<u8>,
    }
    let mut stack: Vec<DirWork> = vec![DirWork {
        hash: *root,
        prefix: b"/".to_vec(),
    }];

    while let Some(work) = stack.pop() {
        let body = match store.read_tree(&work.hash) {
            Ok(b) => b,
            Err(_read_err) => {
                // tree_serialize.cpp:180-199: distinguish missing (GC
                // compaction) from unreadable/corrupt by stat-ing the object
                // path. A present-but-failed read is "unreadable"; a missing
                // file is "missing"; a stat error is its own diagnostic.
                let hex = hash_to_hex(&work.hash);
                let path = store.object_path(&work.hash);
                return Err(match std::fs::symlink_metadata(&path) {
                    Ok(_meta) => {
                        // Path exists, but read_tree failed (wrong tag, short
                        // read, perms, …) → not GC compaction.
                        CasError::Unreadable(format!("tree object unreadable: {hex}"))
                    }
                    Err(stat_err)
                        if stat_err.kind() == std::io::ErrorKind::NotFound
                            || stat_err.kind() == std::io::ErrorKind::NotADirectory =>
                    {
                        CasError::Missing(format!("tree object missing: {hex}"))
                    }
                    Err(stat_err) => CasError::Unreadable(format!(
                        "failed to inspect tree object: {hex}: {stat_err}"
                    )),
                });
            }
        };

        let entries = match deserialize_tree_entries(&body) {
            Ok(e) => e,
            Err(_) => {
                let hex = hash_to_hex(&work.hash);
                return Err(CasError::Corrupt(format!("corrupt tree object: {hex}")));
            }
        };

        for (name, entry) in entries {
            // path = (prefix == "/") ? "/" + name : prefix + "/" + name (:208)
            let path: Vec<u8> = if work.prefix.as_slice() == b"/" {
                let mut p = b"/".to_vec();
                p.extend_from_slice(&name);
                p
            } else {
                let mut p = work.prefix.clone();
                p.push(b'/');
                p.extend_from_slice(&name);
                p
            };
            if entry.kind == EntryKind::Tree {
                stack.push(DirWork {
                    hash: entry.hash,
                    prefix: path.clone(),
                });
            }
            scratch.insert(path, entry);
        }
    }

    // Publish only on full success (:216). On any error path above we return
    // without touching `wt`, so a rebuild failure leaves it pristine.
    wt.set_base(scratch);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_store::ObjectStore;
    use crate::working_tree::{Entry, EntryKind, WorkingTree};
    use crate::hash::{object_hash, Hash, ZERO_HASH};

    fn tmp() -> (tempfile::TempDir, ObjectStore) {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::new(d.path());
        s.init_layout().unwrap();
        (d, s)
    }
    fn blob(mode: u32) -> Entry {
        Entry { kind: EntryKind::Blob, hash: object_hash(b"blob", b"c"),
                mode, uid: 0, gid: 0, attrs: None }
    }
    fn tree_e() -> Entry {
        Entry { kind: EntryKind::Tree, hash: ZERO_HASH, mode: 0o40755, uid: 0, gid: 0, attrs: None }
    }

    #[test]
    fn v1_body_layout_byte_exact() {
        // one dir, two children; verify exact bytes (spec: name_len || name ||
        // mode || kind || hash; children sorted by name bytes)
        let kids = vec![
            (b"b".to_vec(), blob(0o100644)),
            (b"a".to_vec(), tree_e()),
        ];
        let body = serialize_tree_v1(&kids);
        let mut expect = 2u32.to_le_bytes().to_vec();
        // "a" sorts first
        expect.extend_from_slice(&1u16.to_le_bytes());
        expect.push(b'a');
        expect.extend_from_slice(&0o40755u32.to_le_bytes());
        expect.push(1u8); // Tree
        expect.extend_from_slice(&[0u8; 32]);
        expect.extend_from_slice(&1u16.to_le_bytes());
        expect.push(b'b');
        expect.extend_from_slice(&0o100644u32.to_le_bytes());
        expect.push(0u8); // Blob
        expect.extend_from_slice(blob(0o100644).hash.0.as_slice());
        assert_eq!(body, expect);
    }

    #[test]
    fn zero_hash_blob_and_symlink_entries_are_skipped() {
        // tree_serialize.cpp:73-77 — never-materialized entries are dropped.
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        wt.upsert(b"/real", blob(0o100644));
        wt.upsert(b"/ghost", Entry { kind: EntryKind::Blob, hash: ZERO_HASH,
                                      mode: 0o100644, uid: 0, gid: 0, attrs: None });
        let mut written = Vec::new();
        let root = serialize_working_tree_v1(&wt, &s, &mut written, None).unwrap();
        let body = s.read_tree(&root).unwrap();
        let entries = deserialize_tree_entries(&body).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, b"real");
    }

    #[test]
    fn tombstones_are_serialized_and_survive_rebuild() {
        // test_tree_rebuild.cpp:74-75 — whiteouts survive rebuild.
        let (_d, s) = tmp();
        let mut base: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
        base.insert(b"/d".to_vec(), tree_e());
        base.insert(b"/d/gone".to_vec(), blob(0o100644));
        let wt = WorkingTree::new();
        wt.set_base(base);
        wt.remove(b"/d/gone"); // in base -> whiteout kept
        let mut written = Vec::new();
        let root = serialize_working_tree_v1(&wt, &s, &mut written, None).unwrap();
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).unwrap();
        let mut kinds: Vec<(Vec<u8>, EntryKind)> = Vec::new();
        rebuilt.for_each_including_deleted(&mut |p, e| kinds.push((p.to_vec(), e.kind)));
        assert!(kinds.iter().any(|(p, k)| p == b"/d/gone" && *k == EntryKind::Deleted));
        assert!(rebuilt.lookup(b"/d").is_some());
    }

    #[test]
    fn roundtrip_arbitrary_tree() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        wt.upsert(b"/etc", tree_e());
        wt.upsert(b"/etc/hostname", blob(0o100644));
        wt.upsert(b"/bin", tree_e());
        wt.upsert(b"/bin/sh", Entry { kind: EntryKind::Symlink,
            hash: object_hash(b"blob", b"busybox"), mode: 0o120777, uid: 0, gid: 0, attrs: None });
        let mut written = Vec::new();
        let mut leaves = Vec::new();
        let root = serialize_working_tree_v1(&wt, &s, &mut written, Some(&mut leaves)).unwrap();
        assert!(!root.is_zero());
        assert!(leaves.contains(&object_hash(b"blob", b"busybox")));
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).unwrap();
        assert_eq!(rebuilt.lookup(b"/etc/hostname").unwrap().mode, 0o100644);
        assert_eq!(rebuilt.lookup(b"/bin/sh").unwrap().kind, EntryKind::Symlink);
        // re-serialize the rebuilt tree: same root hash (fixpoint)
        let mut written2 = Vec::new();
        let root2 = serialize_working_tree_v1(&rebuilt, &s, &mut written2, None).unwrap();
        assert_eq!(root, root2);
    }

    #[test]
    fn missing_unreadable_corrupt_distinction_is_verbatim() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        // missing: no such object at all
        let gone = object_hash(b"tree", b"never-written");
        let err = rebuild_working_tree(&gone, &s, &wt).unwrap_err();
        assert!(err.to_string().starts_with("tree object missing: "), "{}", err);
        // corrupt: object exists, body claims 5 entries but carries no data
        let bad = s.write_tree(&5u32.to_le_bytes()).unwrap();
        let err2 = rebuild_working_tree(&bad, &s, &wt).unwrap_err();
        assert!(err2.to_string().starts_with("corrupt tree object: "), "{}", err2);
        // and wt is untouched on failure (test_tree_rebuild.cpp:95-97)
        assert!(wt.lookup(b"/anything").is_none());
    }

    #[test]
    fn deserialize_rejects_truncation_and_trailing_garbage() {
        assert!(deserialize_tree_entries(&[]).is_err()); // < 4 bytes
        let mut body = 1u32.to_le_bytes().to_vec();
        body.extend_from_slice(&3u16.to_le_bytes());
        body.extend_from_slice(b"ab"); // name_len says 3, only 2 present
        assert!(deserialize_tree_entries(&body).is_err());
        // trailing garbage after count entries -> rejected (deviation 6: C++
        // ignores it; the guest-facing parser must not)
        let good = serialize_tree_v1(&[(b"a".to_vec(), blob(0o100644))]);
        let mut trailed = good.clone();
        trailed.push(0xEE);
        assert!(deserialize_tree_entries(&trailed).is_err());
        // unknown kind byte
        let mut badkind = good.clone();
        let idx = 4 + 2 + 1 + 4; // count + name_len + name + mode
        badkind[idx] = 99;
        assert!(deserialize_tree_entries(&badkind).is_err());
    }

    #[test]
    fn name_length_boundary_u16() {
        // The corpus fixture that no filesystem can hold (NAME_MAX = 255):
        // name_len_u16 max is 65535; longer names must be rejected, not
        // truncated (C++ truncates silently — a uint16_t wrap — so Rust is
        // deliberately stricter here; the C++ never produces such bodies).
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        let ok_name = vec![b'n'; 65535];
        let mut p_ok = b"/".to_vec();
        p_ok.extend_from_slice(&ok_name);
        wt.upsert(&p_ok, blob(0o100644));
        let mut w = Vec::new();
        assert!(serialize_working_tree_v1(&wt, &s, &mut w, None).is_ok());

        let wt2 = WorkingTree::new();
        wt2.set_base(Default::default());
        let bad_name = vec![b'n'; 65536];
        let mut p_bad = b"/".to_vec();
        p_bad.extend_from_slice(&bad_name);
        wt2.upsert(&p_bad, blob(0o100644));
        let mut w2 = Vec::new();
        assert!(serialize_working_tree_v1(&wt2, &s, &mut w2, None).is_err());
    }

    #[test]
    fn empty_tree_writes_empty_root() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        let mut written = Vec::new();
        let root = serialize_working_tree_v1(&wt, &s, &mut written, None).unwrap();
        // blake3("tree" || le32(0)) — the C++ empty-root vector
        assert_eq!(crate::hash::hash_to_hex(&root),
                   "a54658e3e0c0d04b4f424999f78ea2fc8a937c6c0d8752d2aeb67f967ab8ac42");
    }

    use std::collections::BTreeMap;
}
