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
use std::sync::Arc;

use crate::error::CasError;
use crate::hash::Hash;
use crate::object_store::ObjectStore;
use crate::tree_serialize::{load_tree_entries, rebuild_working_tree};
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
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("agentvfs tree_delta: {msg}"),
    )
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
/// `AgentVfs::rollback_with_delta`. A lazy base is materialized through
/// fallible page loads first, so this is not necessarily IO-free. This is the
/// CAS overlay over the immutable RAFS base, NOT the effective tree:
/// effective(P) for P absent here = the base entry at P, probed per path
/// (`BaseMeta`).
///
/// The ROOT vpath is excluded: "/" is the tree itself, not an entry in it —
/// the serializer skips it by the same rule (tree_serialize.rs pass 1,
/// `name.is_empty() → continue`) and a committed tree can never carry one.
/// A live "/" entry exists whenever the root dir's attrs were written
/// (p123: every child mutation restamps the parent, copy-up included; a
/// root setattr reached this state before that), and letting it into a
/// delta fabricated a phantom `Mkdir "/"` replay op that broke every
/// rollback across it.
pub fn try_overlay_map(wt: &WorkingTree) -> io::Result<BTreeMap<Vec<u8>, Entry>> {
    let mut m = BTreeMap::new();
    wt.try_for_each_including_deleted(&mut |p, e| {
        if p == b"/" {
            return;
        }
        m.insert(p.to_vec(), *e);
    })?;
    Ok(m)
}

pub fn overlay_map(wt: &WorkingTree) -> BTreeMap<Vec<u8>, Entry> {
    try_overlay_map(wt).expect("lazy base materialization failed")
}

/// The committed BASE map's DIRECT children of `dir`, keyed by full vpath,
/// tombstones included — the map-side readdir step the Merkle diff's
/// per-directory recursion will build on (input shape: `overlay_map`'s flat
/// vpath → Entry, where the root "/" itself is not an entry). NOT wired yet;
/// the live-tree counterpart is `WorkingTree::for_each_child_including_deleted`
/// (base+delta under the tree lock — this one reads a standalone map, no lock).
///
/// O(direct children + one range seek per child-bearing subtree), never
/// O(descendants): keys sort by unsigned bytes, so all descendants of the
/// direct child `C` sort in the band `[C + "/", C + "0")` ('0' = '/' + 1).
/// Every key in that band provably starts with `C + "/"`: compared against
/// `C`, a key can only fall short of `C + "/"` or reach `C + "0"` by sharing
/// C's bytes up to a first difference that is simultaneously ≥ '/' and < '0'
/// — impossible — so it shares the `C/` prefix. A direct sibling's remainder
/// is slash-free and thus cannot start with `C + "/"`, so one seek to
/// `C + "0"` skips exactly C's subtree and no sibling: on `/a /a-b /a-b/c
/// /a/x /a0 /b`, seeking `/a0` from `/a/x` still reports `/a-b`, which sorts
/// BEFORE `/a/x`. Empty remainders (a live "/" root entry, malformed
/// trailing slashes) are ignored — the same filter
/// `for_each_child_including_deleted` applies.
pub(crate) fn base_direct_children(
    base: &BTreeMap<Vec<u8>, Entry>,
    dir: &[u8],
) -> BTreeMap<Vec<u8>, Entry> {
    let prefix = if dir == b"/" {
        b"/".to_vec()
    } else {
        let mut p = dir.to_vec();
        p.push(b'/');
        p
    };
    let mut out = BTreeMap::new();
    // Range lower bound; each subtree skip re-seeks it past the descendant
    // band. The bound grows strictly (a skipped path sorts below its own
    // `C + "0"`), so the walk terminates.
    let mut start = prefix.clone();
    loop {
        let mut jump: Option<Vec<u8>> = None;
        for (p, e) in base.range(start.clone()..) {
            if !p.starts_with(&prefix) {
                break; // out of `dir`'s subtree: done
            }
            // starts_with pins the length; get() keeps the slicing lint out.
            let Some(rest) = p.get(prefix.len()..) else {
                continue;
            };
            if rest.is_empty() {
                // `dir` itself (the "/" root entry) or a trailing-slash
                // malformed path: never a child.
                continue;
            }
            match rest.iter().position(|&b| b == b'/') {
                // Direct child: record it, advance one item.
                None => {
                    out.insert(p.clone(), *e);
                }
                // Inside direct child C's subtree: one seek past the band.
                Some(i) => {
                    let Some(child) = p.get(..prefix.len() + i) else {
                        continue; // unreachable given starts_with; stay naive
                    };
                    let mut bound = child.to_vec();
                    bound.push(b'0');
                    jump = Some(bound);
                    break;
                }
            }
        }
        let Some(next) = jump else { break };
        start = next;
    }
    out
}

/// `dir`'s child prefix: `"/"` for the root, `dir + "/"` otherwise (the
/// `working_tree::child_prefix` rule; that one is module-private there).
#[allow(dead_code)]
fn dir_prefix(dir: &[u8]) -> Vec<u8> {
    if dir == b"/" {
        b"/".to_vec()
    } else {
        let mut p = dir.to_vec();
        p.push(b'/');
        p
    }
}

/// The full vpath of `name` under `dir`.
#[allow(dead_code)]
fn join_child(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir == b"/" {
        let mut v = b"/".to_vec();
        v.extend_from_slice(name);
        v
    } else {
        let mut v = dir.to_vec();
        v.push(b'/');
        v.extend_from_slice(name);
        v
    }
}

/// The live tree's two layers exactly as `MerkleSnapshot` carries them: the
/// immutable committed base the snapshot was rebuilt from, its flat overlay
/// map (tombstones included, root "/" excluded), and the pending delta on
/// top. `base_root` exists for the same-root shortcut and the caller's
/// bookkeeping — the walk itself NEVER reads the base CAS ("不得读取 base
/// CAS"): the base MAP is the entire before side.
pub(crate) struct LiveTreeSnapshot {
    pub(crate) base_root: Hash,
    pub(crate) base: Arc<BTreeMap<Vec<u8>, Entry>>,
    pub(crate) delta: BTreeMap<Vec<u8>, Entry>,
}

/// The sparse live→target diff: only the paths where the live overlay
/// differs from the committed target, plus the walk's bookkeeping for the
/// surgical merge. `before`/`after` feed `delta_of` directly (tombstones
/// and ZERO-hash Deleted entries preserved verbatim; "/" never enters);
/// paths absent from both maps are identical on both sides — `delta_of`'s
/// shared-base rule — which is exactly what the prune proves. A renames is
/// just delete-here + create-there; no special casing.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct SparseDelta {
    /// Live-overlay entries at changed paths (Deleted = hidden here).
    pub(crate) before: BTreeMap<Vec<u8>, Entry>,
    /// Target entries at changed paths.
    pub(crate) after: BTreeMap<Vec<u8>, Entry>,
    /// "/" → target root plus every target Tree dir the walk actually
    /// loaded (pruned subtrees are never read).
    pub(crate) target_dir_hashes: BTreeMap<Vec<u8>, Hash>,
    /// Every path the walk enumerated (pruned included) — the phantom-delta
    /// check: a delta key missing from here is unreachable and refused.
    pub(crate) visited_paths: BTreeSet<Vec<u8>>,
    /// Before-side dirs whose child set the walk enumerated (descends and
    /// subtree collections) — the p111 reuse-cache update set.
    pub(crate) before_dirs: BTreeSet<Vec<u8>>,
}

/// The malformed-key verdict for a raw delta vpath: `None` = well-formed
/// (or the ignored root), `Some(reason)` = refused outright — the p111
/// harness grows keys like `//f0` that would silently collide with `/f0`
/// under any merge, so sparse refuses instead of guessing.
#[allow(dead_code)]
fn delta_key_problem(p: &[u8]) -> Option<&'static str> {
    if p == b"/" {
        return None; // ignored, not malformed
    }
    if p.first() != Some(&b'/') {
        return Some("missing leading '/'");
    }
    if p.last() == Some(&b'/') {
        return Some("trailing '/'");
    }
    if p.windows(2).any(|w| w == b"//") {
        return Some("empty name component");
    }
    None
}

/// Inserts `p` and all its strict ancestors.
#[allow(dead_code)]
fn insert_with_ancestors(set: &mut BTreeSet<Vec<u8>>, p: &[u8]) {
    let mut cur: &[u8] = p;
    set.insert(cur.to_vec());
    loop {
        match cur.iter().rposition(|&b| b == b'/') {
            None => break,
            Some(0) => {
                set.insert(b"/".to_vec());
                break;
            }
            Some(i) => {
                cur = cur.get(..i).unwrap_or(&[]);
                set.insert(cur.to_vec());
            }
        }
    }
}

/// Inserts only the strict ancestors of `p` (a delta key must not mark
/// itself — pruning AT the key is decided by the entry comparison).
#[allow(dead_code)]
fn insert_ancestors(set: &mut BTreeSet<Vec<u8>>, p: &[u8]) {
    let mut cur: &[u8] = p;
    loop {
        match cur.iter().rposition(|&b| b == b'/') {
            None => break,
            Some(0) => {
                set.insert(b"/".to_vec());
                break;
            }
            Some(i) => {
                cur = cur.get(..i).unwrap_or(&[]);
                set.insert(cur.to_vec());
            }
        }
    }
}

/// Whether ANY base entry lives strictly below `p` (one band seek).
#[allow(dead_code)]
fn base_has_entries_below(base: &BTreeMap<Vec<u8>, Entry>, p: &[u8]) -> bool {
    let prefix = dir_prefix(p);
    matches!(
        base.range(prefix.clone()..).next(),
        Some((k, _)) if k.starts_with(&prefix)
    )
}

/// First delta key strictly below `p`, if any.
#[allow(dead_code)]
fn first_delta_key_below(delta: &BTreeMap<Vec<u8>, Entry>, p: &[u8]) -> Option<Vec<u8>> {
    let prefix = dir_prefix(p);
    match delta.range(prefix.clone()..).next() {
        Some((k, _)) if k.starts_with(&prefix) => Some(k.clone()),
        _ => None,
    }
}

/// First LIVE (non-tombstone) delta key strictly below `p`. Tombstones
/// below a non-directory path are plain rm -rf cleanup and collect fine;
/// a live entry under one is the ambiguous shape that gets refused.
#[allow(dead_code)]
fn first_live_delta_key_below(delta: &BTreeMap<Vec<u8>, Entry>, p: &[u8]) -> Option<Vec<u8>> {
    let prefix = dir_prefix(p);
    delta
        .range(prefix.clone()..)
        .take_while(|(k, _)| k.starts_with(&prefix))
        .find(|(_, e)| e.kind != EntryKind::Deleted)
        .map(|(k, _)| k.clone())
}

/// One explicit-stack work item: a path plus both sides' entry (`None` =
/// absent on that side).
#[allow(dead_code)]
struct Work {
    path: Vec<u8>,
    before: Option<Entry>,
    target: Option<Entry>,
}

/// The merged child enumeration under `dir`: the before side is
/// `base_direct_children` overlaid with the delta patch at that level, the
/// target side is one `load_tree_entries` read (whose hash lands in
/// `target_dir_hashes`). Every union name becomes a work item.
#[allow(clippy::panic)]
fn push_children(
    stack: &mut Vec<Work>,
    out: &mut SparseDelta,
    store: &ObjectStore,
    base: &BTreeMap<Vec<u8>, Entry>,
    patch_at: &BTreeMap<Vec<u8>, Vec<(Vec<u8>, Entry)>>,
    dir: Vec<u8>,
    target_hash: Hash,
) -> Result<(), CasError> {
    out.before_dirs.insert(dir.clone());
    let prefix = dir_prefix(&dir);
    let mut before_kids: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
    for (full, e) in base_direct_children(base, &dir) {
        if let Some(name) = full.get(prefix.len()..) {
            before_kids.insert(name.to_vec(), e);
        }
    }
    if let Some(patch) = patch_at.get(dir.as_slice()) {
        for (n, e) in patch {
            before_kids.insert(n.clone(), *e);
        }
    }
    let (_body, entries) = load_tree_entries(store, &target_hash)?;
    out.target_dir_hashes.insert(dir.clone(), target_hash);
    let mut target_kids: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
    for (n, e) in entries {
        target_kids.insert(n, e);
    }
    let mut names: BTreeSet<Vec<u8>> = before_kids.keys().cloned().collect();
    names.extend(target_kids.keys().cloned());
    for name in names {
        stack.push(Work {
            path: join_child(&dir, &name),
            before: before_kids.get(&name).copied(),
            target: target_kids.get(&name).copied(),
        });
    }
    Ok(())
}

