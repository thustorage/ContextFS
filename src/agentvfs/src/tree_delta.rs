//! Committed-tree delta (the block arm's in-place live rollback engine):
//! the op list that brings one committed effective tree to another. The
//! block-hybrid in-place rollback (Gate-5-style, no VM restore envelope):
//! the daemon's CAS rollback moves the branch head and the control plane's
//! served tree; the guest replays this delta through its own overlay mount
//! — every write kernel-coherent, no host-side ext4 surgery under a live
//! guest, no journal hazards. The fs arm can drive the same list for
//! inspection.
//!
//! Semantics: computed on the VISIBLE tree (tombstones are absent). The op
//! vocabulary is the agent-edit surface: mkdir / file / symlink / delete.
//! Content never rides an op — the guest reads it through the control
//! plane at the TARGET tree (`cp -a`, `readlink`). Device/Fifo/Socket
//! entries in the CHANGED set fail loudly (replaying those is out of the
//! guest-apply's scope; they cannot arrive from an overlay upper — the
//! char-0:0 the upper DOES produce is the whiteout, already filtered as
//! Deleted). xattrs compare IDENTITY-FREE (the attrs block also pins the
//! inode id, which a restore legitimately re-mints — the decoded
//! guest-visible sets are compared, never the block hashes) and ride the
//! create ops as (name, hex) pairs for the guest's `sxattr sync` — the
//! manifest is lossless. Changed paths and xattr names must be UTF-8
//! (the wire is text; lossy-mangled names would apply to the wrong
//! path — loud, never silent).

#![deny(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use crate::hash::Hash;
use crate::object_store::ObjectStore;
use crate::tree_serialize::rebuild_working_tree;
use crate::vfs::map_cas;
use crate::working_tree::{Entry, EntryKind, WorkingTree};

/// One replay op, serialized into the tree-delta verb's response. The
/// guest-apply handlers per op: Mkdir → `mkdir -p` + chmod/chown; File →
/// `cp -a` from the control plane (content, mode, times, ownership all
/// ride the copy); Symlink → `rm -f` + `ln -s` the control plane's
/// readlink; Delete → `rm -rf` (children of a deleted dir are elided —
/// the topmost delete covers the subtree). Create ops also carry the
/// path's guest-visible xattrs as (name, hex) pairs — the guest's
/// `sxattr sync` sets exactly that set (adds, rewrites, AND removes
/// leftovers, which a bare `cp` would leave behind).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DeltaOp {
    /// A directory present at the target, missing (or non-dir, or
    /// metadata-changed) at the source.
    Mkdir {
        path: String,
        mode: u32,
        uid: u32,
        gid: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        xattrs: Vec<(String, String)>,
    },
    /// A regular file to (re)create from the control plane — new at the
    /// target, or content/metadata/xattrs changed.
    File {
        path: String,
        mode: u32,
        uid: u32,
        gid: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        xattrs: Vec<(String, String)>,
    },
    /// A symlink to (re)create; the target rides the control plane's
    /// readlink(2).
    Symlink {
        path: String,
        uid: u32,
        gid: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        xattrs: Vec<(String, String)>,
    },
    /// Present at the source, absent at the target.
    Delete { path: String },
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("agentvfs tree_delta: {msg}"))
}

/// The committed overlay tree at `root`, tombstones included, as one flat
/// path → Entry map. Pub for the rollback path's pre-swap delta/invalidation
/// planning (`AgentVfs::rollback_with_delta`).
pub fn effective(store: &ObjectStore, root: &Hash) -> io::Result<BTreeMap<Vec<u8>, Entry>> {
    let wt = WorkingTree::new();
    rebuild_working_tree(root, store, &wt).map_err(map_cas)?;
    Ok(overlay_map(&wt))
}

