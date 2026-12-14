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

/// p115: the skip rule as a single predicate — never-materialized
/// Blob/Symlink entries are dropped before encoding; tombstones and the
/// special kinds (Device/Fifo/Socket, which carry ZERO_HASH legitimately)
/// pass through. tree_serialize.cpp:73-77. Shared by the full walk's
/// bucket step and the p115 incremental extraction/encode so the rule
/// cannot drift between the two paths.
pub(crate) fn entry_is_skipped(e: &Entry) -> bool {
    (e.kind == EntryKind::Blob || e.kind == EntryKind::Symlink) && e.hash == ZERO_HASH
}

/// p115: the vpath of `dir`'s child named `name` — the same join the full
/// walk's patch/reuse loops inline (`"/" + name` under the root, else
/// `dir + "/" + name`).
fn child_vpath(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = if dir == b"/" {
        b"/".to_vec()
    } else {
        let mut p = dir.to_vec();
        p.push(b'/');
        p
    };
    p.extend_from_slice(name);
    p
}

/// p115: whether `path`'s cache entry is dead by this run's prune list —
/// the patch loop's stand-in for the full walk's bucket-less dir_hashes
/// miss (`Key` matches exactly; `Prefix` matches the key and anything under
/// it, mirroring `note_serialized_incremental`'s removal).
fn prune_contains(prune: &[crate::working_tree::CachePrune], path: &[u8]) -> bool {
    prune.iter().any(|p| match p {
        crate::working_tree::CachePrune::Key(k) => k.as_slice() == path,
        crate::working_tree::CachePrune::Prefix(p) => {
            path == p.as_slice()
                || (path.len() > p.len()
                    && path.starts_with(p.as_slice())
                    && path.get(p.len()) == Some(&b'/'))
        }
    })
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
    wt.materialize_base()?;
    // p115 (incremental commit stage 2): the primary v2 path — extract only
    // the dirty dirs and their ancestor chain and re-encode those,
    // O(dirty) instead of the O(tree) snapshot walk below. Taken when:
    // version is v2, the caller passed no `referenced_leaf_hashes` (the
    // incremental extraction never buckets the whole tree, so it cannot
    // collect leaf hashes; production callers all pass None — vfs.rs
    // checkpoint/rollback — only tests pass Some), and reuse is available
    // (cache installed and the AGENTVFS_INCREMENTAL_COMMIT kill switch
    // off — otherwise `serialize_dirs_context` yields None and we fall
    // through to the byte-identical full walk).
    if matches!(version, Version::V2) && referenced_leaf_hashes.is_none() {
        if let Some(ctx) = wt.serialize_dirs_context() {
            if ctx.dirty.is_empty() {
                // No mutations since the last successful serialize: the
                // no-op commit reuses the cached root and writes NOTHING
                // (pinned by the p111 oracle: `wnoop.len() == 0`). If the
                // cache lacks "/" (the empty-tree edge: a non-serializable
                // root is never recorded), fall through to the full walk,
                // which writes today's explicit empty root — the swapped
                // set is empty, so re-taking it loses nothing.
                if let Some(root) = ctx.cache.get(b"/".as_slice()) {
                    return Ok(*root);
                }
            } else {
                return serialize_from_dirs(wt, store, ctx, written_hashes, version);
            }
        }
    }

    // Single locked snapshot of the merged tree (Phase 4 checkpoint
    // atomicity): both passes below read only this snapshot, never the tree
    // again. p111: the v2 walk takes the snapshot through
    // `serialize_context` — one lock hold that also swaps out the dirty set
    // and clones the last run's dir→hash cache, so a mutation can never
    // land in the snapshot without its dirty mark riding along. p115: this
    // is the fallback (v1, kill switch, no cache, referenced_leaf_hashes).
    let (snapshot, reuse) = match version {
        Version::V2 => wt.serialize_context(),
        Version::V1 => {
            let mut snapshot: Vec<(Vec<u8>, Entry)> = Vec::new();
            wt.try_for_each_including_deleted(&mut |p, e| snapshot.push((p.to_vec(), *e)))?;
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
        if entry_is_skipped(entry) {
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

/// p115: the incremental encode — the lock-free half of the primary v2
/// path. The extraction happened in `WorkingTree::serialize_dirs_context`
/// under one lock hold; everything here reads only that context and the
/// Arc'd reuse cache.
///
/// Parity contract with the full walk (`serialize_from_snapshot`): for
/// identical tree content the ROOT HASH is identical, by construction —
///   * candidate dirs are processed deepest-first and each body comes from
///     the same `Version::encode` the full walk uses, with Tree-kind
///     children patched from this run's fresh results, else the reuse
///     cache (clean dirs keep their last serialize's hash: unchanged
///     content encodes to unchanged body bytes), else — a well-formed
///     child dir that is neither — a freshly written empty tree (by the
///     dirty-marking invariant such a child is brand-new and empty, which
///     the full walk encodes as exactly the empty tree); a pruned child or
///     one whose raw path differs from the walk's patch join (malformed)
///     has no walk-side hash either, so its entry hash is left untouched,
///     matching the walk's bucket-less patch miss;
///   * the skip rule runs through the same `entry_is_skipped` predicate at
///     the same stage (before encoding), tombstones are encoded, and the
///     u16 name-length validation error is mirrored verbatim;
///   * a non-serializable candidate is not encoded (the walk has no bucket
///     for it) and its stale cache key is pruned;
///   * a non-serializable ROOT mirrors the walk's empty-root tail: encode
///     and write an explicit empty root.
///
/// `written_hashes` naturally collects fewer objects than the full walk
/// (clean dirs are neither re-encoded nor re-probed).
///
/// Cache/failure contract: on success `note_serialized_incremental` folds
/// the fresh hashes and the prune list into the reuse cache; on ANY error
/// the swapped-out dirty set goes back via `note_serialize_failed` — the
/// same contract as the full walk's tail in `serialize_working_tree_impl`.
fn serialize_from_dirs(
    wt: &WorkingTree,
    store: &ObjectStore,
    ctx: crate::working_tree::SerializeDirsContext,
    written_hashes: &mut Vec<Hash>,
    version: Version,
) -> Result<Hash> {
    let out = serialize_dirs_encode(store, &ctx, written_hashes, version);
    match out {
        Ok((root, fresh, prune)) => {
            wt.note_serialized_incremental(&ctx.cache, fresh, prune);
            Ok(root)
        }
        Err(e) => {
            wt.note_serialize_failed(ctx.dirty);
            Err(e)
        }
    }
}

/// The encode outcome: the root hash, this run's fresh dir→hash map (every
/// encoded candidate) and the prune list (every cache key this run made
/// unreachable, exact-key or whole-prefix — see `CachePrune`).
type DirsEncodeOut = (
    Hash,
    std::collections::BTreeMap<Vec<u8>, Hash>,
    Vec<crate::working_tree::CachePrune>,
);

/// The pure encode half of `serialize_from_dirs` (split so the cache/failure
/// contract lives in one place). Returns the root hash, this run's fresh
/// dir→hash map (every encoded candidate) and the prune list (every cache
/// key this run made unreachable, exact-key or whole-prefix — see
/// `CachePrune`).
fn serialize_dirs_encode(
    store: &ObjectStore,
    ctx: &crate::working_tree::SerializeDirsContext,
    written_hashes: &mut Vec<Hash>,
    version: Version,
) -> Result<DirsEncodeOut> {
    // Deepest-first, same ordering argument as the full walk: dirs of equal
    // byte length can never be in an ancestor relation, so the unstable
    // sort cannot lift an ancestor above its descendant and every candidate
    // Tree child is already in `fresh` when its parent is encoded.
    let mut order: Vec<&Vec<u8>> = ctx.candidates.keys().collect();
    order.sort_by_key(|p| std::cmp::Reverse(p.len()));

    let mut fresh: std::collections::BTreeMap<Vec<u8>, Hash> = std::collections::BTreeMap::new();
    let mut prune: Vec<crate::working_tree::CachePrune> = Vec::new();

    for dir in order {
        let Some(ex) = ctx.candidates.get(dir) else {
            continue; // unreachable: `order` is built from these very keys
        };
        // Child candidate dirs were processed above (deeper-first), so by
        // the time `dir` is encoded, `prune` already carries every prune
        // decision its children made — the patch loop below needs that to
        // mirror the walk's bucket-less patch misses.
        prune.extend(ex.prune_prefixes.iter().cloned());
        if !ex.serializable {
            continue;
        }
        // Apply the skip rule exactly where the full walk applies it (at
        // bucket time): dropped entries never reach the encoder.
        let mut children: Vec<(Vec<u8>, Entry)> = ex
            .children
            .iter()
            .filter(|(_, e)| !entry_is_skipped(e))
            .cloned()
            .collect();
        // Same validation, same message as the full walk's per-dir pass.
        for (name, _e) in children.iter() {
            if name.len() > u16::MAX as usize {
                return Err(CasError::InvalidInput(format!(
                    "entry name length {} exceeds u16 maximum in directory {}",
                    name.len(),
                    String::from_utf8_lossy(dir)
                )));
            }
        }
        // Patch each Tree-kind child's hash (the walk's :117-125).
        for (name, entry) in children.iter_mut() {
            if entry.kind != EntryKind::Tree {
                continue;
            }
            let child_path = child_vpath(dir, name);
            if let Some(h) = fresh.get(&child_path) {
                entry.hash = *h;
                continue;
            }
            if prune_contains(&prune, &child_path) {
                // The child dir was pruned this run (no bucket on either
                // path): the full walk's dir_hashes lookup misses and leaves
                // the entry's hash as the tree carries it — parity means we
                // leave it untouched too.
                continue;
            }
            if let Some(h) = ctx.cache.get(&child_path) {
                entry.hash = *h;
                continue;
            }
            if ex.malformed_children.contains(name) {
                // Malformed raw path (≠ the join): the walk's dir_hashes
                // lookup at the join can never hit for this child's own
                // bucket, so it leaves the hash as the tree carries it —
                // parity means no fallback either. (Should the join path be
                // an independent dir of its own, it is in `fresh`/`cache`
                // above and both paths patch identically.)
                continue;
            }
            // Neither fresh nor cached nor pruned: a brand-new empty dir.
            // By the dirty-marking invariant it has no serializable content
            // (any child entry would have marked it dirty, making it a
            // candidate with a fresh hash), so the full walk encodes
            // exactly the empty tree for it — produce that hash.
            let body = version.encode(&[]);
            let h = store.write_tree(&body)?;
            written_hashes.push(h);
            entry.hash = h;
        }
        let body = version.encode(&children);
        let h = store.write_tree(&body)?;
        written_hashes.push(h);
        fresh.insert(dir.clone(), h);
    }

    // Root: "/" is in the candidate set whenever the dirty set is
    // non-empty. Encoded → its fresh hash; non-serializable (the empty-tree
    // edge: no top-level entries and no Tree entry at "/") → mirror the
    // full walk's empty-root tail (:145-157).
    if let Some(root) = fresh.get(b"/".as_slice()) {
        return Ok((*root, fresh, prune));
    }
    let body = version.encode(&[]);
    let root = store.write_tree(&body)?;
    written_hashes.push(root);
    Ok((root, fresh, prune))
}

/// Rebuilds a `WorkingTree` from a serialized root tree via explicit-stack
/// DFS. On success publishes the rebuilt map via `wt.set_base_with_reuse`
/// (authoritative base, empty delta, and — for an all-v2 tree — the DFS's
/// dir→hash map reborn as the commit reuse cache); on ANY failure returns
/// `Err` with `wt` untouched.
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
    let (scratch, dir_hashes) = build_base_map(root, store)?;
    // Publish only on full success (:216). On any error path above we return
    // without touching `wt`, so a rebuild failure leaves it pristine.
    wt.set_base_with_reuse(root, scratch, dir_hashes);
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
    wt.set_base_locked_with_reuse(root, || build_base_map(root, store))
}

pub(crate) fn rebase_working_tree_locked(
    root: &Hash,
    store: &ObjectStore,
    wt: &WorkingTree,
) -> Result<()> {
    wt.rebase_locked(root, || build_base_map(root, store))
}

pub(crate) fn rebuild_working_tree_locked_checked(
    root: &Hash,
    store: &ObjectStore,
    wt: &WorkingTree,
    check: impl FnOnce(std::collections::BTreeMap<Vec<u8>, Entry>) -> Result<()>,
) -> Result<()> {
    wt.set_base_locked_with_reuse_checked(root, || build_base_map(root, store), check)
}

/// One tree object read: the raw body (the v2 reuse gate's magic check reads
/// it) plus its parsed name-sorted entries.
pub(crate) type LoadedTree = (Vec<u8>, Vec<(Vec<u8>, Entry)>);

/// One tree object read + parse, with the rebuild's verbatim error mapping:
/// a pack-backend miss propagates `Missing` directly (its index is the
/// truth; stat-ing data.pack would misreport "unreadable"), the directory
/// backend's absence is classified by stat-ing the object path, and a
/// present-but-unparsable body is `Corrupt`. Returns the raw body alongside
/// the entries — the rebuild's v2 reuse gate reads the magic off it.
pub(crate) fn load_tree_entries(store: &ObjectStore, hash: &Hash) -> Result<LoadedTree> {
    let body = match store.read_tree(hash) {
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
            let hex = hash_to_hex(hash);
            let path = store.object_path(hash);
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
    let entries = deserialize_tree_entries(&body).map_err(|_| {
        let hex = hash_to_hex(hash);
        CasError::Corrupt(format!("corrupt tree object: {hex}"))
    })?;
    Ok((body, entries))
}

/// The scratch build half of `rebuild_working_tree`: DFS from `root`
/// accumulating every entry (including Deleted tombstones) into a fresh
/// base map. Pure store reads; no WorkingTree access.
///
/// The same single DFS also collects dir vpath → tree-object hash for every
/// directory the descent actually reaches (`"/"` → root included) — the
/// reborn reuse cache for the next v2 commit. Any tree body without the
/// `AVT2` magic voids the map (`None`, still walking for the entries): a v1
/// body re-encodes to different bytes under the v2 serializer, so its hashes
/// are not serializer-comparable and the next commit must take today's
/// cache-less full walk. Only descended dirs are recorded — an unreachable
/// path never becomes a cache key.
fn build_base_map(root: &Hash, store: &ObjectStore) -> Result<crate::working_tree::RebuiltBase> {
    let mut scratch: std::collections::BTreeMap<Vec<u8>, Entry> = std::collections::BTreeMap::new();
    let mut dir_hashes: Option<std::collections::BTreeMap<Vec<u8>, Hash>> =
        Some(std::collections::BTreeMap::new());

    struct DirWork {
        hash: Hash,
        prefix: Vec<u8>,
    }
    let mut stack: Vec<DirWork> = vec![DirWork {
        hash: *root,
        prefix: b"/".to_vec(),
    }];

    while let Some(work) = stack.pop() {
        let (body, entries) = load_tree_entries(store, &work.hash)?;

        if let Some(seen) = dir_hashes.as_mut() {
            if body.first_chunk::<4>() == Some(b"AVT2") {
                seen.insert(work.prefix.clone(), work.hash);
            } else {
                dir_hashes = None;
            }
        }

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

    Ok((scratch, dir_hashes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attrs::write_attrs_block;
    use crate::hash::{object_hash, Hash, ZERO_HASH};
    use crate::object_store::ObjectStore;
    use crate::working_tree::{Entry, EntryKind, WorkingTree};

    fn tmp() -> (tempfile::TempDir, ObjectStore) {
        let d = tempfile::tempdir().expect("tempdir");
        let s = ObjectStore::new(d.path());
        s.init_layout().expect("s.init_layout");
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
        let root = serialize_working_tree_v1(&wt, &s, &mut written, None)
            .expect("serialize_working_tree_v1");
        let body = s.read_tree(&root).expect("s.read_tree");
        let entries = deserialize_tree_entries(&body).expect("deserialize_tree_entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries.first().expect("one entry").0, b"real");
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
        let root = serialize_working_tree_v1(&wt, &s, &mut written, None)
            .expect("serialize_working_tree_v1");
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).expect("rebuild_working_tree");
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
        let root = serialize_working_tree_v1(&wt, &s, &mut written, Some(&mut leaves))
            .expect("serialize_working_tree_v1");
        assert!(!root.is_zero());
        assert!(leaves.contains(&object_hash(b"blob", b"busybox")));
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).expect("rebuild_working_tree");
        assert_eq!(
            rebuilt
                .lookup(b"/etc/hostname")
                .expect("rebuilt.lookup")
                .mode,
            0o100644
        );
        assert_eq!(
            rebuilt.lookup(b"/bin/sh").expect("rebuilt.lookup").kind,
            EntryKind::Symlink
        );
        // re-serialize the rebuilt tree: same root hash (fixpoint)
        let mut written2 = Vec::new();
        let root2 = serialize_working_tree_v1(&rebuilt, &s, &mut written2, None)
            .expect("serialize_working_tree_v1");
        assert_eq!(root, root2);
    }

    #[test]
    fn missing_unreadable_corrupt_distinction_is_verbatim() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        // missing: no such object at all
        let gone = object_hash(b"tree", b"never-written");
        let err = rebuild_working_tree(&gone, &s, &wt).expect_err("rebuild_working_tree");
        assert!(
            err.to_string().starts_with("tree object missing: "),
            "{}",
            err
        );
        // corrupt: object exists, body claims 5 entries but carries no data
        let bad = s.write_tree(&5u32.to_le_bytes()).expect("s.write_tree");
        let err2 = rebuild_working_tree(&bad, &s, &wt).expect_err("rebuild_working_tree");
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
        std::fs::write(
            dir.path().join("objects").join(&hex[..2]),
            b"not a directory",
        )
        .expect("write");

        let err = rebuild_working_tree(&hash, &s, &wt).expect_err("rebuild_working_tree");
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
        *badkind.get_mut(idx).expect("idx inside the header") = 99;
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
        let root = serialize_working_tree_v1(&wt, &s, &mut written, None)
            .expect("serialize_working_tree_v1");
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
        .expect("write_attrs_block");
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
        .expect("write_attrs_block");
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
                    .expect("write_attrs_block"),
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
        let root = serialize_working_tree_v2(&wt, &s, &mut written, None)
            .expect("serialize_working_tree_v2");
        // magic + version at the head of the root tree object
        let body = s.read_tree(&root).expect("s.read_tree");
        assert_eq!(body.get(0..4).expect("tree magic"), b"AVT2");
        let version: [u8; 4] = body
            .get(4..8)
            .expect("version field")
            .try_into()
            .expect("4-byte version");
        assert_eq!(u32::from_le_bytes(version), 2);
        // rebuild and compare entry-for-entry
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).expect("rebuild_working_tree");
        let ping = rebuilt.lookup(b"/bin/ping").expect("rebuilt.lookup");
        assert_eq!((ping.uid, ping.gid), (1000, 100));
        let attrs = crate::attrs::read_attrs_block(&s, &ping.attrs.expect("ping.attrs"))
            .expect("read_attrs_block");
        assert_eq!(attrs.xattrs.len(), 3);
        let null = rebuilt.lookup(b"/dev/null").expect("rebuilt.lookup");
        assert_eq!(null.kind, EntryKind::Device);
        assert_eq!(
            crate::attrs::read_attrs_block(&s, &null.attrs.expect("null.attrs"))
                .expect("read_attrs_block")
                .device,
            Some((1, 3))
        );
        assert_eq!(
            rebuilt.lookup(b"/run/fifo").expect("rebuilt.lookup").kind,
            EntryKind::Fifo
        );
        assert_eq!(
            rebuilt.lookup(b"/run/sock").expect("rebuilt.lookup").kind,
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
            serialize_working_tree_v2(&wt, &s, &mut w, None).expect("serialize_working_tree_v2")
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
            serialize_working_tree_v2(wt, &s, &mut w, None).expect("serialize_working_tree_v2")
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
        .expect("write_attrs_block");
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
    fn v1_reader_untouched_and_v2_magic_dispatch() {
        // v1 bodies still read (migration: read both, write v2)
        let kids = vec![(b"a".to_vec(), blob(0o100644))];
        let v1_body = serialize_tree_v1(&kids);
        let entries = deserialize_tree_entries(&v1_body).expect("deserialize_tree_entries");
        assert_eq!(entries.len(), 1);
        // a v2 body dispatches to the v2 reader
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        wt.upsert(b"/f", blob2(None));
        let mut w = Vec::new();
        let root =
            serialize_working_tree_v2(&wt, &s, &mut w, None).expect("serialize_working_tree_v2");
        let body = s.read_tree(&root).expect("s.read_tree");
        assert_eq!(
            deserialize_tree_entries(&body)
                .expect("deserialize_tree_entries")
                .len(),
            1
        );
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
            let parent = dirs
                .get((i as usize) % dirs.len())
                .expect("modulo keeps it in bounds")
                .clone();
            let d = if parent == b"/" {
                format!("/d{i}").into_bytes()
            } else {
                [
                    parent.as_slice(),
                    b"/d".as_slice(),
                    i.to_string().as_bytes(),
                ]
                .concat()
            };
            wt.upsert(&d, tree_e());
            dirs.push(d);
        }
        for i in 0..300u64 {
            let d = dirs
                .get((i as usize) % dirs.len())
                .expect("modulo keeps it in bounds");
            let f = [d.as_slice(), b"/f".as_slice(), i.to_string().as_bytes()].concat();
            wt.upsert(&f, file_entry(i));
            files.push(f);
        }
        let mut w = Vec::new();
        let root0 =
            serialize_working_tree_v2(&wt, &s, &mut w, None).expect("serialize_working_tree_v2");

        // Reuse engagement check: a no-op commit writes NOTHING.
        let mut wnoop = Vec::new();
        let root_noop = serialize_working_tree_v2(&wt, &s, &mut wnoop, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(root_noop, root0, "no-op commit keeps the root");
        assert_eq!(
            wnoop.len(),
            0,
            "no-op commit reuses every dir (0 tree writes)"
        );

        for round in 0..200u64 {
            let n = 20 + next() % 30;
            for _ in 0..n {
                let pick = |v: &Vec<Vec<u8>>, r: u64| {
                    v.get((r as usize) % v.len())
                        .expect("modulo keeps it in bounds")
                        .clone()
                };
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
                        let t = [
                            d.as_slice(),
                            b"/r".as_slice(),
                            next().to_string().as_bytes(),
                        ]
                        .concat();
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
                        let to = [
                            parent.as_slice(),
                            b"/rd".as_slice(),
                            next().to_string().as_bytes(),
                        ]
                        .concat();
                        wt.rename_dir(&from, &to);
                        dirs.push(to);
                    }
                    5 => {
                        // mkdir a fresh dir
                        let d = pick(&dirs, next());
                        let nd = [
                            d.as_slice(),
                            b"/m".as_slice(),
                            next().to_string().as_bytes(),
                        ]
                        .concat();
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
            let inc = serialize_working_tree_v2(&wt, &s, &mut w1, None)
                .expect("serialize_working_tree_v2");
            let oracle = wt.clone_without_reuse();
            let mut w2 = Vec::new();
            let full = serialize_working_tree_v2(&oracle, &s, &mut w2, None)
                .expect("serialize_working_tree_v2");
            assert_eq!(
                inc, full,
                "round {round}: incremental root diverged from full walk"
            );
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
        let r0 =
            serialize_working_tree_v2(&wt, &s, &mut w, None).expect("serialize_working_tree_v2");
        println!(
            "initial serialize ({} dirs + {} files): {:.1} ms ({} trees)",
            ndirs,
            nfiles,
            t0.elapsed().as_secs_f64() * 1e3,
            w.len()
        );

        // 1% dirty: modify 1000 files concentrated in 50 dirs (1000 of
        // 100k files; 50 of 2000 dirs — the shape reuse is for).
        for i in 0..1000u64 {
            let f = format!("/d{}/f{}", i % 50, i * 97).into_bytes();
            wt.upsert(&f, file_entry(u64::MAX - i));
        }
        let mut w1 = Vec::new();
        let t1 = std::time::Instant::now();
        let r1 =
            serialize_working_tree_v2(&wt, &s, &mut w1, None).expect("serialize_working_tree_v2");
        println!(
            "incremental (1% dirty): {:.1} ms ({} trees written)",
            t1.elapsed().as_secs_f64() * 1e3,
            w1.len()
        );
        assert_ne!(r0, r1);
        let mut last = r1;
        for round in 0..4u64 {
            for i in 0..1000u64 {
                let f = format!("/d{}/f{}", i % 50, i * 97).into_bytes();
                wt.upsert(&f, file_entry(u64::MAX - (round + 1) * 10_000 - i));
            }
            let mut wr = Vec::new();
            let tr = std::time::Instant::now();
            last = serialize_working_tree_v2(&wt, &s, &mut wr, None)
                .expect("serialize_working_tree_v2");
            println!(
                "incremental warm {}: {:.1} ms ({} trees written)",
                round + 1,
                tr.elapsed().as_secs_f64() * 1e3,
                wr.len()
            );
        }
        let oracle = wt.clone_without_reuse();
        let mut w2 = Vec::new();
        let t2 = std::time::Instant::now();
        let r1f = serialize_working_tree_v2(&oracle, &s, &mut w2, None)
            .expect("serialize_working_tree_v2");
        println!(
            "full-walk control: {:.1} ms ({} trees written)",
            t2.elapsed().as_secs_f64() * 1e3,
            w2.len()
        );
        assert_eq!(last, r1f);
    }

    /// p115: renaming a subtree away must drop the vanished dir prefixes
    /// from the reuse cache (the full walk's wholesale `note_serialized`
    /// would drop them; the incremental update prunes them explicitly), and
    /// the incremental root must stay pinned to the full-walk oracle —
    /// through the rename AND through deleting the moved subtree outright
    /// (which empties the tree and exercises the explicit-empty-root tail).
    #[test]
    fn p115_commit_prunes_vanished_subtree_from_cache() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default()); // authoritative, empty: delta-only content erases on remove
        wt.upsert(b"/a", tree_e());
        wt.upsert(b"/a/f", blob(0o100644));
        wt.upsert(b"/a/sub", tree_e());
        wt.upsert(b"/a/sub/g", blob(0o100644));
        let mut w = Vec::new();
        let _root0 =
            serialize_working_tree_v2(&wt, &s, &mut w, None).expect("serialize_working_tree_v2");
        assert_eq!(w.len(), 3); // /a/sub, /a, /
        assert_eq!(
            wt.reuse_cache_keys(),
            vec![b"/".to_vec(), b"/a".to_vec(), b"/a/sub".to_vec()]
        );

        // Rename the whole subtree away: the /a prefix is dead (delta-only
        // content was erased, not tombstoned) and must leave the cache.
        wt.rename_dir(b"/a", b"/b");
        let mut w1 = Vec::new();
        let root1 =
            serialize_working_tree_v2(&wt, &s, &mut w1, None).expect("serialize_working_tree_v2");
        let oracle = wt.clone_without_reuse();
        let mut w2 = Vec::new();
        let root1f = serialize_working_tree_v2(&oracle, &s, &mut w2, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(
            root1, root1f,
            "rename: incremental root diverged from full walk"
        );
        assert_eq!(w1.len(), 3, "only /b/sub, /b and / are re-encoded");
        assert_eq!(
            wt.reuse_cache_keys(),
            vec![b"/".to_vec(), b"/b".to_vec(), b"/b/sub".to_vec()],
            "the vanished /a prefix must be pruned, the /b prefix installed"
        );

        // Delete the moved subtree outright: every dir goes (delta-only
        // content erases), so "/" is non-serializable and the explicit
        // empty root is written — on both paths.
        wt.remove(b"/b");
        wt.remove(b"/b/f");
        wt.remove(b"/b/sub");
        wt.remove(b"/b/sub/g");
        let mut w3 = Vec::new();
        let root2 =
            serialize_working_tree_v2(&wt, &s, &mut w3, None).expect("serialize_working_tree_v2");
        let oracle2 = wt.clone_without_reuse();
        let mut w4 = Vec::new();
        let root2f = serialize_working_tree_v2(&oracle2, &s, &mut w4, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(
            root2, root2f,
            "empty tree: incremental root diverged from full walk"
        );
        assert_eq!(w3.len(), 1, "only the explicit empty root is written");
        assert!(
            wt.reuse_cache_keys().is_empty(),
            "an emptied tree leaves no cache entries (the walk saw no dirs)"
        );
    }

    /// p115: a dir ENTRY deleted while its children stay — the tombstoned
    /// dir is still a bucket in the full walk (its children serialize under
    /// it as an orphan), and its cached hash must survive so a later
    /// re-create of the dir patches from the cache instead of degrading to
    /// an empty tree.
    #[test]
    fn p115_deleted_dir_entry_with_live_children_keeps_parity() {
        let (_d, s) = tmp();
        let mut base: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
        base.insert(b"/a".to_vec(), tree_e());
        base.insert(b"/a/f".to_vec(), blob(0o100644));
        let wt = WorkingTree::new();
        wt.set_base(base);
        let mut w = Vec::new();
        let root0 =
            serialize_working_tree_v2(&wt, &s, &mut w, None).expect("serialize_working_tree_v2");

        // Tombstone the dir entry only; /a/f stays in the tree.
        wt.remove(b"/a");
        let mut w1 = Vec::new();
        let root1 =
            serialize_working_tree_v2(&wt, &s, &mut w1, None).expect("serialize_working_tree_v2");
        let oracle = wt.clone_without_reuse();
        let mut w2 = Vec::new();
        let root1f = serialize_working_tree_v2(&oracle, &s, &mut w2, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(root1, root1f, "tombstoned dir with live child: parity");
        // The root body carries the /a tombstone; the /a bucket (with /a/f)
        // serialized as an orphan on both paths.
        let body = s.read_tree(&root1).expect("s.read_tree");
        let entries = deserialize_tree_entries(&body).expect("deserialize_tree_entries");
        assert_eq!(entries.len(), 1);
        let entry = entries.first().expect("one entry");
        assert_eq!(entry.0, b"a");
        assert_eq!(entry.1.kind, EntryKind::Deleted);
        assert!(
            wt.reuse_cache_keys().contains(&b"/a".to_vec()),
            "the /a cache entry has live content below it and must survive"
        );

        // Re-create the dir over the tombstone: the incremental patch must
        // resolve /a's hash from the cache (its content never changed),
        // matching the full walk and restoring the original root.
        wt.upsert(b"/a", tree_e());
        let mut w3 = Vec::new();
        let root2 =
            serialize_working_tree_v2(&wt, &s, &mut w3, None).expect("serialize_working_tree_v2");
        let oracle2 = wt.clone_without_reuse();
        let mut w4 = Vec::new();
        let root2f = serialize_working_tree_v2(&oracle2, &s, &mut w4, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(root2, root2f, "re-created dir: parity");
        assert_eq!(root2, root0, "re-create restores the original root");
    }

    /// p115: entries deep under paths with no Tree entries (/x/y/z with no
    /// /x or /x/y). The full walk buckets the orphan chain by parenthood
    /// alone (/x never appears — nothing lives at /x/y) and, with no
    /// top-level entries left, falls back to the explicit empty root; the
    /// incremental path must produce the same roots and the same cache
    /// shape through an orphan-chain re-serialize.
    #[test]
    fn p115_deep_orphan_chain_roots_match_full_walk() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        wt.upsert(b"/x/y/z", blob(0o100644));
        wt.upsert(b"/top", blob(0o100644));
        let mut w = Vec::new();
        let root0 =
            serialize_working_tree_v2(&wt, &s, &mut w, None).expect("serialize_working_tree_v2");
        // First commit = full walk (no cache yet): /x/y/z buckets under
        // /x/y, /top under /; /x itself is no entry's parent, so no /x key.
        assert_eq!(wt.reuse_cache_keys(), vec![b"/".to_vec(), b"/x/y".to_vec()]);

        // Remove the only top-level entry (erased: delta-only) — "/" loses
        // its bucket and the explicit empty root is written on both paths,
        // while the orphan chain's cache entries survive.
        wt.remove(b"/top");
        let mut w1 = Vec::new();
        let root1 =
            serialize_working_tree_v2(&wt, &s, &mut w1, None).expect("serialize_working_tree_v2");
        let oracle = wt.clone_without_reuse();
        let mut w2 = Vec::new();
        let root1f = serialize_working_tree_v2(&oracle, &s, &mut w2, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(root1, root1f, "empty root over orphan chain: parity");
        assert_ne!(
            root0, root1,
            "the root fell back to the explicit empty root"
        );
        assert_eq!(
            wt.reuse_cache_keys(),
            vec![b"/x/y".to_vec()],
            "only the orphan chain's bucket survives the emptied root"
        );

        // Mutate INSIDE the orphan chain: /x/y (and its ancestor chain)
        // become candidates and re-serialize; the root stays the explicit
        // empty root on both paths (still nothing at the top level).
        wt.upsert(b"/x/y/z2", blob(0o100644));
        let mut w3 = Vec::new();
        let root2 =
            serialize_working_tree_v2(&wt, &s, &mut w3, None).expect("serialize_working_tree_v2");
        let oracle2 = wt.clone_without_reuse();
        let mut w4 = Vec::new();
        let root2f = serialize_working_tree_v2(&oracle2, &s, &mut w4, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(root2, root2f, "orphan-chain re-serialize: parity");
        assert_eq!(root1, root2, "the root remains the explicit empty root");
        assert_eq!(
            wt.reuse_cache_keys(),
            vec![b"/x/y".to_vec()],
            "the non-serializable / and /x candidates prune only their own keys"
        );
    }

    /// The rebuild's reuse rebirth: the DFS-installed dir→hash map must equal
    /// the full serializer's cache for the same content, key for key and hash
    /// for hash — every dir the descent reached (tombstone buckets, empty-dir
    /// pass-2 buckets included), and only those.
    #[test]
    fn rebuild_reinstalls_reuse_cache_matching_full_serializer() {
        let (_d, s) = tmp();
        let ah = write_attrs_block(
            &s,
            &crate::attrs::AttrsBlock {
                xattrs: vec![(b"user.k".to_vec(), b"v".to_vec())],
                device: None,
                inode_id: None,
            },
        )
        .expect("write_attrs_block");
        let mut base: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
        base.insert(b"/d".to_vec(), tree_e());
        base.insert(b"/d/gone".to_vec(), blob(0o100644));
        let wt = WorkingTree::new();
        wt.set_base(base);
        wt.remove(b"/d/gone"); // in base -> tombstone rides the tree
        wt.upsert(b"/d/deep", tree_e());
        wt.upsert(b"/d/deep/f", blob2(Some(ah)));
        wt.upsert(b"/empty", tree_e()); // childless Tree: the pass-2 bucket
        wt.upsert(b"/top", blob(0o100644));

        let mut w = Vec::new();
        let root =
            serialize_working_tree_v2(&wt, &s, &mut w, None).expect("serialize_working_tree_v2");
        let full_cache = wt.reuse_cache_map().expect("full walk installs the cache");
        assert_eq!(
            full_cache.keys().map(Vec::as_slice).collect::<Vec<_>>(),
            vec![
                b"/".as_slice(),
                b"/d".as_slice(),
                b"/d/deep".as_slice(),
                b"/empty".as_slice()
            ]
        );

        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).expect("rebuild_working_tree");
        assert_eq!(
            rebuilt.reuse_cache_map(),
            Some(full_cache),
            "reborn keys/hashes must equal the full serializer's cache"
        );

        // and the reborn cache carries the no-op commit: same root, 0 writes
        let mut w2 = Vec::new();
        let root2 = serialize_working_tree_v2(&rebuilt, &s, &mut w2, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(root2, root);
        assert!(
            w2.is_empty(),
            "no-op commit on the reborn cache writes nothing"
        );
    }

    /// The empty-tree edge: the full walk's own cache never carries "/" (the
    /// explicit-empty-root tail records no dirs), but the rebuild read a real
    /// v2 body for the root, so its reborn cache does — and a zero-change
    /// commit after a rollback to an empty tree reuses that root instead of
    /// rewriting it.
    #[test]
    fn rebuild_empty_root_reborn_cache_reuses_root_on_noop_commit() {
        let (_d, s) = tmp();
        let wt = WorkingTree::new();
        wt.set_base(Default::default());
        let mut w = Vec::new();
        let root =
            serialize_working_tree_v2(&wt, &s, &mut w, None).expect("serialize_working_tree_v2");
        assert!(
            wt.reuse_cache_map().expect("wt.reuse_cache_map").is_empty(),
            "the full walk's empty-tree edge records no dirs"
        );

        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).expect("rebuild_working_tree");
        assert_eq!(
            rebuilt
                .reuse_cache_map()
                .expect("rebuilt.reuse_cache_map")
                .get(b"/".as_slice()),
            Some(&root),
            "the reborn cache carries / -> root for the empty tree"
        );
        let mut w2 = Vec::new();
        let root2 = serialize_working_tree_v2(&rebuilt, &s, &mut w2, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(root2, root);
        assert!(w2.is_empty());
    }

    /// The reborn cache under the p111 oracle: after a rebuild (what
    /// rollback/branch_select pay) the incremental commit must match the
    /// full-walk oracle — through the swap's re-planted "/" entry, a small
    /// change, a rename over the authoritative base (tombstone buckets
    /// survive below the moved-away dir), and the delta-only dir whose
    /// removal prunes its fresh key via the root candidate.
    #[test]
    fn rebuild_reuse_commits_match_full_walk_oracle() {
        let (_d, s) = tmp();
        let src = WorkingTree::new();
        src.set_base(Default::default());
        src.upsert(b"/a", tree_e());
        src.upsert(b"/a/f", blob(0o100644));
        src.upsert(b"/a/sub", tree_e());
        src.upsert(b"/a/sub/g", blob(0o100644));
        src.upsert(b"/top", blob2(None));
        let mut w0 = Vec::new();
        let root0 =
            serialize_working_tree_v2(&src, &s, &mut w0, None).expect("serialize_working_tree_v2");

        let wt = WorkingTree::new();
        rebuild_working_tree(&root0, &s, &wt).expect("rebuild_working_tree");

        // The swap tail's re-planted "/" entry rides the delta on the new
        // base; then the small change.
        wt.upsert(b"/", tree_e());
        wt.upsert(
            b"/a/f",
            Entry {
                hash: object_hash(b"blob", b"v2"),
                ..blob(0o100644)
            },
        );
        wt.upsert(b"/a/sub/new", blob(0o100644));
        wt.upsert(b"/top2", blob(0o100644));
        let mut w1 = Vec::new();
        let inc =
            serialize_working_tree_v2(&wt, &s, &mut w1, None).expect("serialize_working_tree_v2");
        let oracle = wt.clone_without_reuse();
        let mut w2 = Vec::new();
        let full = serialize_working_tree_v2(&oracle, &s, &mut w2, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(inc, full, "reborn-cache commit diverged from the full walk");

        // Rename a subtree away: the moved dir re-encodes at its new prefix
        // and the abandoned path survives as a tombstone bucket on both
        // paths (its entries are base content — removals keep whiteouts).
        wt.rename_dir(b"/a/sub", b"/moved");
        let mut w3 = Vec::new();
        let inc2 =
            serialize_working_tree_v2(&wt, &s, &mut w3, None).expect("serialize_working_tree_v2");
        let oracle2 = wt.clone_without_reuse();
        let mut w4 = Vec::new();
        let full2 = serialize_working_tree_v2(&oracle2, &s, &mut w4, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(inc2, full2, "rename over the rebuilt base diverged");
        let keys = wt.reuse_cache_keys();
        assert!(keys.contains(&b"/moved".to_vec()));
        assert!(
            keys.contains(&b"/a/sub".to_vec()),
            "the abandoned dir keeps its bucket: tombstones below it are content"
        );

        // A delta-only dir that commits as a candidate (its child-set
        // marked it) folds into the cache, and its later removal prunes
        // the key: nothing delta-only remains below it on either path.
        wt.upsert(b"/fresh", tree_e());
        wt.upsert(b"/fresh/g", blob(0o100644));
        let mut w5 = Vec::new();
        let _root_fresh =
            serialize_working_tree_v2(&wt, &s, &mut w5, None).expect("serialize_working_tree_v2");
        assert!(wt.reuse_cache_keys().contains(&b"/fresh".to_vec()));
        wt.remove(b"/fresh/g");
        wt.remove(b"/fresh"); // delta-only -> erased, no tombstone
        let mut w6 = Vec::new();
        let inc4 =
            serialize_working_tree_v2(&wt, &s, &mut w6, None).expect("serialize_working_tree_v2");
        let oracle4 = wt.clone_without_reuse();
        let mut w7 = Vec::new();
        let full4 = serialize_working_tree_v2(&oracle4, &s, &mut w7, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(inc4, full4, "post-prune commit diverged");
        assert!(
            !wt.reuse_cache_keys().contains(&b"/fresh".to_vec()),
            "the vanished delta-only dir must leave the cache"
        );
    }

    /// A tree with any non-v2 body (v1 root, or a v2 root over a v1 child)
    /// rebuilds its entries but installs NO reuse cache — v1 bodies re-encode
    /// to different bytes under the v2 serializer, so the next commit must
    /// take today's cache-less full rewrite to v2 (which mints the cache).
    #[test]
    fn rebuild_of_v1_bodies_installs_no_reuse() {
        let (_d, s) = tmp();
        let child_body = serialize_tree_v1(&[(b"f".to_vec(), blob(0o100644))]);
        let child = s.write_tree(&child_body).expect("s.write_tree");
        let kid = Entry {
            hash: child,
            ..tree_e()
        };

        let v1_root = s
            .write_tree(&serialize_tree_v1(&[(b"d".to_vec(), kid)]))
            .expect("write_tree");
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&v1_root, &s, &rebuilt).expect("rebuild_working_tree");
        assert!(
            rebuilt.lookup(b"/d/f").is_some(),
            "entries rebuild read-only fine"
        );
        assert!(
            rebuilt.reuse_cache_map().is_none(),
            "a v1 tree must not install the reuse cache"
        );
        // The next commit is the full rewrite to v2 (both dirs), and it
        // mints the cache for the commits after it.
        let mut w = Vec::new();
        let v2_root = serialize_working_tree_v2(&rebuilt, &s, &mut w, None)
            .expect("serialize_working_tree_v2");
        assert_eq!(w.len(), 2, "/ and /d rewritten in v2");
        assert_ne!(v2_root, v1_root, "v2 encoding differs from the v1 body");
        assert_eq!(rebuilt.reuse_cache_map().map(|m| m.len()), Some(2));

        // Mixed: a v2 root over a v1 child voids the cache the same way.
        let mixed_root = s
            .write_tree(&serialize_tree_v2(&[(b"d".to_vec(), kid)]))
            .expect("write_tree");
        let rebuilt2 = WorkingTree::new();
        rebuild_working_tree(&mixed_root, &s, &rebuilt2).expect("rebuild_working_tree");
        assert!(rebuilt2.reuse_cache_map().is_none());
    }

    // ---- base_root / merkle_snapshot (live-tree Merkle prep) ----

    /// The rebuild publishes the base's origin root atomically with the base
    /// and the reuse cache. merkle_snapshot hands out that root, the shared
    /// base Arc and a private delta copy under one lock; later mutations ride
    /// the delta while the root and the base Arc stand still.
    #[test]
    fn rebuild_publishes_base_root_and_merkle_snapshot_tracks_delta() {
        let (_d, s) = tmp();
        let src = WorkingTree::new();
        src.set_base(Default::default());
        src.upsert(b"/a", tree_e());
        src.upsert(b"/a/f", blob(0o100644));
        let mut w = Vec::new();
        let root =
            serialize_working_tree_v2(&src, &s, &mut w, None).expect("serialize_working_tree_v2");

        let wt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &wt).expect("rebuild_working_tree");
        let (snap_root, base, delta) = wt.merkle_snapshot().expect("rebuild sets the root");
        assert_eq!(snap_root, root);
        assert_eq!(base.len(), 2); // /a, /a/f
        assert!(delta.is_empty(), "the rebuild publishes an empty delta");

        wt.upsert(b"/a/g", blob(0o100644));
        wt.remove(b"/a/f");
        use std::sync::Arc;
        let (root2, base2, delta2) = wt.merkle_snapshot().expect("wt.merkle_snapshot");
        assert_eq!(root2, root, "mutations never move the root identity");
        assert!(Arc::ptr_eq(&base, &base2), "the base Arc is stable");
        assert_eq!(
            delta2.len(),
            2,
            "the upsert and the tombstone ride the delta"
        );
        assert_eq!(
            delta2.get(b"/a/g".as_slice()).expect("delta2.get").kind,
            EntryKind::Blob
        );
        assert_eq!(
            delta2.get(b"/a/f".as_slice()).expect("delta2.get").kind,
            EntryKind::Deleted
        );
    }

    /// The locked rebuild publishes the same triple under the tree lock.
    #[test]
    fn locked_rebuild_publishes_base_root() {
        let (_d, s) = tmp();
        let src = WorkingTree::new();
        src.set_base(Default::default());
        src.upsert(b"/f", blob(0o100644));
        let mut w = Vec::new();
        let root =
            serialize_working_tree_v2(&src, &s, &mut w, None).expect("serialize_working_tree_v2");

        let wt = WorkingTree::new();
        rebuild_working_tree_locked(&root, &s, &wt).expect("rebuild_working_tree_locked");
        assert_eq!(wt.base_root_for_test(), Some(root));
        let (snap_root, base, delta) = wt.merkle_snapshot().expect("wt.merkle_snapshot");
        assert_eq!(snap_root, root);
        assert_eq!(base.len(), 1);
        assert!(delta.is_empty());
    }

    /// set_base and fold_into_base republish without a root identity: both
    /// clear base_root, so merkle_snapshot answers None afterwards — and a
    /// later rebuild re-arms it.
    #[test]
    fn set_base_and_fold_clear_base_root() {
        let (_d, s) = tmp();
        let src = WorkingTree::new();
        src.set_base(Default::default());
        src.upsert(b"/f", blob(0o100644));
        let mut w = Vec::new();
        let root =
            serialize_working_tree_v2(&src, &s, &mut w, None).expect("serialize_working_tree_v2");
        let wt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &wt).expect("rebuild_working_tree");
        assert!(wt.merkle_snapshot().is_some());

        wt.set_base(BTreeMap::new());
        assert_eq!(wt.base_root_for_test(), None);
        assert_eq!(wt.merkle_snapshot(), None, "set_base is rootless");

        rebuild_working_tree(&root, &s, &wt).expect("rebuild_working_tree");
        assert_eq!(wt.base_root_for_test(), Some(root));
        wt.fold_into_base();
        assert_eq!(wt.base_root_for_test(), None);
        assert_eq!(wt.merkle_snapshot(), None, "fold is rootless");
    }

    /// Clone copies the base origin; the clone's mutations ride its own
    /// delta copy while the original still snapshots an empty delta on the
    /// shared base.
    #[test]
    fn clone_copies_base_root_and_keeps_deltas_private() {
        let (_d, s) = tmp();
        let src = WorkingTree::new();
        src.set_base(Default::default());
        src.upsert(b"/f", blob(0o100644));
        let mut w = Vec::new();
        let root =
            serialize_working_tree_v2(&src, &s, &mut w, None).expect("serialize_working_tree_v2");
        let wt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &wt).expect("rebuild_working_tree");

        let c = wt.clone();
        assert_eq!(c.base_root_for_test(), Some(root));
        c.upsert(b"/g", blob(0o100644));
        let (_, _, wt_delta) = wt.merkle_snapshot().expect("wt.merkle_snapshot");
        let (c_root, c_base, c_delta) = c.merkle_snapshot().expect("c.merkle_snapshot");
        assert_eq!(c_root, root);
        assert_eq!(wt_delta.len(), 0, "the clone's delta stays private");
        assert_eq!(c_delta.len(), 1);
        assert_eq!(c_base.len(), 1);
    }

    /// A source walk suspends the snapshot (the authority gate) without
    /// dropping the root identity; fold_into_base — the walk's landing —
    /// clears both the reuse cache and the root.
    #[test]
    fn source_walk_hides_merkle_snapshot_until_fold_clears_the_root() {
        let (_d, s) = tmp();
        let src = WorkingTree::new();
        src.set_base(Default::default());
        src.upsert(b"/f", blob(0o100644));
        let mut w = Vec::new();
        let root =
            serialize_working_tree_v2(&src, &s, &mut w, None).expect("serialize_working_tree_v2");
        let wt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &wt).expect("rebuild_working_tree");

        wt.begin_source_walk();
        assert_eq!(
            wt.base_root_for_test(),
            Some(root),
            "walk keeps the identity"
        );
        assert_eq!(wt.merkle_snapshot(), None, "an open walk has no snapshot");

        wt.upsert(b"/walked", blob(0o100644));
        wt.fold_into_base();
        assert_eq!(wt.base_root_for_test(), None);
        assert_eq!(wt.merkle_snapshot(), None);
    }

    /// v1 bodies void only the reuse cache: the base still came from the
    /// explicit root, so base_root — and the snapshot with it — is set.
    #[test]
    fn v1_rebuild_sets_base_root_without_reuse() {
        let (_d, s) = tmp();
        let v1_root = s
            .write_tree(&serialize_tree_v1(&[(b"f".to_vec(), blob(0o100644))]))
            .expect("write_tree");
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&v1_root, &s, &rebuilt).expect("rebuild_working_tree");
        assert!(
            rebuilt.reuse_cache_map().is_none(),
            "v1 keeps the cache off"
        );
        let (snap_root, base, delta) = rebuilt.merkle_snapshot().expect("rebuilt.merkle_snapshot");
        assert_eq!(snap_root, v1_root);
        assert_eq!(base.len(), 1);
        assert!(delta.is_empty());
    }

    /// A failed rebuild leaves the previous publication — root identity
    /// included — untouched.
    #[test]
    fn failed_rebuild_leaves_base_root_untouched() {
        let (_d, s) = tmp();
        let src = WorkingTree::new();
        src.set_base(Default::default());
        src.upsert(b"/f", blob(0o100644));
        let mut w = Vec::new();
        let root =
            serialize_working_tree_v2(&src, &s, &mut w, None).expect("serialize_working_tree_v2");
        let wt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &wt).expect("rebuild_working_tree");

        let gone = object_hash(b"tree", b"never-written");
        rebuild_working_tree(&gone, &s, &wt).expect_err("missing root fails");
        let (snap_root, base, delta) = wt.merkle_snapshot().expect("wt.merkle_snapshot");
        assert_eq!(snap_root, root, "the failed rebuild changed nothing");
        assert_eq!(base.len(), 1);
        assert!(delta.is_empty());
    }

    /// Serialize never moves the base origin: a mutation committed on top of
    /// a rebuilt base leaves base_root at the REBUILT root while the changed
    /// entries ride the delta.
    #[test]
    fn serialize_leaves_base_root_untouched() {
        let (_d, s) = tmp();
        let src = WorkingTree::new();
        src.set_base(Default::default());
        src.upsert(b"/f", blob(0o100644));
        let mut w = Vec::new();
        let root0 =
            serialize_working_tree_v2(&src, &s, &mut w, None).expect("serialize_working_tree_v2");
        let wt = WorkingTree::new();
        rebuild_working_tree(&root0, &s, &wt).expect("rebuild_working_tree");

        wt.upsert(
            b"/f",
            Entry {
                hash: object_hash(b"blob", b"v2"),
                ..blob(0o100644)
            },
        );
        let mut w1 = Vec::new();
        let root1 =
            serialize_working_tree_v2(&wt, &s, &mut w1, None).expect("serialize_working_tree_v2");
        assert_ne!(root1, root0);
        // No-op commit on top: still zero writes, root unchanged.
        let mut w2 = Vec::new();
        let root2 =
            serialize_working_tree_v2(&wt, &s, &mut w2, None).expect("serialize_working_tree_v2");
        assert_eq!(root2, root1);
        assert!(w2.is_empty());

        assert_eq!(
            wt.base_root_for_test(),
            Some(root0),
            "commits do not rebase"
        );
        let (snap_root, _, delta) = wt.merkle_snapshot().expect("wt.merkle_snapshot");
        assert_eq!(snap_root, root0);
        assert_eq!(
            delta.len(),
            1,
            "the committed mutation still rides the delta"
        );
    }
}