/// The sparse diff between the live tree (`snapshot`: base map + delta,
/// never the base CAS) and the committed target tree (loaded through
/// `load_tree_entries`, error mapping verbatim — no re-classification
/// here). Explicit-stack walk from "/": each work item carries both sides'
/// entry; equal pairs with no pending activity below are pruned without
/// reading the target subtree, so a single-leaf change reads only the
/// leaf's target ancestors. Feeding `before`/`after` through `delta_of`
/// yields exactly the ops the full-overlay maps would (verified by the
/// in-file oracle tests), under either probe convention.
pub(crate) fn sparse_delta_live(
    snapshot: &LiveTreeSnapshot,
    target_root: &Hash,
    store: &ObjectStore,
) -> Result<SparseDelta, CasError> {
    let mut out = SparseDelta {
        before: BTreeMap::new(),
        after: BTreeMap::new(),
        target_dir_hashes: BTreeMap::from([(b"/".to_vec(), *target_root)]),
        visited_paths: BTreeSet::new(),
        before_dirs: BTreeSet::new(),
    };

    // Same root, nothing pending: the trees are pointwise identical, so no
    // target object is read at all — the root hash is all the bookkeeping.
    if snapshot.base_root == *target_root && snapshot.delta.is_empty() {
        return Ok(out);
    }

    // Delta validation + grouping by direct parent (raw name bytes kept).
    // Ancestor marks drive the prune: a path with any delta key strictly
    // below it can never be assumed equal.
    let mut patch_at: BTreeMap<Vec<u8>, Vec<(Vec<u8>, Entry)>> = BTreeMap::new();
    let mut delta_ancestors: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (p, e) in &snapshot.delta {
        if let Some(reason) = delta_key_problem(p) {
            return Err(CasError::InvalidInput(format!(
                "unsupported delta key {:?} ({reason}) — sparse live diff refuses \
                 ambiguous overlay shapes",
                String::from_utf8_lossy(p)
            )));
        }
        if p.as_slice() == b"/" {
            continue; // the root is the tree, not an entry in it
        }
        let slash = p.iter().rposition(|&b| b == b'/').unwrap_or(0);
        // slash == 0 means the parent IS the root — the [..0] slice would
        // be empty, and the root patch is keyed by "/" like everywhere else.
        let parent: &[u8] = if slash == 0 {
            b"/"
        } else {
            p.get(..slash).unwrap_or(&[])
        };
        let name = p.get(slash + 1..).unwrap_or(&[]);
        patch_at
            .entry(parent.to_vec())
            .or_default()
            .push((name.to_vec(), *e));
        insert_ancestors(&mut delta_ancestors, p);
    }

    // Prune blockers, O(delta). A delta entry certifies the MERGED subtree
    // below it only when the base carries the same kind and — for Trees —
    // the same hash: then the untouched base side IS the certified CAS
    // subtree. A delta Tree over an absent base, over a different kind, or
    // with a different hash proves nothing (the overlay's children are
    // whatever base⊕delta holds, not the hash's CAS content) and blocks
    // pruning unconditionally. Non-Tree delta entries block only when base
    // content still hides below them (tombstones/kind-changes over
    // committed children). Same-kind same-hash updates recertify and never
    // block; pending delta keys below a path are handled separately by
    // `delta_ancestors`.
    let mut blockers: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (p, de) in &snapshot.delta {
        if p.as_slice() == b"/" {
            continue;
        }
        let recertified = match snapshot.base.get(p) {
            None => false,
            Some(be) => be.kind == de.kind && (de.kind != EntryKind::Tree || be.hash == de.hash),
        };
        if !recertified && (de.kind == EntryKind::Tree || base_has_entries_below(&snapshot.base, p))
        {
            insert_with_ancestors(&mut blockers, p);
        }
    }

    // The walk. descend_both covers every both-Tree pair whose subtrees are
    // not provably identical: differing tree hashes, pending delta keys
    // below (a hash minted before those writes no longer certifies the
    // overlay), or a prune blocker (recreated/kind-changed over committed
    // base children). Equal-hash metadata-only changes collect themselves
    // only.
    let mut stack: Vec<Work> = vec![Work {
        path: b"/".to_vec(),
        before: None,
        target: None,
    }];
    while let Some(w) = stack.pop() {
        let is_root = w.path.as_slice() == b"/";
        if !is_root {
            out.visited_paths.insert(w.path.clone());
            if w.before == w.target
                && !delta_ancestors.contains(w.path.as_slice())
                && !blockers.contains(w.path.as_slice())
            {
                continue; // provably identical on both sides, nothing below
            }
            // The target Tree's own hash rides the bookkeeping even when
            // the walk does not descend into it (metadata-only change) —
            // the surgical merge needs it; pruned pairs stay out.
            if let Some(te) = w.target {
                if te.kind == EntryKind::Tree {
                    out.target_dir_hashes.insert(w.path.clone(), te.hash);
                }
            }
        }
        let descend_both = if is_root {
            true
        } else {
            match (&w.before, &w.target) {
                (Some(be), Some(te))
                    if be.kind == EntryKind::Tree && te.kind == EntryKind::Tree =>
                {
                    be.hash != te.hash
                        || delta_ancestors.contains(w.path.as_slice())
                        || blockers.contains(w.path.as_slice())
                }
                _ => false,
            }
        };
        if descend_both {
            // A descended pair whose six fields differ still records both
            // entries: the tree-hash difference is real (the target side
            // re-encoded the dir), and the surgical merge needs it even
            // though delta_of compares dirs on metadata only.
            if let (Some(be), Some(te)) = (w.before, w.target) {
                if be != te {
                    out.before.insert(w.path.clone(), be);
                    out.after.insert(w.path.clone(), te);
                }
            }
            let target_hash = if is_root {
                *target_root
            } else {
                w.target.map(|t| t.hash).unwrap_or(*target_root)
            };
            push_children(
                &mut stack,
                &mut out,
                store,
                &snapshot.base,
                &patch_at,
                w.path,
                target_hash,
            )?;
            continue;
        }
        match (w.before, w.target) {
            // Both absent yet not prunable: pending content below a path
            // neither tree provides. Unreachable through the enumeration
            // (a work item always has at least one side present) — kept as
            // the loud fallback for shapes nothing can enumerate; this is
            // a refusal, NOT a sparse-ops-equivalent verdict.
            (None, None) => {
                let below = first_delta_key_below(&snapshot.delta, &w.path)
                    .map(|k| format!("{:?}", String::from_utf8_lossy(&k)))
                    .unwrap_or_else(|| "base content".to_string());
                return Err(CasError::InvalidInput(format!(
                    "unsupported overlay shape: {below} below absent path {:?}",
                    String::from_utf8_lossy(&w.path)
                )));
            }
            // Before-only: a deleted (or kind-replaced-away) subtree — the
            // live side is collected full-depth (delta patch merged at every
            // level, base children under a non-dir root included), the
            // target side is plain absent.
            (Some(be), None) => {
                if !matches!(be.kind, EntryKind::Tree | EntryKind::Deleted) {
                    if let Some(k) = first_live_delta_key_below(&snapshot.delta, &w.path) {
                        return Err(CasError::InvalidInput(format!(
                            "unsupported delta key {:?} below non-dir {:?}",
                            String::from_utf8_lossy(&k),
                            String::from_utf8_lossy(&w.path)
                        )));
                    }
                }
                collect_before_subtree(&mut out, &snapshot.base, &patch_at, w.path, be);
            }
            // Target-only: an added subtree, read straight from the CAS —
            // unless delta keys hide below it. Then the before side can
            // still enumerate them through its patch and the merged
            // enumeration is the only route that visits every key: the
            // full pipeline compares exactly this shape, so refusing or
            // collecting blind would drop or fabricate ops.
            (None, Some(te)) => match te.kind {
                EntryKind::Tree => {
                    out.after.insert(w.path.clone(), te);
                    if first_delta_key_below(&snapshot.delta, &w.path).is_some() {
                        push_children(
                            &mut stack,
                            &mut out,
                            store,
                            &snapshot.base,
                            &patch_at,
                            w.path,
                            te.hash,
                        )?;
                    } else {
                        collect_after_subtree(&mut out, store, w.path, te.hash)?;
                    }
                }
                _ => {
                    if let Some(k) = first_live_delta_key_below(&snapshot.delta, &w.path) {
                        return Err(CasError::InvalidInput(format!(
                            "unsupported delta key {:?} below non-dir {:?}",
                            String::from_utf8_lossy(&k),
                            String::from_utf8_lossy(&w.path)
                        )));
                    }
                    out.after.insert(w.path.clone(), te);
                    // Delta TOMBSTONES below a non-dir target entry are
                    // rm -rf cleanup: they ride `before` (the target has
                    // nothing under it, so the apply identity needs them
                    // removed) and count as visited — refusing them would
                    // reject a shape the full pipeline compares fine.
                    let prefix = dir_prefix(&w.path);
                    let cascades: Vec<(Vec<u8>, Entry)> = snapshot
                        .delta
                        .range(prefix.clone()..)
                        .take_while(|(k, _)| k.starts_with(&prefix))
                        .map(|(k, e)| (k.clone(), *e))
                        .collect();
                    for (k, de) in cascades {
                        out.visited_paths.insert(k.clone());
                        out.before.insert(k, de);
                    }
                }
            },
            (Some(be), Some(te)) => {
                if be == te {
                    // Equal yet unprunable: committed base content hides
                    // below (a tombstoned dir, or a kind-replaced entry) —
                    // before still exposes those children, the target's
                    // non-Tree entry shows nothing under it. Delta keys
                    // under a non-directory stay an explicit refusal — but
                    // only LIVE ones: tombstones below a tombstone are
                    // plain rm -rf cleanup and collect fine.
                    if let Some(k) = first_live_delta_key_below(&snapshot.delta, &w.path) {
                        return Err(CasError::InvalidInput(format!(
                            "unsupported delta key {:?} below non-dir {:?}",
                            String::from_utf8_lossy(&k),
                            String::from_utf8_lossy(&w.path)
                        )));
                    }
                    collect_before_subtree(&mut out, &snapshot.base, &patch_at, w.path.clone(), be);
                    out.after.insert(w.path, te);
                } else {
                    out.before.insert(w.path.clone(), be);
                    out.after.insert(w.path.clone(), te);
                    match (be.kind, te.kind) {
                        // Both Tree with identical hashes and no pending
                        // delta below: the subtrees are the same CAS(H)
                        // object on both sides — metadata-only change, both
                        // entries already recorded, nothing to descend.
                        (EntryKind::Tree, EntryKind::Tree) => {}
                        // Every other differing pair keeps the whole before
                        // side: the collector recurses only where base or
                        // patch content actually hides below (Tree/Deleted
                        // outright, other kinds via the band checks), so a
                        // childless blob stays a single entry. Delta keys
                        // under a non-directory before side stay an explicit
                        // refusal — base orphans are collected, never lost.
                        _ => {
                            if !matches!(be.kind, EntryKind::Tree | EntryKind::Deleted) {
                                if let Some(k) =
                                    first_live_delta_key_below(&snapshot.delta, &w.path)
                                {
                                    return Err(CasError::InvalidInput(format!(
                                        "unsupported delta key {:?} below non-dir {:?}",
                                        String::from_utf8_lossy(&k),
                                        String::from_utf8_lossy(&w.path)
                                    )));
                                }
                            }
                            collect_before_subtree(
                                &mut out,
                                &snapshot.base,
                                &patch_at,
                                w.path.clone(),
                                be,
                            );
                            if te.kind == EntryKind::Tree {
                                collect_after_subtree(&mut out, store, w.path, te.hash)?;
                            }
                        }
                    }
                }
            }
        }
    }

    // Phantom check: every real delta key must have been enumerated. A miss
    // means the overlay claims content the walk provably cannot reach —
    // refuse rather than drop the op.
    for p in snapshot.delta.keys() {
        if p.as_slice() == b"/" {
            continue;
        }
        if !out.visited_paths.contains(p.as_slice()) {
            return Err(CasError::InvalidInput(format!(
                "unsupported delta key {:?}: not reached by the sparse walk \
                 (parent absent or not a directory)",
                String::from_utf8_lossy(p)
            )));
        }
    }
    Ok(out)
}

/// Full-depth collection of the BEFORE side under `root` (inclusive): the
/// base overlay merged with the delta patch at every level. Tree AND
/// Deleted entries recurse — a tombstone still exposes its committed base
/// children on the live side, and pending delta keys under one are exactly
/// the reachable orphans this collector exists for.
#[allow(dead_code)]
fn collect_before_subtree(
    out: &mut SparseDelta,
    base: &BTreeMap<Vec<u8>, Entry>,
    patch_at: &BTreeMap<Vec<u8>, Vec<(Vec<u8>, Entry)>>,
    root_path: Vec<u8>,
    root_entry: Entry,
) {
    let mut stack: Vec<(Vec<u8>, Entry)> = vec![(root_path, root_entry)];
    while let Some((p, e)) = stack.pop() {
        // Tree recurses outright; every other kind — Deleted included —
        // recurses only when committed base content or a pending patch
        // hides below it (kind-replaced dirs, tombstoned dirs with
        // children). A childless tombstone is a plain leaf: no recursion,
        // no `before_dirs` pollution.
        let recurse = e.kind == EntryKind::Tree
            || base_has_entries_below(base, &p)
            || patch_at.contains_key(&p);
        // Collected paths bypass the main work stack — count them as
        // visited or the phantom check would reject the very orphan delta
        // keys this collector exists to reach.
        out.visited_paths.insert(p.clone());
        out.before.insert(p.clone(), e);
        if !recurse {
            continue;
        }
        out.before_dirs.insert(p.clone());
        let dir = p.as_slice();
        let prefix = dir_prefix(dir);
        let mut kids: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
        for (full, ce) in base_direct_children(base, dir) {
            if let Some(name) = full.get(prefix.len()..) {
                kids.insert(name.to_vec(), ce);
            }
        }
        if let Some(patch) = patch_at.get(dir) {
            for (n, ce) in patch {
                kids.insert(n.clone(), *ce);
            }
        }
        for (n, ce) in kids {
            stack.push((join_child(dir, &n), ce));
        }
    }
}