/// The tree's current overlay entries as a flat map, TOMBSTONES INCLUDED
/// (the delete-vs-base-restore rule needs them) — the in-memory half of
/// `AgentVfs::rollback_with_delta` (no store reads: the live working tree
/// already holds the pre-swap overlay, and the swapped-in one right
/// after). This is the CAS overlay over the immutable RAFS base, NOT the
/// effective tree: effective(P) for P absent here = the base entry at P,
/// probed per path (`BaseMeta`).
///
/// The ROOT vpath is excluded: "/" is the tree itself, not an entry in it —
/// the serializer skips it by the same rule (tree_serialize.rs pass 1,
/// `name.is_empty() → continue`) and a committed tree can never carry one.
/// A live "/" entry exists whenever the root dir's attrs were written
/// (p123: every child mutation restamps the parent, copy-up included; a
/// root setattr reached this state before that), and letting it into a
/// delta fabricated a phantom `Mkdir "/"` replay op that broke every
/// rollback across it.
pub fn overlay_map(wt: &WorkingTree) -> BTreeMap<Vec<u8>, Entry> {
    let mut m = BTreeMap::new();
    wt.for_each_including_deleted(&mut |p, e| {
        if p == b"/" {
            return;
        }
        m.insert(p.to_vec(), *e);
    });
    m
}

/// The base probe's answer for one path: the RAFS entry's metadata (kind
/// bits ride `mode`, S_IFMT; uid/gid mirror the serve path's
/// explicit-uidgid rule). `None` = the base does not provide the path.
/// The two roots of any delta share the same immutable base (one store,
/// one lineage), so a path absent from BOTH overlays needs no probe — it
/// is the same base entry on both sides.
#[derive(Clone, Copy, Debug)]
pub struct BaseMeta {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

/// The guest-visible xattr set of one entry, sorted by name (reserved
/// `agentvfs.*` names filtered — the serve path hides them too). `None`
/// attrs == the empty set.
fn guest_xattrs(store: &ObjectStore, e: &Entry) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let Some(h) = e.attrs else { return Ok(Vec::new()) };
    let blk = crate::attrs::read_attrs_block(store, &h).map_err(map_cas)?;
    let mut v: Vec<(Vec<u8>, Vec<u8>)> = blk
        .xattrs
        .into_iter()
        .filter(|(n, _)| !n.starts_with(b"agentvfs."))
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(v)
}

/// Present-in-both equality. Tree hashes cover the children (any descendant
/// change rehashes every ancestor), so dirs compare on metadata only —
/// child changes generate their own ops. xattrs compare IDENTITY-FREE:
/// the attrs hash also pins the inode id, which a restore legitimately
/// re-mints — the decoded guest-visible sets are compared, never the
/// block hashes.
fn same(store: &ObjectStore, a: &Entry, b: &Entry) -> io::Result<bool> {
    if a.kind != b.kind {
        return Ok(false);
    }
    if a.kind != EntryKind::Tree && a.hash != b.hash {
        return Ok(false);
    }
    if (a.mode, a.uid, a.gid) != (b.mode, b.uid, b.gid) {
        return Ok(false);
    }
    if a.attrs == b.attrs {
        return Ok(true);
    }
    Ok(guest_xattrs(store, a)? == guest_xattrs(store, b)?)
}

fn special(kind: EntryKind) -> bool {
    matches!(kind, EntryKind::Device | EntryKind::Fifo | EntryKind::Socket)
}

fn utf8(p: &[u8]) -> io::Result<String> {
    String::from_utf8(p.to_vec())
        .map_err(|_| invalid(format!("non-UTF-8 path in the changed set: {p:?}")))
}

fn is_special_change(a: Option<&Entry>, b: Option<&Entry>) -> io::Result<()> {
    for e in [a, b].into_iter().flatten() {
        if special(e.kind) {
            return Err(invalid(format!(
                "{:?} in the changed set — special files cannot replay (out of scope)",
                e.kind
            )));
        }
    }
    Ok(())
}

/// The replay ops bringing the effective tree at `from` to the one at
/// `to` (store-read half: both trees rebuilt from CAS). Order and
/// semantics are `delta_of`'s.
pub fn tree_delta(store: &ObjectStore, from: &Hash, to: &Hash) -> io::Result<Vec<DeltaOp>> {
    let a = effective(store, from)?;
    let b = effective(store, to)?;
    delta_of(store, &a, &b, &mut |_| Ok(None))
}

