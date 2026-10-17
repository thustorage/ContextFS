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

/// Minimum serialized size of one v1 tree entry (zero-length name, no attrs):
/// name_len_u16(2) + mode_u32(4) + kind_u8(1) + hash(32) = 39 bytes.
const MIN_V1_ENTRY_BYTES: usize = 39;

/// Minimum serialized size of one v2 tree entry (zero-length name, no attrs):
/// name_len_u16(2) + mode_u32(4) + uid_u32(4) + gid_u32(4) + kind_u8(1)
/// + flags_u8(1) + hash(32) = 48 bytes.
const MIN_V2_ENTRY_BYTES: usize = 48;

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

/// v2 tree body encoder. Layout (magic is LITERAL BYTES):
/// `b"AVT2"` || version_u32_le(2) || count_u32_le || per entry (sorted by name):
/// name_len_u16 || name || mode_u32 || uid_u32 || gid_u32 || kind_u8 ||
/// flags_u8 || hash_32 || [attrs_hash_32 iff flags bit0].
///
/// The flags byte carries a single bit today: bit0 = an attrs side-table is
/// attached (attrs_hash follows). Reserved bits are written zero.
pub fn serialize_tree_v2(children: &[(Vec<u8>, Entry)]) -> Vec<u8> {
    let mut sorted: Vec<&(Vec<u8>, Entry)> = children.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut buf = Vec::new();
    buf.extend_from_slice(b"AVT2");
    buf.extend_from_slice(&2u32.to_le_bytes());
    buf.extend_from_slice(&(sorted.len() as u32).to_le_bytes());
    for (name, e) in sorted {
        buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
        buf.extend_from_slice(name);
        buf.extend_from_slice(&e.mode.to_le_bytes());
        buf.extend_from_slice(&e.uid.to_le_bytes());
        buf.extend_from_slice(&e.gid.to_le_bytes());
        buf.push(e.kind as u8);
        let flags: u8 = if e.attrs.is_some() { 0x01 } else { 0x00 };
        buf.push(flags);
        buf.extend_from_slice(&e.hash.0);
        if let Some(ah) = e.attrs {
            buf.extend_from_slice(&ah.0);
        }
    }
    buf
}

/// Dispatches on the magic literal bytes: a body beginning with `b"AVT2"` is
/// v2, otherwise v1.
///
/// Rationale (carried per spec): a v1 body begins with `count_u32`. Reading
/// the magic `b"AVT2"` as a little-endian u32 yields 844,387,905 entries,
/// which at a 39-byte minimum per entry would need a ~32 GiB tree object —
/// physically unrepresentable. The magic is therefore an unambiguous
/// discriminator; it is compared as LITERAL BYTES, never as an integer.
pub fn deserialize_tree_entries(body: &[u8]) -> Result<Vec<(Vec<u8>, Entry)>> {
    if body.first_chunk::<4>() == Some(b"AVT2") {
        deserialize_tree_entries_v2(body)
    } else {
        deserialize_tree_entries_v1(body)
    }
}

