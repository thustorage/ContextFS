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
//! Deleted). Two recorded limits: xattr-only changes are invisible to the
//! comparison (the guest apply cannot re-stamp xattrs — a follow-up), and
//! changed paths must be UTF-8 (the wire is text; lossy-mangled names
//! would apply to the wrong path — loud, never silent).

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
/// the topmost delete covers the subtree).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DeltaOp {
    /// A directory present at the target, missing (or non-dir, or
    /// metadata-changed) at the source.
    Mkdir { path: String, mode: u32, uid: u32, gid: u32 },
    /// A regular file to (re)create from the control plane — new at the
    /// target, or content/metadata changed.
    File { path: String, mode: u32, uid: u32, gid: u32 },
    /// A symlink to (re)create; the target rides the control plane's
    /// readlink(2).
    Symlink { path: String, uid: u32, gid: u32 },
    /// Present at the source, absent at the target.
    Delete { path: String },
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("agentvfs tree_delta: {msg}"))
}

/// The committed effective tree at `root`, VISIBLE entries only
/// (tombstones filtered), as one flat path → Entry map.
fn effective(store: &ObjectStore, root: &Hash) -> io::Result<BTreeMap<Vec<u8>, Entry>> {
    let wt = WorkingTree::new();
    rebuild_working_tree(root, store, &wt).map_err(map_cas)?;
    Ok(visible_map(&wt))
}

/// The tree's current VISIBLE entries as a flat map — the in-memory half
/// of `AgentVfs::rollback_with_delta` (no store reads: the live working
/// tree already holds the pre-swap effective tree, and the swapped-in one
/// right after).
pub fn visible_map(wt: &WorkingTree) -> BTreeMap<Vec<u8>, Entry> {
    let mut m = BTreeMap::new();
    wt.for_each_including_deleted(&mut |p, e| {
        if e.kind != EntryKind::Deleted {
            m.insert(p.to_vec(), *e);
        }
    });
    m
}

/// Present-in-both equality. Tree hashes cover the children (any descendant
/// change rehashes every ancestor), so dirs compare on metadata only —
/// child changes generate their own ops. xattrs are NOT compared (the
/// module-docs recorded limit).
fn same(a: &Entry, b: &Entry) -> bool {
    if a.kind != b.kind {
        return false;
    }
    if a.kind != EntryKind::Tree && a.hash != b.hash {
        return false;
    }
    (a.mode, a.uid, a.gid) == (b.mode, b.uid, b.gid)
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
    delta_of(&a, &b)
}

/// The replay ops bringing visible map `a` to visible map `b`. Order:
/// deletes first (deep-first — a kind-replaced path frees before its
/// recreate; subtree deletes elided to the topmost), then
/// creates/updates shallow-first (parents before children).
pub fn delta_of(a: &BTreeMap<Vec<u8>, Entry>, b: &BTreeMap<Vec<u8>, Entry>) -> io::Result<Vec<DeltaOp>> {

    let mut deletes: Vec<Vec<u8>> = Vec::new();
    let mut creates: Vec<(&Vec<u8>, &Entry)> = Vec::new();
    for (p, ea) in a {
        match b.get(p) {
            None => {
                is_special_change(Some(ea), None)?;
                deletes.push(p.clone());
            }
            Some(eb) if same(ea, eb) => {}
            Some(eb) => {
                is_special_change(Some(ea), Some(eb))?;
                if ea.kind != eb.kind {
                    deletes.push(p.clone());
                }
                creates.push((p, eb));
            }
        }
    }
    for (p, eb) in b {
        if !a.contains_key(p) {
            is_special_change(None, Some(eb))?;
            creates.push((p, eb));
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
    for (p, e) in creates {
        let path = utf8(p)?;
        // mode = permission bits (chmod semantics); the entry's raw mode
        // carries the file-type bits.
        let mode = e.mode & 0o7777;
        ops.push(match e.kind {
            EntryKind::Tree => DeltaOp::Mkdir {
                path,
                mode,
                uid: e.uid,
                gid: e.gid,
            },
            EntryKind::Blob => DeltaOp::File {
                path,
                mode,
                uid: e.uid,
                gid: e.gid,
            },
            EntryKind::Symlink => DeltaOp::Symlink {
                path,
                uid: e.uid,
                gid: e.gid,
            },
            other => {
                return Err(invalid(format!(
                    "unexpected kind {other:?} in the create set ({path})"
                )))
            }
        });
    }
    Ok(ops)
}