/// `tree_delta` with the daemon's base probe (`AgentVfs::base_probe`) —
/// the rollback verb's inspection form, same semantics as
/// `rollback_with_delta`: a path absent from the target's overlay but
/// provided by the RAFS base restores the BASE entry (the control plane
/// serves it), never a delete.
pub fn tree_delta_with_base(
    store: &ObjectStore,
    from: &Hash,
    to: &Hash,
    base: &mut dyn FnMut(&[u8]) -> io::Result<Option<BaseMeta>>,
) -> io::Result<Vec<DeltaOp>> {
    let a = effective(store, from)?;
    let b = effective(store, to)?;
    delta_of(store, &a, &b, base)
}

fn hex(b: &[u8]) -> String {
    use std::fmt::Write;
    b.iter().fold(String::with_capacity(b.len() * 2), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

/// The create op's xattr payload: the entry's guest-visible set as
/// (name, hex) pairs. Names must be UTF-8 (the module-docs wire rule).
fn op_xattrs(store: &ObjectStore, e: &Entry) -> io::Result<Vec<(String, String)>> {
    guest_xattrs(store, e)?
        .into_iter()
        .map(|(n, v)| Ok((utf8(&n)?, hex(&v))))
        .collect()
}

/// One create-side action: replay an overlay entry, or restore the BASE
/// entry (the path is absent from the target's overlay but the base
/// provides it — the control plane serves the base content).
enum Create<'a> {
    Entry(&'a Entry),
    Base(BaseMeta),
}

/// The replay ops bringing effective(`a`) to effective(`b`) — the maps
/// are the CAS overlays (tombstones included); paths absent from BOTH
/// resolve to the same shared base entry on both sides (no probe, no
/// op). `base` probes base membership per before-only path (the daemon's
/// RAFS probe on the live path; `tree_delta`'s None probe yields the
/// delta-only oracle form — same verdict for same-base comparisons, just
/// Delete where the base-aware form restores). Order: deletes first
/// (deep-first — a kind-replaced path frees before its recreate;
/// subtree deletes elided to the topmost), then creates/updates
/// shallow-first (parents before children).
pub fn delta_of(
    store: &ObjectStore,
    a: &BTreeMap<Vec<u8>, Entry>,
    b: &BTreeMap<Vec<u8>, Entry>,
    base: &mut dyn FnMut(&[u8]) -> io::Result<Option<BaseMeta>>,
) -> io::Result<Vec<DeltaOp>> {
    let mut deletes: Vec<Vec<u8>> = Vec::new();
    let mut creates: Vec<(&Vec<u8>, Create)> = Vec::new();
    for (p, ea) in a {
        match b.get(p) {
            None => {
                if ea.kind == EntryKind::Deleted {
                    // Tombstoned at the source; the target shows base(P)
                    // if the base provides it — un-hide.
                    if let Some(bm) = base(p)? {
                        creates.push((p, Create::Base(bm)));
                    } // else: absent at both — no op
                } else {
                    is_special_change(Some(ea), None)?;
                    match base(p)? {
                        // The target shows the base entry: restore it.
                        Some(bm) => creates.push((p, Create::Base(bm))),
                        // Absent at the target outright.
                        None => deletes.push(p.clone()),
                    }
                }
            }
            Some(eb) if eb.kind == EntryKind::Deleted => {
                if ea.kind != EntryKind::Deleted {
                    // The target explicitly hides the path (a whiteout —
                    // the guest's rm replants exactly that).
                    is_special_change(Some(ea), Some(eb))?;
                    deletes.push(p.clone());
                } // both tombstoned: no op
            }
            Some(eb) => {
                if ea.kind == EntryKind::Deleted {
                    // Live at the target where the source was tombstoned.
                    is_special_change(Some(ea), Some(eb))?;
                    creates.push((p, Create::Entry(eb)));
                } else if same(store, ea, eb)? {
                    // unchanged
                } else {
                    is_special_change(Some(ea), Some(eb))?;
                    if ea.kind != eb.kind {
                        deletes.push(p.clone());
                    }
                    creates.push((p, Create::Entry(eb)));
                }
            }
        }
    }
    for (p, eb) in b {
        if a.contains_key(p) {
            continue;
        }
        // Absent from the source's overlay: effective(a) shows base(P).
        if eb.kind == EntryKind::Deleted {
            // The target hides the base entry — delete only when the
            // source effectively shows it (a base the guest must
            // whiteout; an absent-at-both tombstone is a no-op).
            if base(p)?.is_some() {
                deletes.push(p.clone());
            }
        } else {
            is_special_change(None, Some(eb))?;
            // Live at the target, base-covered at the source: replay it
            // (idempotent when the base already matches).
            creates.push((p, Create::Entry(eb)));
        }
    }

    // Subtree-delete elision: a delete whose any proper ancestor is also
    // deleted rides the topmost `rm -rf`.
    let mut topmost: Vec<Vec<u8>> = Vec::with_capacity(deletes.len());
    {
        let del_set: BTreeSet<&[u8]> = deletes.iter().map(Vec::as_slice).collect();
        for p in &deletes {
            let mut anc = p.as_slice();
            let mut keep = true;
            loop {
                match anc.iter().rposition(|&c| c == b'/') {
                    // the parent is "/" (or the path is malformed): topmost.
                    Some(0) | None => break,
                    Some(i) => {
                        // i comes from rposition — always in bounds; the
                        // get() form satisfies the deny-indexing lint.
                        let Some(parent) = anc.get(..i) else {
                            break;
                        };
                        anc = parent;
                        if del_set.contains(anc) {
                            keep = false;
                            break;
                        }
                    }
                }
            }
            if keep {
                topmost.push(p.clone());
            }
        }
    }
    let mut deletes = topmost;
    // Deep-first deletes (children before parents), then shallow-first
    // creates (parents before children).
    let depth = |p: &[u8]| p.iter().filter(|&&c| c == b'/').count();
    deletes.sort_by(|x, y| depth(y).cmp(&depth(x)).then_with(|| y.cmp(x)));
    creates.sort_by(|x, y| depth(x.0).cmp(&depth(y.0)).then_with(|| x.0.cmp(y.0)));

    let mut ops = Vec::with_capacity(deletes.len() + creates.len());
    for p in &deletes {
        ops.push(DeltaOp::Delete { path: utf8(p)? });
    }
    for (p, c) in creates {
        let path = utf8(p)?;
        // mode = permission bits (chmod semantics); raw modes carry the
        // file-type bits. Base-restore ops carry no xattr payload (the
        // base xattr stamp rides the control-plane copy... which cannot
        // carry xattrs — the recorded base-xattr limit).
        let (kind, mode, uid, gid, xattrs) = match c {
            Create::Entry(e) => (
                match e.kind {
                    EntryKind::Tree => 0o040000,
                    EntryKind::Blob => 0o100000,
                    EntryKind::Symlink => 0o120000,
                    other => {
                        return Err(invalid(format!(
                            "unexpected kind {other:?} in the create set ({path})"
                        )))
                    }
                },
                e.mode & 0o7777,
                e.uid,
                e.gid,
                op_xattrs(store, e)?,
            ),
            Create::Base(bm) => {
                let fmt = bm.mode & 0o170000;
                if !matches!(fmt, 0o100000 | 0o040000 | 0o120000) {
                    return Err(invalid(format!(
                        "base entry at {path} is special (mode 0{:o}) — cannot replay",
                        bm.mode
                    )));
                }
                (fmt, bm.mode & 0o7777, bm.uid, bm.gid, Vec::new())
            }
        };
        ops.push(match kind {
            0o040000 => DeltaOp::Mkdir { path, mode, uid, gid, xattrs },
            0o100000 => DeltaOp::File { path, mode, uid, gid, xattrs },
            0o120000 => DeltaOp::Symlink { path, uid, gid, xattrs },
            other => unreachable!("kind masked to the three op kinds: {other:o}"),
        });
    }
    Ok(ops)
}