fn deserialize_tree_entries_v1(body: &[u8]) -> Result<Vec<(Vec<u8>, Entry)>> {
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize| -> Result<&[u8]> {
        if *pos + n > body.len() {
            return Err(CasError::Corrupt("tree body truncated".into()));
        }
        let s = body
            .get(*pos..*pos + n)
            .ok_or_else(|| CasError::Corrupt("tree body truncated".into()))?;
        *pos += n;
        Ok(s)
    };
    let count = u32::from_le_bytes(
        take(&mut pos, 4)?
            .try_into()
            .map_err(|_| CasError::Corrupt("tree count field".into()))?,
    );
    // `count` is guest-controlled: a hand-crafted body can claim billions of
    // entries in a 4-byte prefix. Cap the pre-allocation hint at the most
    // entries that could actually fit in the remaining body (each entry is at
    // least MIN_V1_ENTRY_BYTES), so a bogus count can't trigger an OOM here.
    // This is only a hint; the loop's `take` calls bounds-check every byte and
    // return Corrupt long before `out` could grow past the cap, and `Vec::push`
    // grows dynamically regardless.
    let cap = (count as usize).min(body.len() / MIN_V1_ENTRY_BYTES);
    let mut out = Vec::with_capacity(cap);
    for _ in 0..count {
        let name_len = u16::from_le_bytes(
            take(&mut pos, 2)?
                .try_into()
                .map_err(|_| CasError::Corrupt("name_len field".into()))?,
        ) as usize;
        let name = take(&mut pos, name_len)?.to_vec();
        let mode = u32::from_le_bytes(
            take(&mut pos, 4)?
                .try_into()
                .map_err(|_| CasError::Corrupt("mode field".into()))?,
        );
        // `take(.., 1)?` yields `&[u8]`; `.first()` collapses the empty/multi
        // cases into `None` (take already guarantees length 1, but the slice
        // type can't prove it, so the brief's `[k]` pattern is non-exhaustive).
        // Semantics identical to the brief's match on the single byte.
        let kind = match take(&mut pos, 1)?.first() {
            Some(0) => EntryKind::Blob,
            Some(1) => EntryKind::Tree,
            Some(2) => EntryKind::Symlink,
            Some(3) => EntryKind::Deleted,
            Some(k) => return Err(CasError::Corrupt(format!("unknown entry kind {k}"))),
            None => return Err(CasError::Corrupt("tree body truncated".into())),
        };
        let mut h = [0u8; 32];
        h.copy_from_slice(take(&mut pos, 32)?);
        out.push((
            name,
            Entry {
                kind,
                hash: Hash(h),
                mode,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        ));
    }
    if pos != body.len() {
        return Err(CasError::Corrupt(
            "trailing bytes after tree entries".into(),
        ));
    }
    Ok(out)
}

/// Maps a serialized kind byte to `EntryKind`. Shared by the v1/v2 readers so
/// the v2 special kinds (Device/Fifo/Socket) resolve identically everywhere.
/// Returns `None` for an unknown discriminant (caller raises `Corrupt`).
fn kind_from_u8(b: u8) -> Option<EntryKind> {
    match b {
        0 => Some(EntryKind::Blob),
        1 => Some(EntryKind::Tree),
        2 => Some(EntryKind::Symlink),
        3 => Some(EntryKind::Deleted),
        4 => Some(EntryKind::Device),
        5 => Some(EntryKind::Fifo),
        6 => Some(EntryKind::Socket),
        _ => None,
    }
}

fn is_v2_only_kind(kind: EntryKind) -> bool {
    matches!(
        kind,
        EntryKind::Device | EntryKind::Fifo | EntryKind::Socket
    )
}

/// Strict v2 reader. Validates the `b"AVT2"` literal magic and `version == 2`,
/// then walks `count` entries with full bounds checking. An attrs_hash is read
/// iff the flags byte's bit0 is set; reserved flag bits are tolerated (forward
/// compat) but currently always zero. Unknown kind bytes are `Corrupt`.
fn deserialize_tree_entries_v2(body: &[u8]) -> Result<Vec<(Vec<u8>, Entry)>> {
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize| -> Result<&[u8]> {
        if *pos + n > body.len() {
            return Err(CasError::Corrupt("tree body truncated".into()));
        }
        let s = body
            .get(*pos..*pos + n)
            .ok_or_else(|| CasError::Corrupt("tree body truncated".into()))?;
        *pos += n;
        Ok(s)
    };
    // Magic already matched by the dispatcher; re-assert as literal bytes for
    // defense-in-depth (a future caller could invoke this reader directly).
    let magic = take(&mut pos, 4)?;
    if magic != b"AVT2" {
        return Err(CasError::Corrupt("tree body: bad magic".into()));
    }
    let version = u32::from_le_bytes(
        take(&mut pos, 4)?
            .try_into()
            .map_err(|_| CasError::Corrupt("tree version field".into()))?,
    );
    if version != 2 {
        return Err(CasError::Corrupt(format!(
            "tree body: unsupported version {version}"
        )));
    }
    let count = u32::from_le_bytes(
        take(&mut pos, 4)?
            .try_into()
            .map_err(|_| CasError::Corrupt("tree count field".into()))?,
    );
    // `count` is guest-controlled: cap the pre-allocation hint at the most
    // entries that could actually fit in the body (each v2 entry is at least
    // MIN_V2_ENTRY_BYTES), so a bogus count can't trigger an OOM here. Only a
    // hint; the loop's `take` bounds-checks every byte and returns Corrupt long
    // before `out` could exceed the cap, and `Vec::push` grows dynamically.
    let cap = (count as usize).min(body.len() / MIN_V2_ENTRY_BYTES);
    let mut out = Vec::with_capacity(cap);
    for _ in 0..count {
        let name_len = u16::from_le_bytes(
            take(&mut pos, 2)?
                .try_into()
                .map_err(|_| CasError::Corrupt("name_len field".into()))?,
        ) as usize;
        let name = take(&mut pos, name_len)?.to_vec();
        let mode = u32::from_le_bytes(
            take(&mut pos, 4)?
                .try_into()
                .map_err(|_| CasError::Corrupt("mode field".into()))?,
        );
        let uid = u32::from_le_bytes(
            take(&mut pos, 4)?
                .try_into()
                .map_err(|_| CasError::Corrupt("uid field".into()))?,
        );
        let gid = u32::from_le_bytes(
            take(&mut pos, 4)?
                .try_into()
                .map_err(|_| CasError::Corrupt("gid field".into()))?,
        );
        let kind = match take(&mut pos, 1)?.first() {
            Some(k) => kind_from_u8(*k)
                .ok_or_else(|| CasError::Corrupt(format!("unknown entry kind {k}")))?,
            None => return Err(CasError::Corrupt("tree body truncated".into())),
        };
        let flags = match take(&mut pos, 1)?.first() {
            Some(f) => *f,
            None => return Err(CasError::Corrupt("tree body truncated".into())),
        };
        let mut h = [0u8; 32];
        h.copy_from_slice(take(&mut pos, 32)?);
        // bit0 = attrs present; reserved bits tolerated (forward compat).
        let attrs = if flags & 0x01 != 0 {
            let mut ah = [0u8; 32];
            ah.copy_from_slice(take(&mut pos, 32)?);
            Some(Hash(ah))
        } else {
            None
        };
        out.push((
            name,
            Entry {
                kind,
                hash: Hash(h),
                mode,
                uid,
                gid,
                attrs,
            },
        ));
    }
    if pos != body.len() {
        return Err(CasError::Corrupt(
            "trailing bytes after tree entries".into(),
        ));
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
    serialize_working_tree_impl(
        wt,
        store,
        written_hashes,
        referenced_leaf_hashes,
        Version::V1,
    )
}

/// v2 serialize. Same collection/patching skeleton as v1 (factored into
/// `serialize_working_tree_impl`); only the per-dir body encoder differs — the
/// v2 encoder additionally writes uid/gid and the flags/attrs fields, which it
/// reads from each `Entry`. The skip rule is unchanged (Blob/Symlink only), so
/// special kinds (Device/Fifo/Socket) carrying ZERO_HASH serialize normally.
pub fn serialize_working_tree_v2(
    wt: &WorkingTree,
    store: &ObjectStore,
    written_hashes: &mut Vec<Hash>,
    referenced_leaf_hashes: Option<&mut Vec<Hash>>,
) -> Result<Hash> {
    serialize_working_tree_impl(
        wt,
        store,
        written_hashes,
        referenced_leaf_hashes,
        Version::V2,
    )
}

#[derive(Clone, Copy)]
enum Version {
    V1,
    V2,
}

impl Version {
    /// The body encoder for this format version. Both sort children by name
    /// (unsigned byte compare) internally; v2 adds uid/gid/kind/flags/hash and
    /// the optional attrs_hash per entry.
    fn encode(self, children: &[(Vec<u8>, Entry)]) -> Vec<u8> {
        match self {
            Version::V1 => serialize_tree_v1(children),
            Version::V2 => serialize_tree_v2(children),
        }
    }
}

/// Shared walk for both format versions. Ports `tree_serialize.cpp:65-158`.
///
/// Layout: collect every (parent_vpath → children) pair into `dirs`; every
/// Tree path is added even when childless so empty directories survive. Dirs
/// are processed deepest-first so each Tree child's hash can be patched from
/// the already-computed child-tree hash before that directory's body is
/// written. Children are sorted by unsigned byte compare on name inside the
/// chosen encoder, matching the C++ `std::string` ordering. The only per-
/// version difference is the encoder (`serialize_tree_v1` vs
/// `serialize_tree_v2`); the skip rule, dir collection, deepest-first
/// processing, and empty-root fallback are identical.
fn serialize_working_tree_impl(
    wt: &WorkingTree,
    store: &ObjectStore,
    written_hashes: &mut Vec<Hash>,
    referenced_leaf_hashes: Option<&mut Vec<Hash>>,
    version: Version,
) -> Result<Hash> {
    // Single locked snapshot of the merged tree (Phase 4 checkpoint
    // atomicity): both passes below read only this snapshot, never the tree
    // again. p111: the v2 walk takes the snapshot through
    // `serialize_context` — one lock hold that also swaps out the dirty set
    // and clones the last run's dir→hash cache, so a mutation can never
    // land in the snapshot without its dirty mark riding along.
    let (snapshot, reuse) = match version {
        Version::V2 => wt.serialize_context(),
        Version::V1 => {
            let mut snapshot: Vec<(Vec<u8>, Entry)> = Vec::new();
            wt.for_each_including_deleted(&mut |p, e| snapshot.push((p.to_vec(), *e)));
            (snapshot, None)
        }
    };

    // The fallible tail: on v2 success install the new reuse cache; on v2
    // failure return the taken dirty set (no mark is lost).
    let out = serialize_from_snapshot(
        store,
        &snapshot,
        written_hashes,
        referenced_leaf_hashes,
        version,
        reuse.as_ref(),
    );

    match (out, reuse) {
        (Ok((root, dir_hashes)), _) => {
            // V2 success always installs the reuse cache — including the
            // FIRST full walk (reuse=None): without this the cache never
            // comes into existence.
            if matches!(version, Version::V2) {
                wt.note_serialized(dir_hashes);
            }
            Ok(root)
        }
        (Err(e), Some(r)) => {
            wt.note_serialize_failed(r.dirty);
            Err(e)
        }
        (Err(e), None) => Err(e),
    }
}

/// The serialize tail: everything after the snapshot. Split out for p111 —
/// the reuse logic reads `reuse` (last run's dirty set + dir→hash cache)
/// and the Ok value carries this run's dir→hash map for
/// `note_serialized`. Behavior with `reuse = None` is byte-identical to
/// the pre-p111 full walk.
fn serialize_from_snapshot(
    store: &ObjectStore,
    snapshot: &[(Vec<u8>, Entry)],
    written_hashes: &mut Vec<Hash>,
    referenced_leaf_hashes: Option<&mut Vec<Hash>>,
    version: Version,
    reuse: Option<&crate::working_tree::SerializeReuse>,
) -> Result<(Hash, std::collections::BTreeMap<Vec<u8>, Hash>)> {
    // dirs: parent_vpath → Vec<(name, entry)>. BTreeMap<Vec<u8>> matches the
    // C++ std::map<std::string> unsigned-byte ordering, though ordering here is
    // only used to derive dir_paths; the per-dir sort happens in the encoder.
    let mut dirs: std::collections::BTreeMap<Vec<u8>, Vec<(Vec<u8>, Entry)>> =
        std::collections::BTreeMap::new();

    let mut leaves: Option<&mut Vec<Hash>> = referenced_leaf_hashes;
    let mut unsupported_v1: Option<(Vec<u8>, EntryKind)> = None;

    // Pass 1: bucket each snapshot entry under its parent vpath
    // (tree_serialize.cpp:73-98).
    for (path, entry) in snapshot {
        if matches!(version, Version::V1) && is_v2_only_kind(entry.kind) {
            if unsupported_v1.is_none() {
                unsupported_v1 = Some((path.clone(), entry.kind));
            }
            continue;
        }
        // Skip rule (:73-77): never-materialized Blob/Symlink entries are
        // dropped. Tombstones (Deleted) and Tree entries pass through. Special
        // kinds (Device/Fifo/Socket) legitimately carry ZERO_HASH and are NOT
        // skipped — the skip rule is Blob/Symlink ONLY (v2 roundtrip asserts
        // all 8 entries survive, including the special files).
        if (entry.kind == EntryKind::Blob || entry.kind == EntryKind::Symlink)
            && entry.hash == ZERO_HASH
        {
            continue;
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
            None => (b"/".to_vec(), path.clone()),
        };
        if name.is_empty() {
            continue; // :91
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
    }

    if let Some((path, kind)) = unsupported_v1 {
        return Err(CasError::InvalidInput(format!(
            "cannot serialize v2-only entry kind {} in v1 tree at {}",
            kind as u8,
            String::from_utf8_lossy(&path)
        )));
    }

    // dir_hashes accumulates each directory's published tree hash.
    let mut dir_hashes: std::collections::BTreeMap<Vec<u8>, Hash> =
        std::collections::BTreeMap::new();

    // Seed dir_paths with every parent seen so far (:102-103).
    let mut dir_paths: Vec<Vec<u8>> = dirs.keys().cloned().collect();

    // Pass 2 (:104-111): every visible Tree path becomes a directory even when
    // it has no children of its own (empty-dir survival). Read from the same
    // snapshot: Deleted entries have kind Deleted, so filtering on kind == Tree
    // matches the old visible-iteration (for_each) walk exactly.
    for (path, entry) in snapshot {
        if entry.kind == EntryKind::Tree && !dirs.contains_key(path) {
            dirs.insert(path.clone(), Vec::new());
            dir_paths.push(path.clone());
        }
    }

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
        // p111: reuse the last run's tree hash for a clean dir — the dir is
        // not in the dirty set AND every Tree child's hash equals the cached
        // run's (its own direct entries are unchanged by the dirty-set
        // invariant: every child-add/remove/modify marks the dir). Skips the
        // encode + blake3 + store probe entirely; the object is in the store
        // from the run that produced the cache. Cheap reject order: dirty
        // probe → cache probe → Tree-child compare (the path-join allocs only
        // happen for reuse candidates that have Tree children at all).
        let reuse_cache = reuse.filter(|r| !r.dirty.contains(dir.as_slice()));
        let cached = reuse_cache.and_then(|r| r.cache.get(dir).copied());
        if let (Some(h), Some(r)) = (cached, reuse_cache) {
            let children_same = children.iter().all(|(name, e)| {
                if e.kind != EntryKind::Tree {
                    return true;
                }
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
                r.cache.get(&child_path) == dir_hashes.get(&child_path)
            });
            if children_same {
                dir_hashes.insert(dir.clone(), h);
                continue;
            }
        }
        // Encode and write. The C++ uses ZERO_HASH as a write-failure sentinel
        // with a side-channel error string; the Rust ObjectStore returns
        // Result<Hash>, so just propagate the error. The encoder is selected by
        // `version`; v2's body additionally carries uid/gid/flags/attrs, but
        // the walk itself is identical.
        let body = version.encode(children);
        let h = store.write_tree(&body)?;
        written_hashes.push(h);
        dir_hashes.insert(dir.clone(), h);
    }

    // Root = the "/" directory's hash if any entry was serialized at all
    // (:143-144); otherwise write an explicit empty root tree (:145-157).
    if let Some(root_hash) = dir_hashes.get(b"/".as_slice()) {
        Ok((*root_hash, dir_hashes))
    } else {
        let body = version.encode(&[]);
        let h = store.write_tree(&body)?;
        written_hashes.push(h);
        Ok((h, dir_hashes))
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
///
/// Backend note: the pack backend resolves absence through its index, so its
/// read_tree already returns `CasError::Missing` with the verbatim prefix;
/// that is propagated directly (stat-ing its data.pack would wrongly report
/// "unreadable"). The directory backend never returns Missing from
/// read_tree, so the stat dance above is unchanged for it.
pub fn rebuild_working_tree(root: &Hash, store: &ObjectStore, wt: &WorkingTree) -> Result<()> {
    // Scratch map accumulates every entry (including Deleted tombstones); only
    // published on full success (:166, :216).
    let scratch = build_base_map(root, store)?;
    // Publish only on full success (:216). On any error path above we return
    // without touching `wt`, so a rebuild failure leaves it pristine.
    wt.set_base(scratch);
    Ok(())
}

/// Phase 5 rollback: the same rebuild, but the WorkingTree lock is held
/// across the scratch build AND the publish. A mutation racing a rollback
/// blocks for the rebuild duration instead of being acknowledged and then
/// discarded by `set_base`'s delta clear. Store reads under the tree lock
/// follow the WorkingTree -> ObjectStore lock order.
pub fn rebuild_working_tree_locked(
    root: &Hash,
    store: &ObjectStore,
    wt: &WorkingTree,
) -> Result<()> {
    wt.set_base_locked(|| build_base_map(root, store))
}

/// The scratch build half of `rebuild_working_tree`: DFS from `root`
/// accumulating every entry (including Deleted tombstones) into a fresh
/// base map. Pure store reads; no WorkingTree access.
fn build_base_map(
    root: &Hash,
    store: &ObjectStore,
) -> Result<std::collections::BTreeMap<Vec<u8>, Entry>> {
    let mut scratch: std::collections::BTreeMap<Vec<u8>, Entry> = std::collections::BTreeMap::new();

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
            // Pack backend: absence is an index miss, reported directly as
            // Missing with the verbatim prefix — propagate it (stat-ing
            // data.pack would misreport it as unreadable).
            Err(e @ CasError::Missing(_)) => return Err(e),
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
                    Err(stat_err) if stat_err.kind() == std::io::ErrorKind::NotFound => {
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

    Ok(scratch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attrs::write_attrs_block;
    use crate::hash::{object_hash, Hash, ZERO_HASH};
    use crate::object_store::ObjectStore;
    use crate::working_tree::{Entry, EntryKind, WorkingTree};

    fn tmp() -> (tempfile::TempDir, ObjectStore) {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::new(d.path());
        s.init_layout().unwrap();
        (d, s)
    }
    fn blob(mode: u32) -> Entry {
        Entry {
            kind: EntryKind::Blob,
            hash: object_hash(b"blob", b"c"),
            mode,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }
    fn tree_e() -> Entry {
        Entry {
            kind: EntryKind::Tree,
            hash: ZERO_HASH,
            mode: 0o40755,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }

    #[test]
    fn v1_body_layout_byte_exact() {
        // one dir, two children; verify exact bytes (spec: name_len || name ||
        // mode || kind || hash; children sorted by name bytes)
        let kids = vec![(b"b".to_vec(), blob(0o100644)), (b"a".to_vec(), tree_e())];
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
        wt.upsert(
            b"/ghost",
            Entry {
                kind: EntryKind::Blob,
                hash: ZERO_HASH,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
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
        assert!(kinds
            .iter()
            .any(|(p, k)| p == b"/d/gone" && *k == EntryKind::Deleted));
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
        wt.upsert(
            b"/bin/sh",
            Entry {
                kind: EntryKind::Symlink,
                hash: object_hash(b"blob", b"busybox"),
                mode: 0o120777,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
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
        assert!(
            err.to_string().starts_with("tree object missing: "),
            "{}",
            err
        );
        // corrupt: object exists, body claims 5 entries but carries no data
        let bad = s.write_tree(&5u32.to_le_bytes()).unwrap();
        let err2 = rebuild_working_tree(&bad, &s, &wt).unwrap_err();
        assert!(
            err2.to_string().starts_with("corrupt tree object: "),
            "{}",
            err2
        );
        // and wt is untouched on failure (test_tree_rebuild.cpp:95-97)
        assert!(wt.lookup(b"/anything").is_none());
    }

    #[test]
    fn non_directory_shard_is_inspection_failure_not_missing() {
        let (dir, s) = tmp();
        let wt = WorkingTree::new();
        let hash = object_hash(b"tree", b"blocked-by-nondirectory-shard");
        let hex = hash_to_hex(&hash);
        std::fs::write(dir.path().join("objects").join(&hex[..2]), b"not a directory").unwrap();

        let err = rebuild_working_tree(&hash, &s, &wt).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("failed to inspect tree object: "),
            "{err}"
        );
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
    fn deserialize_huge_bogus_count_does_not_oom() {
        // Regression for the fuzz-found OOM (task-18 short soak): a 4-byte v1
        // body whose count_u32 decodes to ~3.29e9 used to drive
        // `Vec::with_capacity(count)` into a ~119 GiB allocation that ASan's
        // RSS limit killed. The count is now capped at body.len()/MIN_*_BYTES,
        // so this must return Corrupt (truncated) without allocating.
        let crash = [0x3f, 0x0a, 0x10, 0xc4]; // count = 3_289_385_535 (LE), v1 path
        assert!(deserialize_tree_entries(&crash).is_err());

        // Same class for v2: magic + version + a huge count. Body is far too
        // short to hold even one entry, so this is Corrupt, not an allocation.
        let mut v2 = b"AVT2".to_vec();
        v2.extend_from_slice(&2u32.to_le_bytes()); // version
        v2.extend_from_slice(&u32::MAX.to_le_bytes()); // count = 4_294_967_295
        assert!(deserialize_tree_entries(&v2).is_err());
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
        assert_eq!(
            crate::hash::hash_to_hex(&root),
            "a54658e3e0c0d04b4f424999f78ea2fc8a937c6c0d8752d2aeb67f967ab8ac42"
        );
    }

    use std::collections::BTreeMap;

    // ---- v2 (task 12) ----

    fn blob2(attrs: Option<Hash>) -> Entry {
        Entry {
            kind: EntryKind::Blob,
            hash: object_hash(b"blob", b"c"),
            mode: 0o100644,
            uid: 1000,
            gid: 100,
            attrs,
        }
    }

    #[test]
    fn v2_roundtrip_with_uid_gid_attrs_special_kinds() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        // file with three xattrs (attrs block in CAS)
        let ah = write_attrs_block(
            &s,
            &crate::attrs::AttrsBlock {
                xattrs: vec![
                    (b"user.one".to_vec(), b"1".to_vec()),
                    (b"user.two".to_vec(), b"22".to_vec()),
                    (b"security.capability".to_vec(), vec![1, 0, 0, 2, 0, 0x20]),
                ],
                device: None,
                inode_id: None,
            },
        )
        .unwrap();
        wt.upsert(b"/bin/ping", blob2(Some(ah)));
        // intermediate dirs must exist as Tree entries — serialize only
        // patches hashes for Tree entries present in the tree; an uninserted
        // parent would orphan the whole subtree (C++ behaves identically).
        wt.upsert(b"/bin", tree_e());
        wt.upsert(b"/run", tree_e());
        // special files
        wt.upsert(b"/dev", tree_e());
        let dev_attrs = write_attrs_block(
            &s,
            &crate::attrs::AttrsBlock {
                xattrs: vec![],
                device: Some((1, 3)),
                inode_id: None,
            },
        )
        .unwrap();
        wt.upsert(
            b"/dev/null",
            Entry {
                kind: EntryKind::Device,
                hash: ZERO_HASH,
                mode: 0o20666,
                uid: 0,
                gid: 0,
                attrs: Some(dev_attrs),
            },
        );
        wt.upsert(
            b"/dev/loop0",
            Entry {
                kind: EntryKind::Device,
                hash: ZERO_HASH,
                mode: 0o60660,
                uid: 0,
                gid: 6,
                attrs: Some(
                    write_attrs_block(
                        &s,
                        &crate::attrs::AttrsBlock {
                            xattrs: vec![],
                            device: Some((7, 0)),
                            inode_id: None,
                        },
                    )
                    .unwrap(),
                ),
            },
        );
        wt.upsert(
            b"/run/fifo",
            Entry {
                kind: EntryKind::Fifo,
                hash: ZERO_HASH,
                mode: 0o10644,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
        wt.upsert(
            b"/run/sock",
            Entry {
                kind: EntryKind::Socket,
                hash: ZERO_HASH,
                mode: 0o140755,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
        let mut written = Vec::new();
        let root = serialize_working_tree_v2(&wt, &s, &mut written, None).unwrap();
        // magic + version at the head of the root tree object
        let body = s.read_tree(&root).unwrap();
        assert_eq!(&body[0..4], b"AVT2");
        assert_eq!(u32::from_le_bytes(body[4..8].try_into().unwrap()), 2);
        // rebuild and compare entry-for-entry
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).unwrap();
        let ping = rebuilt.lookup(b"/bin/ping").unwrap();
        assert_eq!((ping.uid, ping.gid), (1000, 100));
        let attrs = crate::attrs::read_attrs_block(&s, &ping.attrs.unwrap()).unwrap();
        assert_eq!(attrs.xattrs.len(), 3);
        let null = rebuilt.lookup(b"/dev/null").unwrap();
        assert_eq!(null.kind, EntryKind::Device);
        assert_eq!(
            crate::attrs::read_attrs_block(&s, &null.attrs.unwrap())
                .unwrap()
                .device,
            Some((1, 3))
        );
        assert_eq!(rebuilt.lookup(b"/run/fifo").unwrap().kind, EntryKind::Fifo);
        assert_eq!(
            rebuilt.lookup(b"/run/sock").unwrap().kind,
            EntryKind::Socket
        );
        // special files carry ZERO_HASH but are NOT skipped (skip rule is Blob/Symlink only)
        let mut n = 0;
        rebuilt.for_each_including_deleted(&mut |_, _| n += 1);
        assert_eq!(n, 8);
    }

    #[test]
    fn v1_writer_rejects_v2_only_kinds_before_writing() {
        let (_d, s) = tmp();
        for kind in [EntryKind::Device, EntryKind::Fifo, EntryKind::Socket] {
            let wt = WorkingTree::new();
            wt.set_base(Default::default());
            wt.upsert(
                b"/special",
                Entry {
                    kind,
                    hash: ZERO_HASH,
                    mode: 0,
                    uid: 0,
                    gid: 0,
                    attrs: None,
                },
            );
            let mut written = Vec::new();
            let err = serialize_working_tree_v1(&wt, &s, &mut written, None)
                .expect_err("v1 must reject v2-only entry kinds");
            assert!(err.to_string().contains("v2-only entry kind"));
            assert!(written.is_empty());
            assert!(s.pending_snapshot().is_empty());
        }
    }

    #[test]
    fn v2_determinism_insertion_order_independent() {
        // Test 4: same logical tree, two insertion orders -> same hash.
        let (_d, s) = tmp();
        let mk = |order: &[&[u8]]| {
            let wt = WorkingTree::new();
            wt.set_base(Default::default());
            for p in order {
                wt.upsert(p, blob2(None));
            }
            let mut w = Vec::new();
            serialize_working_tree_v2(&wt, &s, &mut w, None).unwrap()
        };
        assert_eq!(
            mk(&[b"/a", b"/b", b"/c", b"/d"]),
            mk(&[b"/d", b"/c", b"/b", b"/a"]),
        );
    }

    #[test]
    fn mutation_changes_root_hash_and_unchanged_tree_reserializes_identically() {
        // Phase 2 exit criterion 6: no field is excluded from the hash.
        let (_d, s) = tmp();
        let base = |mode: u32, uid: u32, attrs: Option<Hash>| {
            let wt = WorkingTree::new();
            wt.set_base(Default::default());
            wt.upsert(
                b"/f",
                Entry {
                    kind: EntryKind::Blob,
                    hash: object_hash(b"blob", b"c"),
                    mode,
                    uid,
                    gid: 0,
                    attrs,
                },
            );
            wt
        };
        let root_of = |wt: &WorkingTree| {
            let mut w = Vec::new();
            serialize_working_tree_v2(wt, &s, &mut w, None).unwrap()
        };
        let r0 = root_of(&base(0o100644, 0, None));
        assert_eq!(
            r0,
            root_of(&base(0o100644, 0, None)),
            "unchanged tree, same hash"
        );
        assert_ne!(r0, root_of(&base(0o100755, 0, None)), "mode is hashed");
        assert_ne!(r0, root_of(&base(0o100644, 1, None)), "uid is hashed");
        let ah = write_attrs_block(
            &s,
            &crate::attrs::AttrsBlock {
                xattrs: vec![(b"user.x".to_vec(), b"y".to_vec())],
                device: None,
                inode_id: None,
            },
        )
        .unwrap();
        assert_ne!(
            r0,
            root_of(&base(0o100644, 0, Some(ah))),
            "attrs are hashed"
        );
        // content mutation
        let wt = base(0o100644, 0, None);
        wt.upsert(
            b"/f",
            Entry {
                kind: EntryKind::Blob,
                hash: object_hash(b"blob", b"different"),
                mode: 0o100644,
                uid: 0,
                gid: 0,
                attrs: None,
            },
        );
        assert_ne!(r0, root_of(&wt), "content is hashed");
    }

    #[test]
    fn v1_reader_untouched_and_v2_magic_dispatch() {        // v1 bodies still read (migration: read both, write v2)
        let kids = vec![(b"a".to_vec(), blob(0o100644))];
        let v1_body = serialize_tree_v1(&kids);
        let entries = deserialize_tree_entries(&v1_body).unwrap();
        assert_eq!(entries.len(), 1);
        // a v2 body dispatches to the v2 reader
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        wt.upsert(b"/f", blob2(None));
        let mut w = Vec::new();
        let root = serialize_working_tree_v2(&wt, &s, &mut w, None).unwrap();
        let body = s.read_tree(&root).unwrap();
        assert_eq!(deserialize_tree_entries(&body).unwrap().len(), 1);
    }

    /// p111: the incremental commit's root-hash oracle. Random mutation
    /// rounds over a seeded tree; after each round the incremental v2
    /// serialize (reuse engaged) must produce the SAME root hash as a full
    /// walk (a clone_without_reuse arm) — tombstones, renames (file and
    /// dir), attr churn, and create/modify/delete all included.
    #[test]
    fn p111_incremental_commit_matches_full_serialize() {
        let (_d, s) = tmp();
        let mut rng = 0x9e3779b97f4a7c15u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let file_entry = |i: u64| Entry {
            kind: EntryKind::Blob,
            hash: object_hash(b"blob", &i.to_le_bytes()),
            mode: 0o100644,
            uid: (i % 5) as u32,
            gid: 0,
            attrs: None,
        };
        // Seed: ~40 dirs, ~300 files over 3 depth levels.
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        let mut dirs: Vec<Vec<u8>> = vec![b"/".to_vec()];
        let mut files: Vec<Vec<u8>> = Vec::new();
        for i in 0..40u64 {
            let parent = &dirs[(i as usize) % dirs.len()].clone();
            let d = if parent == b"/" {
                format!("/d{i}").into_bytes()
            } else {
                [parent.as_slice(), b"/d".as_slice(), i.to_string().as_bytes()].concat()
            };
            wt.upsert(&d, tree_e());
            dirs.push(d);
        }
        for i in 0..300u64 {
            let d = &dirs[(i as usize) % dirs.len()];
            let f = [d.as_slice(), b"/f".as_slice(), i.to_string().as_bytes()].concat();
            wt.upsert(&f, file_entry(i));
            files.push(f);
        }
        let mut w = Vec::new();
        let root0 = serialize_working_tree_v2(&wt, &s, &mut w, None).unwrap();

        // Reuse engagement check: a no-op commit writes NOTHING.
        let mut wnoop = Vec::new();
        let root_noop = serialize_working_tree_v2(&wt, &s, &mut wnoop, None).unwrap();
        assert_eq!(root_noop, root0, "no-op commit keeps the root");
        assert_eq!(wnoop.len(), 0, "no-op commit reuses every dir (0 tree writes)");

        for round in 0..200u64 {

            let n = 20 + next() % 30;
            for _ in 0..n {
                let pick = |v: &Vec<Vec<u8>>, r: u64| v[(r as usize) % v.len()].clone();
                match next() % 7 {
                    0 => {
                        // create a file in a random dir
                        let d = pick(&dirs, next());
                        let i = next();
                        let f = [d.as_slice(), b"/n".as_slice(), i.to_string().as_bytes()].concat();
                        wt.upsert(&f, file_entry(i));
                        files.push(f);
                    }
                    1 => {
                        // modify a random file (new content hash)
                        let f = pick(&files, next());
                        wt.upsert(&f, file_entry(next()));
                    }
                    2 => {
                        // delete (tombstone / delta erase)
                        let f = pick(&files, next());
                        wt.remove(&f);
                    }
                    3 => {
                        // rename a file
                        let f = pick(&files, next());
                        let d = pick(&dirs, next());
                        let t = [d.as_slice(), b"/r".as_slice(), next().to_string().as_bytes()].concat();
                        wt.rename_entry(&f, &t);
                        files.push(t);
                    }
                    4 => {
                        // rename a dir (never onto a descendant of itself)
                        let from = pick(&dirs, next());
                        if from == b"/" {
                            continue;
                        }
                        let parent = pick(&dirs, next());
                        if parent.starts_with(&from[..]) {
                            continue;
                        }
                        let to = [parent.as_slice(), b"/rd".as_slice(), next().to_string().as_bytes()].concat();
                        wt.rename_dir(&from, &to);
                        dirs.push(to);
                    }
                    5 => {
                        // mkdir a fresh dir
                        let d = pick(&dirs, next());
                        let nd = [d.as_slice(), b"/m".as_slice(), next().to_string().as_bytes()].concat();
                        wt.upsert(&nd, tree_e());
                        dirs.push(nd);
                    }
                    _ => {
                        // attr churn on a dir (mode change, same content)
                        let d = pick(&dirs, next());
                        let mut e = tree_e();
                        e.mode = 0o40700 + (next() % 8) as u32;
                        wt.upsert(&d, e);
                    }
                }
                if next() % 8 == 7 {
                    // p111 regression pin for the update_link_group direct-
                    // delta arm (it once bypassed the dirty marking — the
                    // DAX-ingest path's stale root came from exactly this).
                    let f = pick(&files, next());
                    let _ = crate::working_tree::update_link_group(
                        &wt,
                        &s,
                        &f,
                        object_hash(b"blob", &next().to_le_bytes()),
                    );
                }
            }
            let mut w1 = Vec::new();
            let inc = serialize_working_tree_v2(&wt, &s, &mut w1, None).unwrap();
            let oracle = wt.clone_without_reuse();
            let mut w2 = Vec::new();
            let full = serialize_working_tree_v2(&oracle, &s, &mut w2, None).unwrap();
            assert_eq!(inc, full, "round {round}: incremental root diverged from full walk");
        }
    }

    /// p111 sizing bench (NOT a correctness test — run
    /// `cargo test -p agentvfs --release p111_bench -- --ignored --nocapture`):
    /// a 100k-entry tree, then a 1%-dirty commit; the incremental leg should
    /// drop the serialize's encode/hash/probe work by ~the clean fraction.
    #[test]
    #[ignore]
    fn p111_bench_incremental_serialize() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        let file_entry = |i: u64| Entry {
            kind: EntryKind::Blob,
            hash: object_hash(b"blob", &i.to_le_bytes()),
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        };
        let ndirs = 2000u64;
        let nfiles = 100_000u64;
        for i in 0..ndirs {
            let d = format!("/d{i}").into_bytes();
            wt.upsert(&d, tree_e());
        }
        for i in 0..nfiles {
            let f = format!("/d{}/f{i}", i % ndirs).into_bytes();
            wt.upsert(&f, file_entry(i));
        }
        let mut w = Vec::new();
        let t0 = std::time::Instant::now();
        let r0 = serialize_working_tree_v2(&wt, &s, &mut w, None).unwrap();
        println!("initial serialize ({} dirs + {} files): {:.1} ms ({} trees)",
            ndirs, nfiles, t0.elapsed().as_secs_f64() * 1e3, w.len());

        // 1% dirty: modify 1000 files concentrated in 50 dirs (1000 of
        // 100k files; 50 of 2000 dirs — the shape reuse is for).
        for i in 0..1000u64 {
            let f = format!("/d{}/f{}", i % 50, i * 97).into_bytes();
            wt.upsert(&f, file_entry(u64::MAX - i));
        }
        let mut w1 = Vec::new();
        let t1 = std::time::Instant::now();
        let r1 = serialize_working_tree_v2(&wt, &s, &mut w1, None).unwrap();
        println!("incremental (1% dirty): {:.1} ms ({} trees written)",
            t1.elapsed().as_secs_f64() * 1e3, w1.len());
        assert_ne!(r0, r1);
        let oracle = wt.clone_without_reuse();
        let mut w2 = Vec::new();
        let t2 = std::time::Instant::now();
        let r1f = serialize_working_tree_v2(&oracle, &s, &mut w2, None).unwrap();
        println!("full-walk control: {:.1} ms ({} trees written)",
            t2.elapsed().as_secs_f64() * 1e3, w2.len());
        assert_eq!(r1, r1f);
    }
}