/// Full-depth collection of the TARGET side under `root` (children
/// inclusive; the caller inserts the root entry itself). Every loaded dir
/// lands in `target_dir_hashes`; only Tree entries descend — matching
/// `build_base_map`, a committed tombstone never exposes a subtree.
#[allow(dead_code)]
fn collect_after_subtree(
    out: &mut SparseDelta,
    store: &ObjectStore,
    root_path: Vec<u8>,
    root_hash: Hash,
) -> Result<(), CasError> {
    let mut stack: Vec<(Vec<u8>, Hash)> = vec![(root_path, root_hash)];
    while let Some((p, h)) = stack.pop() {
        let (_body, entries) = load_tree_entries(store, &h)?;
        out.target_dir_hashes.insert(p.clone(), h);
        for (name, e) in entries {
            let child = join_child(p.as_slice(), &name);
            if e.kind == EntryKind::Tree {
                stack.push((child.clone(), e.hash));
            }
            out.after.insert(child, e);
        }
    }
    Ok(())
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
    let Some(h) = e.attrs else {
        return Ok(Vec::new());
    };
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
    matches!(
        kind,
        EntryKind::Device | EntryKind::Fifo | EntryKind::Socket
    )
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
    b.iter()
        .fold(String::with_capacity(b.len() * 2), |mut s, x| {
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
            0o040000 => DeltaOp::Mkdir {
                path,
                mode,
                uid,
                gid,
                xattrs,
            },
            0o100000 => DeltaOp::File {
                path,
                mode,
                uid,
                gid,
                xattrs,
            },
            0o120000 => DeltaOp::Symlink {
                path,
                uid,
                gid,
                xattrs,
            },
            other => unreachable!("kind masked to the three op kinds: {other:o}"),
        });
    }
    Ok(ops)
}

// `base_direct_children` is pub(crate) — the integration target
// (tests/tree_delta.rs) is a separate crate and cannot name it, so the
// oracle lives in-file, like working_tree's
// `for_each_child_matches_full_scan_filtered`.
#[cfg(test)]
mod base_direct_children_tests {
    use super::*;

    /// The oracle: full subtree range + direct-child filter, no skipping.
    fn naive(base: &BTreeMap<Vec<u8>, Entry>, dir: &[u8]) -> BTreeMap<Vec<u8>, Entry> {
        let prefix = if dir == b"/" {
            b"/".to_vec()
        } else {
            let mut p = dir.to_vec();
            p.push(b'/');
            p
        };
        base.range(prefix.clone()..)
            .take_while(|(p, _)| p.starts_with(&prefix))
            .filter(|(p, _)| match p.get(prefix.len()..) {
                Some(r) => !r.is_empty() && !r.contains(&b'/'),
                None => false,
            })
            .map(|(p, e)| (p.clone(), *e))
            .collect()
    }

    /// Distinct tags so the map equality also catches VALUE mixups, not
    /// just key mixups.
    fn e(kind: EntryKind, tag: u8) -> Entry {
        Entry {
            kind,
            hash: Hash([tag; 32]),
            mode: 0o644,
            uid: 1,
            gid: 2,
            attrs: None,
        }
    }

    fn build(pairs: &[(&[u8], Entry)]) -> BTreeMap<Vec<u8>, Entry> {
        pairs.iter().map(|(p, e)| (p.to_vec(), *e)).collect()
    }

    fn paths(m: &BTreeMap<Vec<u8>, Entry>) -> Vec<&[u8]> {
        m.keys().map(Vec::as_slice).collect()
    }

    /// The hint's ordering gauntlet at the top level, root and /a dirs:
    /// '-' (0x2d) sorts below '/' (0x2f), '/' below '0' (0x30) — the skip
    /// from /a/x to /a0 must not swallow the already-passed /a-b, and a
    /// '+' byte (0x2b) sibling sorts below the whole /a/ subtree.
    #[test]
    fn top_level_matrix_matches_naive() {
        let m = build(&[
            (b"/a", e(EntryKind::Tree, 1)),
            (b"/a+x", e(EntryKind::Blob, 2)),
            (b"/a-b", e(EntryKind::Blob, 3)),
            (b"/a-b/c", e(EntryKind::Blob, 4)),
            (b"/a/x", e(EntryKind::Blob, 5)),
            (b"/a0", e(EntryKind::Blob, 6)),
            (b"/b", e(EntryKind::Symlink, 7)),
        ]);
        assert_eq!(
            paths(&base_direct_children(&m, b"/")),
            vec![b"/a".as_slice(), b"/a+x", b"/a-b", b"/a0", b"/b"]
        );
        assert_eq!(base_direct_children(&m, b"/"), naive(&m, b"/"));
        assert_eq!(
            paths(&base_direct_children(&m, b"/a")),
            vec![b"/a/x".as_slice()]
        );
        assert_eq!(base_direct_children(&m, b"/a"), naive(&m, b"/a"));
        // `dir` itself is never its own child, and a childless / non-existent
        // dir yields nothing.
        assert!(!base_direct_children(&m, b"/a").contains_key(b"/a".as_slice()));
        assert!(base_direct_children(&m, b"/b").is_empty());
        assert!(base_direct_children(&m, b"/zz").is_empty());
    }

    /// Two levels of the same shape: /a/b, /a/b-c, /a/b-c/d, /a/b/e, /a/b0,
    /// /a/c — the /a/b/x skip lands on /a/b0, and /a/b-c must survive it.
    #[test]
    fn multi_level_matrix_matches_naive() {
        let m = build(&[
            (b"/a", e(EntryKind::Tree, 1)),
            (b"/a/b", e(EntryKind::Tree, 2)),
            (b"/a/b-c", e(EntryKind::Tree, 3)),
            (b"/a/b-c/d", e(EntryKind::Blob, 4)),
            (b"/a/b/e", e(EntryKind::Blob, 5)),
            (b"/a/b0", e(EntryKind::Blob, 6)),
            (b"/a/c", e(EntryKind::Blob, 7)),
        ]);
        assert_eq!(
            paths(&base_direct_children(&m, b"/a")),
            vec![b"/a/b".as_slice(), b"/a/b-c", b"/a/b0", b"/a/c"]
        );
        assert_eq!(base_direct_children(&m, b"/a"), naive(&m, b"/a"));
        assert_eq!(
            paths(&base_direct_children(&m, b"/a/b")),
            vec![b"/a/b/e".as_slice()]
        );
        assert_eq!(base_direct_children(&m, b"/a/b"), naive(&m, b"/a/b"));
        assert_eq!(
            paths(&base_direct_children(&m, b"/a/b-c")),
            vec![b"/a/b-c/d".as_slice()]
        );
        assert_eq!(base_direct_children(&m, b"/a/b-c"), naive(&m, b"/a/b-c"));
        assert_eq!(base_direct_children(&m, b"/"), naive(&m, b"/"));
    }

    #[test]
    fn empty_map_yields_no_children() {
        let m = BTreeMap::new();
        assert!(base_direct_children(&m, b"/").is_empty());
        assert!(base_direct_children(&m, b"/a").is_empty());
        assert_eq!(base_direct_children(&m, b"/"), naive(&m, b"/"));
    }

    /// Tombstones ride as children (the delete-vs-base-restore rule needs
    /// them) — including one BELOW a child dir, which must be skipped as a
    /// non-child without breaking the walk.
    #[test]
    fn deleted_entries_are_children_tombstones_below_are_not() {
        let m = build(&[
            (b"/a", e(EntryKind::Tree, 1)),
            (b"/a/gone", e(EntryKind::Deleted, 2)),
            (b"/a/live", e(EntryKind::Blob, 3)),
            (b"/a/sub", e(EntryKind::Tree, 4)),
            (b"/a/sub/inner", e(EntryKind::Deleted, 5)),
            (b"/kept-tombstone", e(EntryKind::Deleted, 6)),
        ]);
        let root = base_direct_children(&m, b"/");
        assert_eq!(paths(&root), vec![b"/a".as_slice(), b"/kept-tombstone"]);
        assert_eq!(
            root.get(b"/kept-tombstone".as_slice()).map(|x| x.kind),
            Some(EntryKind::Deleted)
        );
        assert_eq!(root, naive(&m, b"/"));
        let a = base_direct_children(&m, b"/a");
        assert_eq!(
            paths(&a),
            vec![b"/a/gone".as_slice(), b"/a/live", b"/a/sub"]
        );
        assert_eq!(
            a.get(b"/a/gone".as_slice()).map(|x| x.kind),
            Some(EntryKind::Deleted)
        );
        assert!(!a.contains_key(b"/a/sub/inner".as_slice()));
        assert_eq!(a, naive(&m, b"/a"));
    }

    /// Non-ASCII (and sub-'0') bytes: 0x01 < 0x2f < 0x7f < 0xc3 < 0xff —
    /// the skip from /\x01/y must land between /\x01 and /\x01z, and the
    /// non-UTF-8 siblings must not be lost.
    #[test]
    fn non_ascii_and_low_bytes_match_naive() {
        let m = build(&[
            (b"/\x01", e(EntryKind::Tree, 1)),
            (b"/\x01/y", e(EntryKind::Blob, 2)),
            (b"/\x01z", e(EntryKind::Blob, 3)),
            (b"/\x7f", e(EntryKind::Blob, 4)),
            (b"/\xc3\xa9", e(EntryKind::Blob, 5)),
            (b"/\xff\xfe", e(EntryKind::Tree, 6)),
            (b"/\xff\xfe/x", e(EntryKind::Blob, 7)),
        ]);
        assert_eq!(
            paths(&base_direct_children(&m, b"/")),
            vec![
                b"/\x01".as_slice(),
                b"/\x01z",
                b"/\x7f",
                b"/\xc3\xa9",
                b"/\xff\xfe"
            ]
        );
        assert_eq!(base_direct_children(&m, b"/"), naive(&m, b"/"));
        assert_eq!(
            paths(&base_direct_children(&m, b"/\x01")),
            vec![b"/\x01/y".as_slice()]
        );
        assert_eq!(base_direct_children(&m, b"/\x01"), naive(&m, b"/\x01"));
        assert_eq!(
            base_direct_children(&m, b"/\xff\xfe"),
            naive(&m, b"/\xff\xfe")
        );
    }

    /// Pathological remainders: a live "/" root entry, trailing slashes and
    /// double slashes — ignored as children, and their skip (child name "")
    /// must not swallow the direct sibling "/0" the bound lands on.
    #[test]
    fn root_self_and_malformed_paths_are_ignored() {
        let m = build(&[
            (b"/", e(EntryKind::Tree, 1)),
            (b"//x", e(EntryKind::Blob, 2)),
            (b"//y", e(EntryKind::Blob, 3)),
            (b"/0", e(EntryKind::Blob, 4)),
            (b"/f", e(EntryKind::Blob, 5)),
            (b"/f/", e(EntryKind::Blob, 6)),
            (b"/f//d", e(EntryKind::Blob, 7)),
        ]);
        assert_eq!(
            paths(&base_direct_children(&m, b"/")),
            vec![b"/0".as_slice(), b"/f"]
        );
        assert_eq!(base_direct_children(&m, b"/"), naive(&m, b"/"));
        assert!(base_direct_children(&m, b"/f").is_empty());
        assert_eq!(base_direct_children(&m, b"/f"), naive(&m, b"/f"));
    }

    /// 600 child dirs x3 under /hot, then deep-first siblings: every skip
    /// (one per child with a subtree) must re-seek to the next key without
    /// losing /hot+x, /hot-a, /hot-b or the /hot0../hotz run that sorts
    /// past the whole f… band.
    #[test]
    fn large_subtree_skips_lose_no_direct_sibling() {
        let pairs: Vec<(&[u8], Entry)> = vec![
            (b"/hot", e(EntryKind::Tree, 1)),
            (b"/hot+x", e(EntryKind::Blob, 2)),
            (b"/hot-a", e(EntryKind::Blob, 3)),
            (b"/hot-b", e(EntryKind::Tree, 4)),
            (b"/hot-b/c", e(EntryKind::Blob, 5)),
            (b"/hotz", e(EntryKind::Blob, 6)),
        ];
        let mut owned: Vec<(Vec<u8>, Entry)> = Vec::new();
        for i in 0..600u32 {
            let tag = (i % 240) as u8 + 7;
            owned.push((
                format!("/hot/f{i:04}").into_bytes(),
                e(EntryKind::Tree, tag),
            ));
            owned.push((
                format!("/hot/f{i:04}/g").into_bytes(),
                e(EntryKind::Blob, tag),
            ));
            owned.push((
                format!("/hot/f{i:04}/g/h").into_bytes(),
                e(EntryKind::Blob, tag),
            ));
        }
        for d in b'0'..=b'9' {
            owned.push((
                format!("/hot{}", d as char).into_bytes(),
                e(EntryKind::Blob, 9),
            ));
        }
        let m: BTreeMap<Vec<u8>, Entry> = pairs
            .iter()
            .map(|(p, e)| (p.to_vec(), *e))
            .chain(owned)
            .collect();

        let root = base_direct_children(&m, b"/");
        assert_eq!(root.len(), 15); // /hot, /hot+x, /hot-a, /hot-b, /hot0-9, /hotz
        assert_eq!(
            paths(&root),
            vec![
                b"/hot".as_slice(),
                b"/hot+x",
                b"/hot-a",
                b"/hot-b",
                b"/hot0",
                b"/hot1",
                b"/hot2",
                b"/hot3",
                b"/hot4",
                b"/hot5",
                b"/hot6",
                b"/hot7",
                b"/hot8",
                b"/hot9",
                b"/hotz",
            ]
        );
        assert_eq!(root, naive(&m, b"/"));
        let hot = base_direct_children(&m, b"/hot");
        assert_eq!(hot.len(), 600, "exactly the f0000..f0599 children");
        assert_eq!(hot, naive(&m, b"/hot"));
        let f0 = base_direct_children(&m, b"/hot/f0000");
        assert_eq!(paths(&f0), vec![b"/hot/f0000/g".as_slice()]);
        assert_eq!(f0, naive(&m, b"/hot/f0000"));
        assert_eq!(base_direct_children(&m, b"/hot-b"), naive(&m, b"/hot-b"));
    }
}

// `sparse_delta_live` is pub(crate) — same in-file-oracle reasoning as the
// base_direct_children_tests above: the integration target cannot name it,
// and the equality claim it must make ("sparse maps feed delta_of exactly
// like the full overlay maps") is checked against a legacy full-map
// pipeline built right here.
#[cfg(test)]
mod sparse_delta_live_tests {
    use super::*;
    use crate::hash::{object_hash, ZERO_HASH};
    use crate::ingest::ingest_v2;
    use crate::tree_serialize::{
        rebuild_working_tree, serialize_tree_v2, serialize_working_tree_v2,
    };
    use std::path::Path;

    fn blob(tag: &[u8], mode: u32) -> Entry {
        Entry {
            kind: EntryKind::Blob,
            hash: object_hash(b"blob", tag),
            mode,
            uid: 1,
            gid: 2,
            attrs: None,
        }
    }

    fn dir(hash: Hash) -> Entry {
        Entry {
            kind: EntryKind::Tree,
            hash,
            mode: 0o40755,
            uid: 1,
            gid: 2,
            attrs: None,
        }
    }

    fn tomb() -> Entry {
        Entry {
            kind: EntryKind::Deleted,
            hash: ZERO_HASH,
            mode: 0,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }

    fn write_tree(store: &ObjectStore, kids: &[(Vec<u8>, Entry)]) -> Hash {
        // v2 bodies keep uid/gid/attrs — v1 would strip them on reload.
        store
            .write_tree(&serialize_tree_v2(kids))
            .expect("write tree")
    }

    /// The legacy oracle's after-map: full target DFS (build_base_map's
    /// descent rule — Tree entries only).
    fn full_target_map(store: &ObjectStore, root: &Hash) -> BTreeMap<Vec<u8>, Entry> {
        let mut out = BTreeMap::new();
        let mut stack: Vec<(Vec<u8>, Hash)> = vec![(b"/".to_vec(), *root)];
        while let Some((dir, h)) = stack.pop() {
            let (_body, entries) = load_tree_entries(store, &h).expect("load tree");
            for (name, e) in entries {
                let child = join_child(dir.as_slice(), &name);
                if e.kind == EntryKind::Tree {
                    stack.push((child.clone(), e.hash));
                }
                out.insert(child, e);
            }
        }
        out
    }

    fn sig(ops: &[DeltaOp]) -> Vec<String> {
        ops.iter()
            .map(|o| match o {
                DeltaOp::Delete { path } => format!("delete {path}"),
                DeltaOp::Mkdir { path, mode, .. } => format!("mkdir {path} {:o}", *mode),
                DeltaOp::File { path, mode, .. } => format!("file {path} {:o}", *mode),
                DeltaOp::Symlink { path, .. } => format!("symlink {path}"),
            })
            .collect()
    }

    fn set(paths: &[&[u8]]) -> BTreeSet<Vec<u8>> {
        paths.iter().map(|p| p.to_vec()).collect()
    }

    fn paths(m: &BTreeMap<Vec<u8>, Entry>) -> Vec<&[u8]> {
        m.keys().map(Vec::as_slice).collect()
    }

    fn none_probe(p: &[u8]) -> io::Result<Option<BaseMeta>> {
        let _ = p;
        Ok(None)
    }

    /// The RAFS-shaped probe: `BaseMeta.mode` carries the file-type bits
    /// (`delta_of`'s Create::Base branch masks S_IFMT off of it), exactly
    /// what the daemon's base_probe answers from the RAFS metadata.
    fn rafs_probe(
        base: &BTreeMap<Vec<u8>, Entry>,
    ) -> impl FnMut(&[u8]) -> io::Result<Option<BaseMeta>> + '_ {
        move |p: &[u8]| {
            Ok(base
                .get(p)
                .filter(|e| e.kind != EntryKind::Deleted)
                .map(|e| BaseMeta {
                    mode: match e.kind {
                        EntryKind::Tree => 0o040000 | (e.mode & 0o7777),
                        EntryKind::Symlink => 0o120000 | (e.mode & 0o7777),
                        _ => 0o100000 | (e.mode & 0o7777),
                    },
                    uid: e.uid,
                    gid: e.gid,
                }))
        }
    }

    fn store_tmp() -> (tempfile::TempDir, ObjectStore) {
        let d = tempfile::tempdir().expect("tempdir");
        let s = ObjectStore::new_pack(&d.path().join("store"));
        s.init_layout().expect("init layout");
        (d, s)
    }

    /// Same root + empty delta: the trees are pointwise identical, the walk
    /// must return without a SINGLE target read. Proven destructively: the
    /// whole store directory is removed first — any read would fail.
    #[test]
    fn same_root_empty_delta_reads_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store_path = tmp.path().join("store");
        let store = ObjectStore::new(&store_path);
        store.init_layout().expect("init layout");
        let x = blob(b"x", 0o644);
        let root = write_tree(&store, &[(b"x".to_vec(), x)]);
        let snapshot = LiveTreeSnapshot {
            base_root: root,
            base: Arc::new(BTreeMap::from([(b"/x".to_vec(), x)])),
            delta: BTreeMap::new(),
        };
        std::fs::remove_dir_all(&store_path).expect("remove store");
        let out = sparse_delta_live(&snapshot, &root, &store)
            .expect("same root + empty delta must not read the target");
        assert!(out.before.is_empty());
        assert!(out.after.is_empty());
        assert_eq!(
            out.target_dir_hashes,
            BTreeMap::from([(b"/".to_vec(), root)])
        );
        assert!(out.visited_paths.is_empty());
        assert!(out.before_dirs.is_empty());
    }

    /// One leaf changed (+ one added): only the leaf's target ancestors are
    /// read (/b is never loaded), and sparse-fed delta_of equals legacy
    /// full-map delta_of op for op, order included.
    #[test]
    fn single_leaf_reads_only_ancestors_and_ops_match_full_maps() {
        let (_d, store) = store_tmp();
        let f1 = blob(b"f1", 0o644);
        let f2 = blob(b"f2", 0o600);
        let g = blob(b"g", 0o644);
        let keep = blob(b"keep", 0o644);
        let ha_old = write_tree(&store, &[(b"f".to_vec(), f1)]);
        let ha_new = write_tree(&store, &[(b"f".to_vec(), f2), (b"g".to_vec(), g)]);
        let hb = write_tree(&store, &[(b"keep".to_vec(), keep)]);
        let base_root = write_tree(
            &store,
            &[(b"a".to_vec(), dir(ha_old)), (b"b".to_vec(), dir(hb))],
        );
        let target_root = write_tree(
            &store,
            &[(b"a".to_vec(), dir(ha_new)), (b"b".to_vec(), dir(hb))],
        );
        let base = BTreeMap::from([
            (b"/a".to_vec(), dir(ha_old)),
            (b"/a/f".to_vec(), f1),
            (b"/b".to_vec(), dir(hb)),
            (b"/b/keep".to_vec(), keep),
        ]);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta: BTreeMap::new(),
        };
        let out = sparse_delta_live(&snapshot, &target_root, &store).expect("sparse delta");
        // exactly the changed leaf's ancestors — /b's target subtree unread
        assert_eq!(
            out.target_dir_hashes,
            BTreeMap::from([(b"/".to_vec(), target_root), (b"/a".to_vec(), ha_new)])
        );
        assert_eq!(
            out.before,
            BTreeMap::from([(b"/a".to_vec(), dir(ha_old)), (b"/a/f".to_vec(), f1)]),
            "the changed dir and its old leaf ride `before`"
        );
        assert_eq!(
            out.after,
            BTreeMap::from([
                (b"/a".to_vec(), dir(ha_new)),
                (b"/a/f".to_vec(), f2),
                (b"/a/g".to_vec(), g),
            ])
        );
        assert_eq!(out.visited_paths, set(&[b"/a", b"/a/f", b"/a/g", b"/b"]));
        assert_eq!(out.before_dirs, set(&[b"/", b"/a"]));

        let sparse_ops = delta_of(&store, &out.before, &out.after, &mut none_probe)
            .expect("sparse-fed delta_of");
        let full_after = full_target_map(&store, &target_root);
        let legacy_ops =
            delta_of(&store, &base, &full_after, &mut none_probe).expect("legacy delta_of");
        assert_eq!(sig(&sparse_ops), sig(&legacy_ops));
        assert_eq!(sig(&sparse_ops), vec!["file /a/f 600", "file /a/g 644"]);
    }

    /// A tombstoned /a over a committed base `/a{sub{g}}`, target without
    /// /a: /a/sub/g must be collected full-depth (the hidden base content
    /// is live on the before side) — the None probe then yields the elided
    /// Delete and the RAFS probe the Create::Base restores, and legacy full
    /// maps agree under both probes.
    #[test]
    fn tombstoned_dir_collects_full_depth_delete_and_base_restore() {
        let (_d, store) = store_tmp();
        let g = blob(b"g", 0o644);
        let hs = write_tree(&store, &[(b"g".to_vec(), g)]);
        let ha = write_tree(&store, &[(b"sub".to_vec(), dir(hs))]);
        let target_root = write_tree(&store, &[]);
        let base = BTreeMap::from([
            (b"/a".to_vec(), dir(ha)),
            (b"/a/sub".to_vec(), dir(hs)),
            (b"/a/sub/g".to_vec(), g),
        ]);
        let delta = BTreeMap::from([(b"/a".to_vec(), tomb())]);
        let base_root = write_tree(&store, &[(b"a".to_vec(), dir(ha))]);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta: delta.clone(),
        };
        let out = sparse_delta_live(&snapshot, &target_root, &store).expect("sparse delta");
        assert_eq!(out.before, delta_merges(&base, &delta), "full-depth before");
        assert!(out.after.is_empty());
        assert_eq!(out.visited_paths, set(&[b"/a", b"/a/sub", b"/a/sub/g"]));
        assert_eq!(
            out.target_dir_hashes,
            BTreeMap::from([(b"/".to_vec(), target_root)])
        );
        assert_eq!(out.before_dirs, set(&[b"/", b"/a", b"/a/sub"]));
        assert_eq!(
            out.before.get(b"/a".as_slice()).map(|e| (e.kind, e.hash)),
            Some((EntryKind::Deleted, ZERO_HASH)),
            "tombstone rides verbatim — ZERO preserved"
        );

        // delta-only oracle form: the hidden base content is deleted
        // (elided to the topmost), the tombstone-vs-absent pair is silent.
        let sparse_ops =
            delta_of(&store, &out.before, &out.after, &mut none_probe).expect("none probe");
        assert_eq!(sig(&sparse_ops), vec!["delete /a/sub"]);
        // RAFS form: the control plane serves the base entries — restores.
        let sparse_rafs = delta_of(
            &store,
            &out.before,
            &out.after,
            &mut rafs_probe(snapshot.base.as_ref()),
        )
        .expect("rafs");
        assert_eq!(
            sig(&sparse_rafs),
            vec!["mkdir /a 755", "mkdir /a/sub 755", "file /a/sub/g 644"]
        );

        // legacy full maps agree under both probes
        let full_before = delta_merges(&base, &delta);
        let full_after = BTreeMap::new();
        assert_eq!(
            sig(&delta_of(&store, &out.before, &out.after, &mut none_probe).expect("s2")),
            sig(&delta_of(&store, &full_before, &full_after, &mut none_probe).expect("l2")),
        );
        assert_eq!(
            sig(&delta_of(
                &store,
                &out.before,
                &out.after,
                &mut rafs_probe(snapshot.base.as_ref())
            )
            .expect("s3")),
            sig(&delta_of(
                &store,
                &full_before,
                &full_after,
                &mut rafs_probe(snapshot.base.as_ref())
            )
            .expect("l3")),
        );
    }

    fn delta_merges(
        base: &BTreeMap<Vec<u8>, Entry>,
        delta: &BTreeMap<Vec<u8>, Entry>,
    ) -> BTreeMap<Vec<u8>, Entry> {
        let mut m = base.clone();
        for (p, e) in delta {
            if p.as_slice() == b"/" {
                continue;
            }
            m.insert(p.clone(), *e);
        }
        m
    }

    /// Malformed and unreachable delta keys are refused loudly — never
    /// silently merged (//f0 would collide with /f0) and never dropped.
    #[test]
    fn malformed_and_unreachable_delta_keys_are_unsupported() {
        let (_d, store) = store_tmp();
        let b = blob(b"b", 0o644);
        let root = write_tree(&store, &[]);

        // "//f0" and "/f0" together: the empty component is refused upfront
        let bad = LiveTreeSnapshot {
            base_root: root,
            base: Arc::new(BTreeMap::new()),
            delta: BTreeMap::from([(b"//f0".to_vec(), b), (b"/f0".to_vec(), b)]),
        };
        let e = sparse_delta_live(&bad, &root, &store).expect_err("//f0 refused");
        assert!(matches!(e, CasError::InvalidInput(_)), "{e}");
        assert!(format!("{e}").contains("//f0"), "{e}");

        // interior empty component
        let bad = LiveTreeSnapshot {
            base_root: root,
            base: Arc::new(BTreeMap::new()),
            delta: BTreeMap::from([(b"/a//b".to_vec(), b)]),
        };
        let e = sparse_delta_live(&bad, &root, &store).expect_err("/a//b refused");
        assert!(matches!(e, CasError::InvalidInput(_)), "{e}");

        // delta key under a non-dir: the parent is a Blob on both sides
        let base = BTreeMap::from([(b"/d".to_vec(), b)]);
        let target_root = write_tree(&store, &[(b"d".to_vec(), b)]);
        let bad = LiveTreeSnapshot {
            base_root: root,
            base: Arc::new(base),
            delta: BTreeMap::from([(b"/d/f".to_vec(), b)]),
        };
        let e = sparse_delta_live(&bad, &target_root, &store).expect_err("blob parent");
        assert!(matches!(e, CasError::InvalidInput(_)), "{e}");
        assert!(format!("{e}").contains("/d/f"), "{e}");

        // delta key under an absent parent, target provides the name as a
        // file: caught at the work item
        let target_root = write_tree(&store, &[(b"d".to_vec(), b)]);
        let bad = LiveTreeSnapshot {
            base_root: root,
            base: Arc::new(BTreeMap::new()),
            delta: BTreeMap::from([(b"/d/f".to_vec(), b)]),
        };
        let e = sparse_delta_live(&bad, &target_root, &store).expect_err("absent parent");
        assert!(matches!(e, CasError::InvalidInput(_)), "{e}");

        // ...and the phantom flavor: nothing enumerates the parent at all
        let target_root = write_tree(&store, &[]);
        let e = sparse_delta_live(&bad, &target_root, &store).expect_err("phantom");
        assert!(matches!(e, CasError::InvalidInput(_)), "{e}");
        assert!(format!("{e}").contains("/d/f"), "{e}");
    }

    /// Metadata-only change (same blob bytes, new mode) is collected and
    /// replays as the mode op; differing attrs hashes over identical guest
    /// xattrs are collected but op-free; a bare "/" delta key is ignored.
    #[test]
    fn metadata_only_attrs_identity_and_root_delta_key() {
        let (_d, store) = store_tmp();

        // metadata-only: same blob hash, mode 644 -> 600, leaf — no descend
        let m644 = blob(b"m", 0o644);
        let m600 = blob(b"m", 0o600);
        let base_root = write_tree(&store, &[(b"m".to_vec(), m644)]);
        let target_root = write_tree(&store, &[(b"m".to_vec(), m600)]);
        let base = BTreeMap::from([(b"/m".to_vec(), m644)]);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta: BTreeMap::new(),
        };
        let out = sparse_delta_live(&snapshot, &target_root, &store).expect("sparse delta");
        assert_eq!(
            out.target_dir_hashes,
            BTreeMap::from([(b"/".to_vec(), target_root)]),
            "a leaf change never descends"
        );
        assert_eq!(out.before, BTreeMap::from([(b"/m".to_vec(), m644)]));
        assert_eq!(out.after, BTreeMap::from([(b"/m".to_vec(), m600)]));
        let sparse_ops = delta_of(&store, &out.before, &out.after, &mut none_probe).expect("ops");
        let legacy_ops = delta_of(
            &store,
            &base,
            &full_target_map(&store, &target_root),
            &mut none_probe,
        )
        .expect("legacy ops");
        assert_eq!(sig(&sparse_ops), sig(&legacy_ops));
        assert_eq!(sig(&sparse_ops), vec!["file /m 600"]);

        // attrs hash differs, decoded guest xattrs identical: collected
        // into the maps (six fields differ), yet op-free
        use crate::attrs::{write_attrs_block, AttrsBlock};
        let a1 = write_attrs_block(
            &store,
            &AttrsBlock {
                xattrs: vec![(b"user.p".to_vec(), b"v".to_vec())],
                device: None,
                inode_id: Some(Hash([1; 32])),
            },
        )
        .expect("attrs 1");
        let a2 = write_attrs_block(
            &store,
            &AttrsBlock {
                xattrs: vec![(b"user.p".to_vec(), b"v".to_vec())],
                device: None,
                inode_id: Some(Hash([2; 32])),
            },
        )
        .expect("attrs 2");
        let x1 = Entry {
            attrs: Some(a1),
            ..blob(b"x", 0o644)
        };
        let x2 = Entry {
            attrs: Some(a2),
            ..blob(b"x", 0o644)
        };
        let base_root = write_tree(&store, &[(b"x".to_vec(), x1)]);
        let target_root = write_tree(&store, &[(b"x".to_vec(), x2)]);
        let base = BTreeMap::from([(b"/x".to_vec(), x1)]);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta: BTreeMap::new(),
        };
        let out = sparse_delta_live(&snapshot, &target_root, &store).expect("sparse delta");
        assert_eq!(out.before, BTreeMap::from([(b"/x".to_vec(), x1)]));
        assert_eq!(out.after, BTreeMap::from([(b"/x".to_vec(), x2)]));
        assert!(
            delta_of(&store, &out.before, &out.after, &mut none_probe)
                .expect("attrs ops")
                .is_empty(),
            "an inode-id re-mint is not a change"
        );

        // a bare "/" delta key is ignored — the root is not an entry. The
        // key also suppresses the same-root shortcut (delta non-empty), so
        // the walk runs, compares, and still prunes everything: identical
        // trees, empty maps, no ops.
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta: BTreeMap::from([(b"/".to_vec(), tomb())]),
        };
        let out = sparse_delta_live(&snapshot, &base_root, &store).expect("root key");
        assert!(out.before.is_empty());
        assert!(out.after.is_empty());
        assert_eq!(
            out.target_dir_hashes,
            BTreeMap::from([(b"/".to_vec(), base_root)])
        );
        assert!(delta_of(&store, &out.before, &out.after, &mut none_probe)
            .expect("root-key ops")
            .is_empty());
    }

    /// base `/a{sub{g}}` overwritten by a delta Blob: the committed base
    /// children below the kind-replaced entry are still live on the before
    /// side and must ride `before` full-depth — with the target absent the
    /// whole lot deletes (elided to /a), with the target showing the very
    /// same blob the equal pair must NOT prune the hidden children away.
    #[test]
    fn kind_replaced_dir_collects_hidden_base_children() {
        let (_d, store) = store_tmp();
        let g = blob(b"g", 0o644);
        let hs = write_tree(&store, &[(b"g".to_vec(), g)]);
        let h_full = write_tree(&store, &[(b"sub".to_vec(), dir(hs))]);
        let repl = blob(b"repl", 0o644);
        let base = BTreeMap::from([
            (b"/a".to_vec(), dir(h_full)),
            (b"/a/sub".to_vec(), dir(hs)),
            (b"/a/sub/g".to_vec(), g),
        ]);
        let delta = BTreeMap::from([(b"/a".to_vec(), repl)]);
        let base_root = write_tree(&store, &[(b"a".to_vec(), dir(h_full))]);
        let full_before = delta_merges(&base, &delta);

        // target without /a: everything before-only deletes, elided to /a
        let target_root = write_tree(&store, &[]);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta: delta.clone(),
        };
        let out = sparse_delta_live(&snapshot, &target_root, &store).expect("sparse delta");
        assert_eq!(
            out.before, full_before,
            "/a/sub/g must appear full-depth, not just /a"
        );
        assert!(out.after.is_empty());
        let sparse_ops = delta_of(&store, &out.before, &out.after, &mut none_probe).expect("ops");
        let legacy_ops =
            delta_of(&store, &full_before, &BTreeMap::new(), &mut none_probe).expect("legacy ops");
        assert_eq!(sig(&sparse_ops), sig(&legacy_ops));
        assert_eq!(sig(&sparse_ops), vec!["delete /a"]);

        // target shows the very same blob: the equal pair must not prune —
        // the hidden base children still delete (under the new /a blob)
        let target_root = write_tree(&store, &[(b"a".to_vec(), repl)]);
        let out = sparse_delta_live(&snapshot, &target_root, &store).expect("sparse delta");
        assert_eq!(out.before, full_before);
        assert_eq!(out.after, BTreeMap::from([(b"/a".to_vec(), repl)]));
        let sparse_ops = delta_of(&store, &out.before, &out.after, &mut none_probe).expect("ops");
        let legacy_ops = delta_of(
            &store,
            &full_before,
            &full_target_map(&store, &target_root),
            &mut none_probe,
        )
        .expect("legacy ops");
        assert_eq!(sig(&sparse_ops), sig(&legacy_ops));
        assert_eq!(sig(&sparse_ops), vec!["delete /a/sub"]);
    }

    /// base `/a{sub{g}}` recreated in the delta as the EMPTY tree whose
    /// hash equals the target's `/a`: the equal pair cannot prune (the
    /// recreated hash does not recertify the committed base children) and
    /// must descend — /a itself is identical on both sides (no entry, no
    /// op) while the old children still surface for their deletes.
    #[test]
    fn recreated_tree_with_target_equal_hash_yields_old_children() {
        let (_d, store) = store_tmp();
        let g = blob(b"g", 0o644);
        let hs = write_tree(&store, &[(b"g".to_vec(), g)]);
        let h_full = write_tree(&store, &[(b"sub".to_vec(), dir(hs))]);
        let h_empty = write_tree(&store, &[]);
        let base = BTreeMap::from([
            (b"/a".to_vec(), dir(h_full)),
            (b"/a/sub".to_vec(), dir(hs)),
            (b"/a/sub/g".to_vec(), g),
        ]);
        let delta = BTreeMap::from([(b"/a".to_vec(), dir(h_empty))]);
        let base_root = write_tree(&store, &[(b"a".to_vec(), dir(h_full))]);
        let target_root = write_tree(&store, &[(b"a".to_vec(), dir(h_empty))]);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base),
            delta,
        };
        let out = sparse_delta_live(&snapshot, &target_root, &store).expect("sparse delta");
        assert_eq!(
            out.before,
            BTreeMap::from([(b"/a/sub".to_vec(), dir(hs)), (b"/a/sub/g".to_vec(), g),]),
            "old children survive the equal-looking pair"
        );
        assert!(out.after.is_empty());
        assert_eq!(
            out.target_dir_hashes,
            BTreeMap::from([(b"/".to_vec(), target_root), (b"/a".to_vec(), h_empty)])
        );
        let sparse_ops = delta_of(&store, &out.before, &out.after, &mut none_probe).expect("ops");
        let legacy_ops = delta_of(
            &store,
            &delta_merges(
                &BTreeMap::from([
                    (b"/a".to_vec(), dir(h_full)),
                    (b"/a/sub".to_vec(), dir(hs)),
                    (b"/a/sub/g".to_vec(), g),
                ]),
                &BTreeMap::from([(b"/a".to_vec(), dir(h_empty))]),
            ),
            &full_target_map(&store, &target_root),
            &mut none_probe,
        )
        .expect("legacy ops");
        assert_eq!(sig(&sparse_ops), sig(&legacy_ops));
        assert_eq!(sig(&sparse_ops), vec!["delete /a/sub"]);
    }

    /// A metadata-only Tree change (same hash) never descends but its
    /// target hash still lands in `target_dir_hashes`; a delta updating
    /// only the metadata of an otherwise identical Tree recertifies the
    /// subtree — no blocker, equal pair prunes, zero ops.
    #[test]
    fn metadata_only_tree_records_target_dir_hash() {
        let (_d, store) = store_tmp();
        let fblob = blob(b"f", 0o644);
        let h_d = write_tree(&store, &[(b"f".to_vec(), fblob)]);
        let d755 = dir(h_d);
        let d700 = Entry {
            mode: 0o40700,
            ..d755
        };
        let base = BTreeMap::from([(b"/d".to_vec(), d755), (b"/d/f".to_vec(), fblob)]);
        let base_root = write_tree(&store, &[(b"d".to_vec(), d755)]);
        let target_root = write_tree(&store, &[(b"d".to_vec(), d700)]);

        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta: BTreeMap::new(),
        };
        let out = sparse_delta_live(&snapshot, &target_root, &store).expect("sparse delta");
        assert_eq!(
            out.target_dir_hashes,
            BTreeMap::from([(b"/".to_vec(), target_root), (b"/d".to_vec(), h_d)]),
            "metadata-only Tree records its target hash without descending"
        );
        assert_eq!(out.before, BTreeMap::from([(b"/d".to_vec(), d755)]));
        assert_eq!(out.after, BTreeMap::from([(b"/d".to_vec(), d700)]));
        let sparse_ops = delta_of(&store, &out.before, &out.after, &mut none_probe).expect("ops");
        let legacy_ops = delta_of(
            &store,
            &base,
            &full_target_map(&store, &target_root),
            &mut none_probe,
        )
        .expect("legacy ops");
        assert_eq!(sig(&sparse_ops), sig(&legacy_ops));
        assert_eq!(sig(&sparse_ops), vec!["mkdir /d 700"]);

        // delta metadata update over the same hash: recertified, prunable
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base),
            delta: BTreeMap::from([(b"/d".to_vec(), d700)]),
        };
        let out = sparse_delta_live(&snapshot, &target_root, &store).expect("sparse delta");
        assert!(out.before.is_empty());
        assert!(out.after.is_empty());
        assert!(delta_of(&store, &out.before, &out.after, &mut none_probe)
            .expect("ops")
            .is_empty());
    }

    /// A delta Tree revived over a (deliberately malformed) base Blob that
    /// still carries children: the blocker forces the descent and the base
    /// orphans collect full-depth — never pruned away by the equal pair.
    #[test]
    fn revived_tree_over_base_blob_children_descends_full_depth() {
        let (_d, store) = store_tmp();
        let h_empty = write_tree(&store, &[]);
        let junk = blob(b"junk", 0o644);
        let junk2 = blob(b"junk2", 0o644);
        let base = BTreeMap::from([(b"/d".to_vec(), junk), (b"/d/f".to_vec(), junk2)]);
        let delta = BTreeMap::from([(b"/d".to_vec(), dir(h_empty))]);
        let base_root = write_tree(&store, &[]);
        let target_root = write_tree(&store, &[(b"d".to_vec(), dir(h_empty))]);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta,
        };
        let out = sparse_delta_live(&snapshot, &target_root, &store).expect("sparse delta");
        assert_eq!(out.before, BTreeMap::from([(b"/d/f".to_vec(), junk2)]));
        assert!(out.after.is_empty());
        assert_eq!(out.visited_paths, set(&[b"/d", b"/d/f"]));
        let sparse_ops = delta_of(&store, &out.before, &out.after, &mut none_probe).expect("ops");
        let legacy_ops = delta_of(
            &store,
            &delta_merges(&base, &BTreeMap::from([(b"/d".to_vec(), dir(h_empty))])),
            &full_target_map(&store, &target_root),
            &mut none_probe,
        )
        .expect("legacy ops");
        assert_eq!(sig(&sparse_ops), sig(&legacy_ops));
        assert_eq!(sig(&sparse_ops), vec!["delete /d/f"]);
    }

    /// A delta Blob over base `/a{sub{g}}` with a Tree target: the hidden
    /// base children ride `before` alongside the replacement, the target's
    /// own subtree rides `after` — the /a kind replacement deletes the old
    /// subtree (elided) and recreates the target dir with its new child.
    #[test]
    fn blob_over_base_dir_with_tree_target_keeps_both_sides() {
        let (_d, store) = store_tmp();
        let g = blob(b"g", 0o644);
        let hs = write_tree(&store, &[(b"g".to_vec(), g)]);
        let h_full = write_tree(&store, &[(b"sub".to_vec(), dir(hs))]);
        let repl = blob(b"repl", 0o644);
        let new = blob(b"new", 0o644);
        let h_t = write_tree(&store, &[(b"new".to_vec(), new)]);
        let base = BTreeMap::from([
            (b"/a".to_vec(), dir(h_full)),
            (b"/a/sub".to_vec(), dir(hs)),
            (b"/a/sub/g".to_vec(), g),
        ]);
        let delta = BTreeMap::from([(b"/a".to_vec(), repl)]);
        let base_root = write_tree(&store, &[(b"a".to_vec(), dir(h_full))]);
        let target_root = write_tree(&store, &[(b"a".to_vec(), dir(h_t))]);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta,
        };
        let out = sparse_delta_live(&snapshot, &target_root, &store).expect("sparse delta");
        assert_eq!(
            out.before,
            BTreeMap::from([
                (b"/a".to_vec(), repl),
                (b"/a/sub".to_vec(), dir(hs)),
                (b"/a/sub/g".to_vec(), g),
            ]),
            "the base children under the replacement must not be dropped"
        );
        assert_eq!(
            out.after,
            BTreeMap::from([(b"/a".to_vec(), dir(h_t)), (b"/a/new".to_vec(), new)])
        );
        let sparse_ops = delta_of(&store, &out.before, &out.after, &mut none_probe).expect("ops");
        let legacy_ops = delta_of(
            &store,
            &delta_merges(&base, &BTreeMap::from([(b"/a".to_vec(), repl)])),
            &full_target_map(&store, &target_root),
            &mut none_probe,
        )
        .expect("legacy ops");
        assert_eq!(sig(&sparse_ops), sig(&legacy_ops));
        assert_eq!(
            sig(&sparse_ops),
            vec!["delete /a", "mkdir /a 755", "file /a/new 644"]
        );
    }

    /// The same before-side Blob carrying base children against a
    /// different-Blob target: kind is unchanged so /a itself only updates,
    /// while the orphaned base children still collect full-depth and delete
    /// beneath the updated entry.
    #[test]
    fn blob_over_base_dir_with_blob_target_still_collects_base_children() {
        let (_d, store) = store_tmp();
        let g = blob(b"g", 0o644);
        let hs = write_tree(&store, &[(b"g".to_vec(), g)]);
        let h_full = write_tree(&store, &[(b"sub".to_vec(), dir(hs))]);
        let repl = blob(b"repl", 0o644);
        let repl2 = blob(b"repl2", 0o600);
        let base = BTreeMap::from([
            (b"/a".to_vec(), dir(h_full)),
            (b"/a/sub".to_vec(), dir(hs)),
            (b"/a/sub/g".to_vec(), g),
        ]);
        let delta = BTreeMap::from([(b"/a".to_vec(), repl)]);
        let base_root = write_tree(&store, &[(b"a".to_vec(), dir(h_full))]);
        let target_root = write_tree(&store, &[(b"a".to_vec(), repl2)]);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta,
        };
        let out = sparse_delta_live(&snapshot, &target_root, &store).expect("sparse delta");
        assert_eq!(
            out.before,
            BTreeMap::from([
                (b"/a".to_vec(), repl),
                (b"/a/sub".to_vec(), dir(hs)),
                (b"/a/sub/g".to_vec(), g),
            ])
        );
        assert_eq!(out.after, BTreeMap::from([(b"/a".to_vec(), repl2)]));
        let sparse_ops = delta_of(&store, &out.before, &out.after, &mut none_probe).expect("ops");
        let legacy_ops = delta_of(
            &store,
            &delta_merges(&base, &BTreeMap::from([(b"/a".to_vec(), repl)])),
            &full_target_map(&store, &target_root),
            &mut none_probe,
        )
        .expect("legacy ops");
        assert_eq!(sig(&sparse_ops), sig(&legacy_ops));
        assert_eq!(sig(&sparse_ops), vec!["delete /a/sub", "file /a 600"]);
    }

    // ==================== production-shaped differential oracle ====================
    //
    // The random cases build BOTH sides through the real pipeline: ingest →
    // serialize → rebuild (authoritative base + root identity) → live
    // WorkingTree mutators (upsert/remove = the guest's create/write/unlink/
    // rename surface) → merkle_snapshot. The oracle compares sparse→delta_of
    // against the full-overlay pipeline as DeltaOp values (not sig strings)
    // and additionally checks the surgical precondition: deleting
    // sparse.before's keys from the before overlay and inserting sparse.after
    // must reproduce the committed target map exactly.

    /// The oracle verdict for one (snapshot, target) pair: ordered ops equal
    /// to the full-map pipeline, and the before map transformed by the
    /// sparse diff equals the target map. Returns the sparse diff for
    /// targeted assertions.
    #[allow(clippy::panic)]
    fn assert_sparse_equals_legacy(
        store: &ObjectStore,
        snapshot: &LiveTreeSnapshot,
        target_root: &Hash,
        before_full: &BTreeMap<Vec<u8>, Entry>,
        ctx: &str,
    ) -> SparseDelta {
        let sparse = match sparse_delta_live(snapshot, target_root, store) {
            Ok(s) => s,
            Err(e) => panic!("{ctx}: sparse failed: {e}"),
        };
        let legacy_after = full_target_map(store, target_root);
        let s_ops =
            delta_of(store, &sparse.before, &sparse.after, &mut none_probe).expect("sparse ops");
        let l_ops =
            delta_of(store, before_full, &legacy_after, &mut none_probe).expect("legacy ops");
        assert_eq!(
            s_ops, l_ops,
            "{ctx}: ordered ops must match the full-map pipeline"
        );
        let mut applied = before_full.clone();
        for k in sparse.before.keys() {
            applied.remove(k);
        }
        for (k, v) in &sparse.after {
            applied.insert(k.clone(), *v);
        }
        assert_eq!(
            applied, legacy_after,
            "{ctx}: before map ⊖ sparse.before ∪ sparse.after must equal the target map"
        );
        sparse
    }

    fn ingest_fixture(dir: &Path) {
        std::fs::create_dir_all(dir.join("d1/sub")).expect("mkdir");
        std::fs::create_dir_all(dir.join("d2")).expect("mkdir");
        std::fs::write(dir.join("d1/f1"), b"f1\n").expect("write");
        std::fs::write(dir.join("d1/f2"), b"f2\n").expect("write");
        std::fs::write(dir.join("d1/sub/g1"), b"g1\n").expect("write");
        std::fs::write(dir.join("d2/keep"), b"keep\n").expect("write");
        std::fs::write(dir.join("top"), b"top\n").expect("write");
    }

    /// ingest → commit → rebuild: the production committed-tree shape
    /// (authoritative base, root identity, reborn reuse cache).
    fn production_tree(store: &ObjectStore, fixture: &Path) -> (WorkingTree, Hash) {
        let wt = WorkingTree::new();
        ingest_v2(fixture, store, &wt).expect("ingest");
        let root = serialize_working_tree_v2(&wt, store, &mut Vec::new(), None).expect("commit");
        rebuild_working_tree(&root, store, &wt).expect("rebuild");
        (wt, root)
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum DirState {
        Live,
        /// base-backed dir hidden by a delta tombstone: not live, but still
        /// enumerable — delta keys under it are reachable through the
        /// Deleted-path collector, so creates under it stay legal.
        Hidden,
    }

    /// The generator's mirror of the live overlay: which files exist, which
    /// dirs are enumerable/live. It only steers generation — every oracle
    /// reads the actual WorkingTree.
    struct Mirror {
        files: Vec<Vec<u8>>,
        dirs: Vec<(Vec<u8>, bool /* base-backed */, DirState)>,
    }

    fn initial_mirror() -> Mirror {
        Mirror {
            files: vec![
                b"/d1/f1".to_vec(),
                b"/d1/f2".to_vec(),
                b"/d1/sub/g1".to_vec(),
                b"/d2/keep".to_vec(),
                b"/top".to_vec(),
            ],
            dirs: vec![
                (b"/".to_vec(), true, DirState::Live),
                (b"/d1".to_vec(), true, DirState::Live),
                (b"/d1/sub".to_vec(), true, DirState::Live),
                (b"/d2".to_vec(), true, DirState::Live),
            ],
        }
    }

    struct Lcg(u64);

    impl Lcg {
        fn new(seed: u64) -> Self {
            Lcg(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1))
        }

        fn draw(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.draw() % n.max(1)
        }
    }

    fn pick_dir_index(mirror: &Mirror, rng: &mut Lcg, live_only: bool) -> Option<usize> {
        let cands: Vec<usize> = mirror
            .dirs
            .iter()
            .enumerate()
            .filter(|(_, (p, _, s))| {
                *s != DirState::Hidden
                    && (!live_only || (*s == DirState::Live && p.as_slice() != b"/"))
            })
            .map(|(i, _)| i)
            .collect();
        if cands.is_empty() {
            None
        } else {
            let idx = rng.below(cands.len() as u64) as usize;
            Some(*cands.get(idx)?)
        }
    }

    fn gen_blob(path: &[u8], rng: &mut Lcg) -> Entry {
        Entry {
            kind: EntryKind::Blob,
            hash: object_hash(b"gen", path),
            mode: 0o600 | rng.below(0o77) as u32,
            uid: 1,
            gid: 2,
            attrs: None,
        }
    }

    fn gen_dir(path: &[u8]) -> Entry {
        Entry {
            kind: EntryKind::Tree,
            hash: object_hash(b"gend", path),
            mode: 0o40755,
            uid: 1,
            gid: 2,
            attrs: None,
        }
    }

    /// One deterministic mutation through the real mutators. The mirror
    /// keeps every generated delta key reachable (creates only under
    /// enumerable dirs; rm -rf style dir deletes tombstone base descendants
    /// and erase delta-only ones) so the sparse walk can never legitimately
    /// refuse a case.
    #[allow(clippy::panic)]
    fn apply_random_op(
        wt: &WorkingTree,
        rng: &mut Lcg,
        mirror: &mut Mirror,
        salt: &mut u32,
        seed: u64,
    ) {
        *salt += 1;
        match rng.below(9) {
            // create file
            0 | 1 => {
                let Some((parent, _, _)) = pick_dir_index(mirror, rng, false)
                    .and_then(|i| mirror.dirs.get(i))
                    .cloned()
                else {
                    return;
                };
                let p = join_child(&parent, format!("gen{salt}").as_bytes());
                wt.upsert(&p, gen_blob(&p, rng));
                mirror.files.push(p);
            }
            // rewrite / re-meta an existing file
            2 => {
                if mirror.files.is_empty() {
                    return;
                }
                let i = rng.below(mirror.files.len() as u64) as usize;
                let Some(p) = mirror.files.get(i).cloned() else {
                    return;
                };
                let mut e = wt.lookup(&p).expect("mirror tracks live files");
                e.hash = object_hash(b"upd", &p);
                e.mode = 0o600 | rng.below(0o77) as u32;
                e.uid = e.uid.wrapping_add(rng.below(3) as u32);
                wt.upsert(&p, e);
            }
            // unlink a file
            3 => {
                if mirror.files.is_empty() {
                    return;
                }
                let i = rng.below(mirror.files.len() as u64) as usize;
                let p = mirror.files.remove(i);
                wt.remove(&p);
            }
            // rename a file (upsert copy + tombstone/erase the old name)
            4 => {
                if mirror.files.is_empty() {
                    return;
                }
                let i = rng.below(mirror.files.len() as u64) as usize;
                let Some((parent, _, _)) = pick_dir_index(mirror, rng, false)
                    .and_then(|i| mirror.dirs.get(i))
                    .cloned()
                else {
                    return;
                };
                let Some(old) = mirror.files.get(i).cloned() else {
                    return;
                };
                let np = join_child(&parent, format!("mv{salt}").as_bytes());
                let e = wt.lookup(&old).expect("mirror tracks live files");
                wt.upsert(&np, e);
                wt.remove(&old);
                *mirror.files.get_mut(i).expect("in range") = np;
            }
            // mkdir
            5 => {
                let Some((parent, _, _)) = pick_dir_index(mirror, rng, false)
                    .and_then(|i| mirror.dirs.get(i))
                    .cloned()
                else {
                    return;
                };
                let p = join_child(&parent, format!("nd{salt}").as_bytes());
                wt.upsert(&p, gen_dir(&p));
                mirror.dirs.push((p, false, DirState::Live));
            }
            // rm -rf: the guest tombstones/erases EVERY descendant, exactly
            // like the vfs unlink surface
            6 => {
                if mirror.dirs.len() <= 1 {
                    return;
                }
                let j = 1 + rng.below(mirror.dirs.len() as u64 - 1) as usize;
                let Some((p, base_backed, _)) = mirror.dirs.get(j).cloned() else {
                    return;
                };
                let mut prefix = p.clone();
                prefix.push(b'/');
                let victims: Vec<Vec<u8>> = mirror
                    .files
                    .iter()
                    .filter(|f| f.starts_with(&prefix))
                    .cloned()
                    .chain(
                        mirror
                            .dirs
                            .iter()
                            .filter(|(d, _, _)| d.starts_with(&prefix))
                            .map(|(d, _, _)| d.clone()),
                    )
                    .collect();
                for v in &victims {
                    wt.remove(v);
                }
                wt.remove(&p);
                mirror.files.retain(|f| !f.starts_with(&prefix));
                if base_backed {
                    *mirror.dirs.get_mut(j).expect("in range") = (p, true, DirState::Hidden);
                } else {
                    mirror.dirs.remove(j);
                }
                mirror
                    .dirs
                    .retain(|(d, base, _)| !d.starts_with(&prefix) || *base);
                for (d, _, s) in mirror.dirs.iter_mut() {
                    if d.starts_with(&prefix) {
                        *s = DirState::Hidden;
                    }
                }
            }
            // rename a live dir: the dir entry and every live descendant
            // move; hidden base tombstones stay behind (reachable through
            // the collector, covered by the oracle)
            7 => {
                let Some(j) = pick_dir_index(mirror, rng, true) else {
                    return;
                };
                let Some((old, base_backed, _)) = mirror.dirs.get(j).cloned() else {
                    return;
                };
                let mut old_prefix = old.clone();
                old_prefix.push(b'/');
                let mut new_parent = None;
                for _ in 0..8 {
                    if let Some((c, _, _)) = pick_dir_index(mirror, rng, false)
                        .and_then(|i| mirror.dirs.get(i))
                        .cloned()
                    {
                        if c != old && !c.starts_with(&old_prefix) {
                            new_parent = Some(c);
                            break;
                        }
                    }
                }
                let Some(new_parent) = new_parent else {
                    return;
                };
                let np = join_child(&new_parent, format!("rd{salt}").as_bytes());
                let de = wt.lookup(&old).expect("live dir");
                wt.upsert(&np, de);
                wt.remove(&old);
                for f in mirror.files.iter_mut() {
                    if f.starts_with(&old_prefix) {
                        let Some(suffix) = f.get(old_prefix.len()..) else {
                            continue;
                        };
                        let mut nf = np.clone();
                        nf.extend_from_slice(suffix);
                        let fp = f.clone();
                        let e = match wt.lookup(&fp) {
                            Some(e) => e,
                            None => panic!(
                                "seed {seed}: mirror file {fp:?} missing from the live tree (raw={:?})",
                                wt.lookup_raw(&fp).map(|x| x.kind),
                            ),
                        };
                        wt.upsert(&nf, e);
                        wt.remove(f);
                        *f = nf;
                    }
                }
                for (d, _, s) in mirror.dirs.iter_mut() {
                    if d.starts_with(&old_prefix) && *s == DirState::Live {
                        let Some(suffix) = d.get(old_prefix.len()..) else {
                            continue;
                        };
                        let mut nd = np.clone();
                        nd.extend_from_slice(suffix);
                        let e = wt.lookup(d).expect("live dir");
                        wt.upsert(&nd, e);
                        wt.remove(d);
                        *d = nd;
                    }
                }
                *mirror.dirs.get_mut(j).expect("in range") = (np, base_backed, DirState::Live);
            }
            // chmod/chown on a file or a live dir
            _ => {
                if rng.below(2) == 0 {
                    if mirror.files.is_empty() {
                        return;
                    }
                    let i = rng.below(mirror.files.len() as u64) as usize;
                    let Some(p) = mirror.files.get(i).cloned() else {
                        return;
                    };
                    let mut e = wt.lookup(&p).expect("mirror tracks live files");
                    e.mode ^= 0o020;
                    e.gid = e.gid.wrapping_add(1);
                    wt.upsert(&p, e);
                } else {
                    let Some(j) = pick_dir_index(mirror, rng, true) else {
                        return;
                    };
                    let Some((p, _, _)) = mirror.dirs.get(j).cloned() else {
                        return;
                    };
                    let mut e = wt.lookup(&p).expect("live dir");
                    e.mode ^= 0o020;
                    wt.upsert(&p, e);
                }
            }
        }
    }

    /// 150 deterministic small-tree cases: independent random op streams on
    /// two rebuilt trees (before = live base+delta, target = committed
    /// root), every case verified as DeltaOp-equal to the full-overlay
    /// pipeline AND by the surgical apply identity.
    #[test]
    fn randomized_production_oracle_matches_full_maps() {
        let (tmp, store) = store_tmp();
        let fixture = tmp.path().join("fixture");
        ingest_fixture(&fixture);
        for seed in 1u64..=150 {
            let n_ops = 3 + (seed % 8) as usize;
            let ctx = format!("seed {seed}");

            let (wt, root0) = production_tree(&store, &fixture);
            let mut rng = Lcg::new(seed);
            let mut mirror = initial_mirror();
            let mut salt = 0u32;
            for _ in 0..n_ops {
                apply_random_op(&wt, &mut rng, &mut mirror, &mut salt, seed);
            }
            let (base_root, base, delta) = wt.merkle_snapshot().expect("merkle snapshot");
            let snapshot = LiveTreeSnapshot {
                base_root,
                base,
                delta,
            };
            let before_full = overlay_map(&wt);

            let wt2 = WorkingTree::new();
            rebuild_working_tree(&root0, &store, &wt2).expect("rebuild target side");
            let mut rng2 = Lcg::new(seed ^ 0x9E37_79B9_7F4A_7C15);
            let mut mirror2 = initial_mirror();
            let mut salt2 = 0u32;
            for _ in 0..n_ops {
                apply_random_op(&wt2, &mut rng2, &mut mirror2, &mut salt2, seed);
            }
            let target_root = serialize_working_tree_v2(&wt2, &store, &mut Vec::new(), None)
                .expect("commit target");

            assert_sparse_equals_legacy(&store, &snapshot, &target_root, &before_full, &ctx);
        }
    }

    /// Hardlink members share one attrs block (one inode id): the untouched
    /// member prunes away while the rewritten member replays opaquely.
    #[test]
    fn hardlink_members_share_attrs_and_untouched_member_prunes() {
        let (_d, store) = store_tmp();
        use crate::attrs::{write_attrs_block, AttrsBlock};
        let shared = write_attrs_block(
            &store,
            &AttrsBlock {
                xattrs: Vec::new(),
                device: None,
                inode_id: Some(Hash([9; 32])),
            },
        )
        .expect("shared inode attrs");
        let fresh = write_attrs_block(
            &store,
            &AttrsBlock {
                xattrs: Vec::new(),
                device: None,
                inode_id: Some(Hash([10; 32])),
            },
        )
        .expect("new inode attrs");
        let member = Entry {
            kind: EntryKind::Blob,
            hash: object_hash(b"blob", b"inode"),
            mode: 0o644,
            uid: 1,
            gid: 2,
            attrs: Some(shared),
        };
        let rewritten = Entry {
            hash: object_hash(b"blob", b"inode-v2"),
            attrs: Some(fresh),
            ..member
        };
        let keep = blob(b"keep", 0o644);
        let base = BTreeMap::from([
            (b"/h1".to_vec(), member),
            (b"/h2".to_vec(), member),
            (b"/keep".to_vec(), keep),
        ]);
        let delta = BTreeMap::from([(b"/h1".to_vec(), rewritten)]);
        let base_root = write_tree(
            &store,
            &[
                (b"h1".to_vec(), member),
                (b"h2".to_vec(), member),
                (b"keep".to_vec(), keep),
            ],
        );
        // the target predates the rewrite: both members still carry the
        // old shared-inode entry
        let target_root = write_tree(
            &store,
            &[
                (b"h1".to_vec(), member),
                (b"h2".to_vec(), member),
                (b"keep".to_vec(), keep),
            ],
        );
        let before_full = delta_merges(&base, &delta);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta,
        };
        assert_eq!(
            snapshot.base.get(b"/h1".as_slice()).map(|e| e.attrs),
            snapshot.base.get(b"/h2".as_slice()).map(|e| e.attrs),
            "hardlink members share the inode's attrs block"
        );
        let sparse =
            assert_sparse_equals_legacy(&store, &snapshot, &target_root, &before_full, "hardlink");
        assert_eq!(
            sparse.before,
            BTreeMap::from([(b"/h1".to_vec(), rewritten)])
        );
        assert_eq!(sparse.after, BTreeMap::from([(b"/h1".to_vec(), member)]));
    }

    /// Delta-created and delta-deleted dirs, plus a target-added subtree:
    /// all three collection directions in one shape.
    #[test]
    fn delta_created_and_deleted_dirs_and_target_added_subtree() {
        let (_d, store) = store_tmp();
        let keep = blob(b"keep", 0o644);
        let stay = blob(b"stay", 0o644);
        let hs = write_tree(&store, &[(b"keep".to_vec(), keep)]);
        let base = BTreeMap::from([
            (b"/od".to_vec(), dir(hs)),
            (b"/od/keep".to_vec(), keep),
            (b"/stay".to_vec(), stay),
        ]);
        let f = blob(b"f", 0o644);
        let x = blob(b"x", 0o644);
        let h_sub = write_tree(&store, &[(b"x".to_vec(), x)]);
        let delta = BTreeMap::from([
            (b"/nd".to_vec(), gen_dir(b"/nd")),
            (b"/nd/f".to_vec(), f),
            (b"/nd/sub".to_vec(), dir(h_sub)),
            (b"/nd/sub/x".to_vec(), x),
            (b"/od".to_vec(), tomb()),
        ]);
        let base_root = write_tree(
            &store,
            &[(b"od".to_vec(), dir(hs)), (b"stay".to_vec(), stay)],
        );
        let n1 = blob(b"n1", 0o644);
        let h_n2 = write_tree(&store, &[(b"n1".to_vec(), n1)]);
        let target_root = write_tree(
            &store,
            &[(b"n2".to_vec(), dir(h_n2)), (b"stay".to_vec(), stay)],
        );
        let before_full = delta_merges(&base, &delta);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta,
        };
        let sparse =
            assert_sparse_equals_legacy(&store, &snapshot, &target_root, &before_full, "dirs");
        assert_eq!(
            sparse.before,
            BTreeMap::from([
                (b"/nd".to_vec(), gen_dir(b"/nd")),
                (b"/nd/f".to_vec(), f),
                (b"/nd/sub".to_vec(), dir(h_sub)),
                (b"/nd/sub/x".to_vec(), x),
                (b"/od".to_vec(), tomb()),
                (b"/od/keep".to_vec(), keep),
            ])
        );
        assert_eq!(
            sparse.after,
            BTreeMap::from([(b"/n2".to_vec(), dir(h_n2)), (b"/n2/n1".to_vec(), n1)])
        );
    }

    /// A committed tombstone rebuilt into the base never hides subtree
    /// content (rebuild does not descend into Deleted), so the equal pair
    /// prunes cleanly and the apply identity holds.
    #[test]
    fn committed_tombstone_base_diffs_cleanly() {
        let (tmp, store) = store_tmp();
        let fixture = tmp.path().join("fixture");
        ingest_fixture(&fixture);
        let (wt, _root0) = production_tree(&store, &fixture);
        wt.remove(b"/d1/f2");
        let root_t =
            serialize_working_tree_v2(&wt, &store, &mut Vec::new(), None).expect("recommit");
        rebuild_working_tree(&root_t, &store, &wt).expect("rebuild");
        let (_, base, _) = wt.merkle_snapshot().expect("snapshot");
        assert_eq!(
            base.get(b"/d1/f2".as_slice()).map(|e| e.kind),
            Some(EntryKind::Deleted),
            "the committed tombstone rides the rebuilt base"
        );
        let b2 = blob(b"b2", 0o644);
        wt.upsert(b"/b2", b2);
        let (base_root, base, delta) = wt.merkle_snapshot().expect("snapshot");
        let snapshot = LiveTreeSnapshot {
            base_root,
            base,
            delta,
        };

        let wt2 = WorkingTree::new();
        rebuild_working_tree(&root_t, &store, &wt2).expect("rebuild target side");
        let b1 = blob(b"b1", 0o644);
        wt2.upsert(b"/b1", b1);
        let target_root =
            serialize_working_tree_v2(&wt2, &store, &mut Vec::new(), None).expect("commit target");

        let before_full = overlay_map(&wt);
        let sparse = assert_sparse_equals_legacy(
            &store,
            &snapshot,
            &target_root,
            &before_full,
            "tombstone base",
        );
        assert_eq!(sparse.before, BTreeMap::from([(b"/b2".to_vec(), b2)]));
        assert_eq!(sparse.after, BTreeMap::from([(b"/b1".to_vec(), b1)]));
    }

    /// base+delta across two serialized commits WITHOUT a fold: the delta
    /// keeps both batches and the sparse diff still equals the full maps.
    #[test]
    fn base_plus_delta_across_unfolded_commits() {
        let (tmp, store) = store_tmp();
        let fixture = tmp.path().join("fixture");
        ingest_fixture(&fixture);
        let (wt, _root0) = production_tree(&store, &fixture);

        // commit batch 1 — serialize never folds, the delta stays
        wt.remove(b"/d1/f2");
        let a1 = blob(b"a1", 0o644);
        wt.upsert(b"/a1", a1);
        serialize_working_tree_v2(&wt, &store, &mut Vec::new(), None).expect("commit r1");
        let keep_updated = {
            let mut e = wt.lookup(b"/d2/keep").expect("keep live");
            e.mode ^= 0o020;
            e
        };
        wt.upsert(b"/d2/keep", keep_updated);

        // commit batch 2 — still no fold
        let deep = blob(b"deep", 0o644);
        wt.upsert(b"/nd", gen_dir(b"/nd"));
        wt.upsert(b"/nd/deep", deep);
        serialize_working_tree_v2(&wt, &store, &mut Vec::new(), None).expect("commit r2");

        let (base_root, base, delta) = wt.merkle_snapshot().expect("snapshot");
        for k in [
            b"/a1".as_slice(),
            b"/d1/f2",
            b"/nd",
            b"/nd/deep",
            b"/d2/keep",
        ] {
            assert!(
                delta.keys().any(|k2| k2 == k),
                "unfolded delta must still carry {k:?} across both commit batches"
            );
        }
        let snapshot = LiveTreeSnapshot {
            base_root,
            base,
            delta,
        };

        let wt2 = WorkingTree::new();
        rebuild_working_tree(&base_root, &store, &wt2).expect("rebuild target side");
        wt2.remove(b"/d1/f2");
        let b1 = blob(b"b1", 0o644);
        wt2.upsert(b"/b1", b1);
        let target_root =
            serialize_working_tree_v2(&wt2, &store, &mut Vec::new(), None).expect("commit target");

        let before_full = overlay_map(&wt);
        assert_sparse_equals_legacy(
            &store,
            &snapshot,
            &target_root,
            &before_full,
            "unfolded commits",
        );
    }

    /// A whole subtree deleted in the delta (tombstoned root: the hidden
    /// base children collect full-depth) and a whole subtree added by the
    /// target (read full-depth from the CAS).
    #[test]
    fn whole_subtree_delete_and_add() {
        let (_d, store) = store_tmp();
        let keep = blob(b"keep", 0o644);
        let f0 = blob(b"f0", 0o644);
        let f1 = blob(b"f1", 0o644);
        let f2 = blob(b"f2", 0o644);
        let f3 = blob(b"f3", 0o644);
        let f4 = blob(b"f4", 0o644);
        let x = blob(b"x", 0o644);
        let h_sub = write_tree(&store, &[(b"x".to_vec(), x)]);
        let h_big = write_tree(
            &store,
            &[
                (b"f0".to_vec(), f0),
                (b"f1".to_vec(), f1),
                (b"f2".to_vec(), f2),
                (b"f3".to_vec(), f3),
                (b"f4".to_vec(), f4),
                (b"sub".to_vec(), dir(h_sub)),
                (b"sub2".to_vec(), dir(h_sub)),
            ],
        );
        let base = BTreeMap::from([
            (b"/big".to_vec(), dir(h_big)),
            (b"/big/f0".to_vec(), f0),
            (b"/big/f1".to_vec(), f1),
            (b"/big/f2".to_vec(), f2),
            (b"/big/f3".to_vec(), f3),
            (b"/big/f4".to_vec(), f4),
            (b"/big/sub".to_vec(), dir(h_sub)),
            (b"/big/sub/x".to_vec(), x),
            (b"/big/sub2".to_vec(), dir(h_sub)),
            (b"/keep".to_vec(), keep),
        ]);
        let delta = BTreeMap::from([(b"/big".to_vec(), tomb())]);
        let base_root = write_tree(
            &store,
            &[(b"big".to_vec(), dir(h_big)), (b"keep".to_vec(), keep)],
        );
        let a = blob(b"a", 0o644);
        let b = blob(b"b", 0o644);
        let c = blob(b"c", 0o644);
        let h_fresh = write_tree(
            &store,
            &[(b"a".to_vec(), a), (b"b".to_vec(), b), (b"c".to_vec(), c)],
        );
        let target_root = write_tree(
            &store,
            &[(b"fresh".to_vec(), dir(h_fresh)), (b"keep".to_vec(), keep)],
        );
        let before_full = delta_merges(&base, &delta);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta,
        };
        let sparse =
            assert_sparse_equals_legacy(&store, &snapshot, &target_root, &before_full, "subtrees");
        assert_eq!(
            paths(&sparse.before),
            vec![
                b"/big".as_slice(),
                b"/big/f0",
                b"/big/f1",
                b"/big/f2",
                b"/big/f3",
                b"/big/f4",
                b"/big/sub",
                b"/big/sub/x",
                b"/big/sub2",
            ],
            "the tombstoned root's hidden base children collect full-depth"
        );
        assert_eq!(
            paths(&sparse.after),
            vec![b"/fresh".as_slice(), b"/fresh/a", b"/fresh/b", b"/fresh/c"]
        );
    }

    /// A never-materialized ZERO-hash blob living only in the delta: the
    /// sparse maps carry it verbatim and the ops match the full pipeline.
    #[test]
    fn zero_blob_delta_entry_flows_through() {
        let (_d, store) = store_tmp();
        let keep = blob(b"keep", 0o644);
        let zero = Entry {
            kind: EntryKind::Blob,
            hash: ZERO_HASH,
            mode: 0o644,
            uid: 1,
            gid: 2,
            attrs: None,
        };
        let base = BTreeMap::from([(b"/keep".to_vec(), keep)]);
        let delta = BTreeMap::from([(b"/zb".to_vec(), zero)]);
        let base_root = write_tree(&store, &[(b"keep".to_vec(), keep)]);
        // same root but a non-empty delta: no shortcut, the walk runs
        let before_full = delta_merges(&base, &delta);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta,
        };
        let sparse =
            assert_sparse_equals_legacy(&store, &snapshot, &base_root, &before_full, "zero blob");
        assert_eq!(
            sparse.before.get(b"/zb".as_slice()).map(|e| e.hash),
            Some(ZERO_HASH),
            "ZERO preserved verbatim"
        );
    }

    /// A delta Tree over an ABSENT base proves nothing about the subtree
    /// below it (the merged children are whatever base⊕delta holds, not
    /// the hash's CAS content): the equal-looking pair with the target
    /// must NOT prune, and the target-side creates below it must surface.
    /// Metadata-only flavour likewise descends instead of stopping at the
    /// dir entry.
    #[test]
    fn delta_tree_over_absent_base_is_never_pruned() {
        let (_d, store) = store_tmp();
        let g = blob(b"g", 0o644);
        let h_sub = write_tree(&store, &[(b"g".to_vec(), g)]);
        let base = BTreeMap::new();
        let base_root = write_tree(&store, &[]);
        let target_root = write_tree(&store, &[(b"a".to_vec(), dir(h_sub))]);
        let after_full = full_target_map(&store, &target_root);
        assert_eq!(
            after_full,
            BTreeMap::from([(b"/a".to_vec(), dir(h_sub)), (b"/a/g".to_vec(), g),])
        );

        // identical pair: the equal entry stays out of the maps (absent
        // from both = identical, same verdict as legacy's same()), while
        // /a/g becomes an after-only create
        let delta = BTreeMap::from([(b"/a".to_vec(), dir(h_sub))]);
        let before_full = delta_merges(&base, &delta);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta,
        };
        let sparse = assert_sparse_equals_legacy(
            &store,
            &snapshot,
            &target_root,
            &before_full,
            "delta tree over absent base (identical)",
        );
        assert!(sparse.before.is_empty());
        assert_eq!(sparse.after, BTreeMap::from([(b"/a/g".to_vec(), g)]));
        assert!(
            sparse.visited_paths.contains(b"/a".as_slice())
                && sparse.visited_paths.contains(b"/a/g".as_slice()),
            "the blocker must force the descent"
        );

        // metadata-only: the dir entries differ, the subtree still descends
        let d700 = Entry {
            mode: 0o40700,
            ..dir(h_sub)
        };
        let delta = BTreeMap::from([(b"/a".to_vec(), d700)]);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base),
            delta,
        };
        let before_full = BTreeMap::from([(b"/a".to_vec(), d700)]);
        let sparse = assert_sparse_equals_legacy(
            &store,
            &snapshot,
            &target_root,
            &before_full,
            "delta tree over absent base (metadata-only)",
        );
        assert_eq!(sparse.before, before_full);
        assert_eq!(sparse.after, after_full);
    }

    /// Delta keys under a target-only dir (/d absent from base AND delta,
    /// /d/f present in delta): the merged enumeration must reach them —
    /// collecting the target subtree blind would report a phantom. Equal
    /// pair prunes under the descend; a differing pair collects both sides.
    #[test]
    fn target_only_tree_with_delta_children_descends_instead_of_collecting() {
        let (_d, store) = store_tmp();
        let f = blob(b"f", 0o644);
        let h_d = write_tree(&store, &[(b"f".to_vec(), f)]);
        let base = BTreeMap::new();
        let base_root = write_tree(&store, &[]);
        let target_root = write_tree(&store, &[(b"d".to_vec(), dir(h_d))]);

        // equal pair: /d/f identical on both sides — pruned, but VISITED
        let delta = BTreeMap::from([(b"/d/f".to_vec(), f)]);
        let before_full = delta_merges(&base, &delta);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base.clone()),
            delta,
        };
        let sparse = assert_sparse_equals_legacy(
            &store,
            &snapshot,
            &target_root,
            &before_full,
            "target-only tree with equal delta child",
        );
        assert!(sparse.before.is_empty());
        assert_eq!(sparse.after, BTreeMap::from([(b"/d".to_vec(), dir(h_d))]));
        assert!(
            sparse.visited_paths.contains(b"/d/f".as_slice()),
            "the delta key must be reached through the merged enumeration"
        );

        // differing pair: both sides collect, ops replay the target entry
        let fx = blob(b"fx", 0o600);
        let delta = BTreeMap::from([(b"/d/f".to_vec(), fx)]);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base),
            delta,
        };
        let before_full = BTreeMap::from([(b"/d/f".to_vec(), fx)]);
        let sparse = assert_sparse_equals_legacy(
            &store,
            &snapshot,
            &target_root,
            &before_full,
            "target-only tree with differing delta child",
        );
        assert_eq!(sparse.before, before_full);
        assert_eq!(
            sparse.after,
            BTreeMap::from([(b"/d".to_vec(), dir(h_d)), (b"/d/f".to_vec(), f)])
        );
    }

    /// A delta tombstone under a target-only Blob (/p absent from base and
    /// delta, /p/gone tombstoned): rm -rf cleanup, not an unsupported shape
    /// — the tombstone rides `before` (the apply identity needs it removed)
    /// and the replay is just the target blob.
    #[test]
    fn tombstone_cascade_under_target_blob_is_cleanup_not_refusal() {
        let (_d, store) = store_tmp();
        let p = blob(b"p", 0o644);
        let base = BTreeMap::new();
        let delta = BTreeMap::from([(b"/p/gone".to_vec(), tomb())]);
        let base_root = write_tree(&store, &[]);
        let target_root = write_tree(&store, &[(b"p".to_vec(), p)]);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base),
            delta,
        };
        let before_full = BTreeMap::from([(b"/p/gone".to_vec(), tomb())]);
        let sparse = assert_sparse_equals_legacy(
            &store,
            &snapshot,
            &target_root,
            &before_full,
            "tombstone cascade under target blob",
        );
        assert_eq!(sparse.before, before_full);
        assert_eq!(sparse.after, BTreeMap::from([(b"/p".to_vec(), p)]));
        assert!(sparse.visited_paths.contains(b"/p/gone".as_slice()));
    }

    /// base `/p{gone}` kind-replaced by a delta Blob (with its own
    /// tombstone for gone) against a different target Blob: the equal-ish
    /// replacement must not refuse on the tombstone cascade — the hidden
    /// base child rides `before` as a tombstone and the replay is the
    /// target blob update.
    #[test]
    fn tombstone_cascade_under_kind_replaced_blob_collects() {
        let (_d, store) = store_tmp();
        let gone_old = blob(b"gone", 0o644);
        let h_p = write_tree(&store, &[(b"gone".to_vec(), gone_old)]);
        let repl = blob(b"repl", 0o644);
        let repl2 = blob(b"repl2", 0o600);
        let base = BTreeMap::from([(b"/p".to_vec(), dir(h_p)), (b"/p/gone".to_vec(), gone_old)]);
        let delta = BTreeMap::from([(b"/p".to_vec(), repl), (b"/p/gone".to_vec(), tomb())]);
        let base_root = write_tree(&store, &[(b"p".to_vec(), dir(h_p))]);
        let target_root = write_tree(&store, &[(b"p".to_vec(), repl2)]);
        let before_full = delta_merges(&base, &delta);
        let snapshot = LiveTreeSnapshot {
            base_root,
            base: Arc::new(base),
            delta,
        };
        let sparse = assert_sparse_equals_legacy(
            &store,
            &snapshot,
            &target_root,
            &before_full,
            "tombstone cascade under kind-replaced blob",
        );
        assert_eq!(
            sparse.before,
            BTreeMap::from([(b"/p".to_vec(), repl), (b"/p/gone".to_vec(), tomb())])
        );
        assert_eq!(sparse.after, BTreeMap::from([(b"/p".to_vec(), repl2)]));
        assert!(sparse.visited_paths.contains(b"/p/gone".as_slice()));
    }
}
