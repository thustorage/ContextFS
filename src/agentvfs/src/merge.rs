//! P132: merge-base discovery and three-way tree merge over the CAS. No refs
//! or merge-plan pointers are mutated (that is `merge_state` and the ctl
//! layer). Unchanged subtrees are compared without expansion; cleanly merged
//! content may append idempotent blob/manifest objects before the fresh
//! in-memory [`WorkingTree`] is returned for `serialize_working_tree_v2`.
//!
//! # Equality / change semantics
//!
//! * Paths are raw vpaths exactly as stored in the trees: leading `/`,
//!   `/`-separated raw bytes (Linux filenames are not necessarily UTF-8).
//! * `EntryKind::Deleted` tombstones and absent paths are the same side
//!   state everywhere in this module.
//! * Two entries are equal iff kind, mode, uid, gid and attrs are equal
//!   and — for non-Tree kinds — the object hash matches too. **Tree hashes
//!   are ignored**: two directories compare equal when their own metadata
//!   matches even if their children differ, so disjoint edits inside one
//!   directory never conflict at the directory node (children are merged
//!   per path; the merged tree's directory hashes are recomputed by the
//!   serializer). Every other field, including attrs hashes, is compared
//!   strictly, so a metadata-only change (uid/gid/attrs) is a real change
//!   on a side.
//!
//! # Three-way decision (per path)
//!
//! `ours == theirs` → take ours; `ours == base` → take theirs;
//! `theirs == base` → take ours. Otherwise verified edit operations, disjoint
//! v4 chunks, strict JSON object merging, or bounded non-overlapping text edits
//! may merge cleanly; every other case conflicts, classified per
//! [`MergeConflictKind`].
//!
//! Direct single-parent operation chains are accepted only when every changed
//! link replays exactly to its recorded tree. Multi-commit chains are normalized
//! into base-coordinate byte ranges; missing/tampered operations, merge links,
//! excessive depth, and failed replay fall back without changing the DAG.
//!
//! Beyond the per-path decision, an ancestry pass reports
//! [`MergeConflictKind::Structural`] at a path that resolved to a non-tree
//! entry or a deletion while some path below it (`p/...`) still resolves to
//! live content on either side: one side replaced or deleted the directory
//! the other side populates. Materializing the surviving child would need
//! the contested ancestor, so the caller must see it.
//!
//! # Merge-base determinism (P132 strategy)
//!
//! git recursively merges every maximal common ancestor into a virtual base.
//! P132 instead deterministically picks the **byte-lexicographically
//! smallest** maximal common ancestor ([`Hash`] byte order), so merging the
//! same inputs always yields the same base on every run and every node.
//!
//! # Rename handling
//!
//! No rename detection: a rename is indistinguishable from delete+add.
//! rename/rename to different targets therefore merges clean with BOTH
//! destinations present; a rename against an in-place edit on the other
//! side reports DeleteEdit at the old path.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::attrs::{attrs_shared, read_attrs_block};
use crate::error::Result;
use crate::hash::{Hash, ZERO_HASH};
use crate::merge_state::MergeResolution;
use crate::object_store::ObjectStore;
use crate::tree_serialize::load_tree_entries;
use crate::working_tree::{Entry, EntryKind, WorkingTree};

/// How a merge advances the target head ([`crate::merge_state::MergePlan`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum MergeKind {
    /// `theirs` is already an ancestor of `ours`: publication is a no-op.
    UpToDate,
    /// `ours` is an ancestor of `theirs` ([`is_ancestor`]): advance the head
    /// to `theirs` without touching tree content or creating a merge commit.
    FastForward,
    /// Three-way tree merge with a merge base ([`merge_base`]); may carry
    /// conflicts and produces a two-parent merge commit on publication.
    Merge,
}

/// Why a path conflicted. Every conflict carries the raw path, this kind,
/// the three side snapshots and the optional operator resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum MergeConflictKind {
    /// Same path on both sides changed (content or metadata), differently.
    BothModified,
    /// One side deleted the path, the other edited it.
    DeleteEdit,
    /// Absent in the base, added by both sides with differing content or
    /// metadata (same kind — differing kinds are [`MergeConflictKind::Structural`]).
    AddAdd,
    /// File/dir shape conflict: the sides disagree on the entry kind at the
    /// path, or the path resolved to a file / deletion while live content
    /// survives below it on the other side (ancestry pass).
    Structural,
}

/// One conflicted path. `path` is the raw vpath (leading `/`, raw bytes).
/// The side snapshots are `None` where a side has the path absent or
/// deleted — Deleted and absent are equivalent in merge semantics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConflict {
    pub path: Vec<u8>,
    pub kind: MergeConflictKind,
    pub base: Option<Entry>,
    pub ours: Option<Entry>,
    pub theirs: Option<Entry>,
    /// Set by the durable merge plan once the operator resolves the
    /// conflict; `None` = unresolved.
    pub resolution: Option<MergeResolution>,
}

/// [`three_way_merge`] outcome: a fully merged tree or the conflict list.
pub enum MergeTreeOutcome {
    /// Every path merged cleanly. The tree is a fresh delta-only
    /// `WorkingTree` (no base) ready for `serialize_working_tree_v2`, which
    /// recomputes every directory hash.
    Merged(WorkingTree),
    /// At least one conflict. Sorted by raw path bytes.
    Conflicts(Vec<MergeConflict>),
}

/// True when `ancestor == descendant` or `ancestor` is reachable from
/// `descendant` through commit parents. The fast-forward / up-to-date
/// primitive: a head at `ours` can fast-forward to `theirs` iff
/// `is_ancestor(ours, theirs)`; a merge of `theirs` into `ours` is already
/// up to date iff `theirs == ours` or `is_ancestor(theirs, ours)`.
///
/// Both arguments must name commit objects (trees carry no ancestry).
pub fn is_ancestor(store: &ObjectStore, ancestor: &Hash, descendant: &Hash) -> Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let mut seen: HashSet<Hash> = HashSet::new();
    let mut queue: Vec<Hash> = vec![*descendant];
    while let Some(hash) = queue.pop() {
        let commit = store.read_commit(&hash)?;
        for parent in commit.parents {
            if parent == *ancestor {
                return Ok(true);
            }
            if seen.insert(parent) {
                queue.push(parent);
            }
        }
    }
    Ok(false)
}

/// The merge base of two commits: their maximal common ancestor under the
/// commit-parent partial order. Multi-parent (merge) commits contribute
/// every parent chain. Candidates that are strict ancestors of another
/// common ancestor are dropped (contained in another candidate's history);
/// when more than one maximal candidate survives, the
/// **byte-lexicographically smallest hash** wins — the documented P132
/// determinism strategy (git would recursively merge all of them into a
/// virtual base). `Ok(None)` = unrelated histories. `ours == theirs` yields
/// the commit itself.
///
/// Both arguments must name commit objects; trees carry no ancestry.
pub fn merge_base(store: &ObjectStore, ours: &Hash, theirs: &Hash) -> Result<Option<Hash>> {
    if ours == theirs {
        return Ok(Some(*ours));
    }
    let ours_ancestors = commit_ancestors(store, ours)?;
    let theirs_ancestors = commit_ancestors(store, theirs)?;
    let common: BTreeSet<Hash> = ours_ancestors
        .intersection(&theirs_ancestors)
        .copied()
        .collect();
    if common.is_empty() {
        return Ok(None);
    }
    // Drop every candidate that is a strict ancestor of another common
    // ancestor; the survivors are the maximal common ancestors.
    let mut candidate_ancestors: HashMap<Hash, HashSet<Hash>> = HashMap::new();
    for candidate in &common {
        candidate_ancestors.insert(*candidate, commit_ancestors(store, candidate)?);
    }
    let best: Vec<Hash> = common
        .iter()
        .filter(|candidate| {
            !common.iter().any(|other| {
                other != *candidate
                    && candidate_ancestors
                        .get(other)
                        .is_some_and(|set| set.contains(candidate))
            })
        })
        .copied()
        .collect();
    // P132 determinism strategy: lexicographically lowest hash among the
    // maximal common ancestors (see module docs).
    Ok(best.into_iter().min())
}

/// Three-way tree merge of `base`, `ours` and `theirs`. Each argument may
/// name a commit (P131 refs) or a legacy tree ref; the tree roots are
/// resolved via [`ObjectStore::tree_root_for_ref`]. Refs and plans are not
/// mutated. Returns either the merged in-memory [`WorkingTree`] or conflicts
/// sorted by raw path bytes; automatic content merges append CAS objects.
pub fn three_way_merge(
    store: &ObjectStore,
    base: &Hash,
    ours: &Hash,
    theirs: &Hash,
) -> Result<MergeTreeOutcome> {
    let base_root = store.tree_root_for_ref(base)?;
    let ours_root = store.tree_root_for_ref(ours)?;
    let theirs_root = store.tree_root_for_ref(theirs)?;
    let commits = MergeCommits {
        base: *base,
        ours: *ours,
        theirs: *theirs,
    };
    let mut decided = BTreeMap::new();
    merge_decisions(
        store,
        &base_root,
        &ours_root,
        &theirs_root,
        commits,
        &mut decided,
    )?;

    // Preserve every per-path conflict before checking whether an ancestor's
    // resolution also leaves live descendants under a non-tree entry.
    let mut conflicts: Vec<MergeConflict> = decided
        .values()
        .filter_map(|decision| match decision {
            Decision::Conflict(conflict) => Some(conflict.as_ref().clone()),
            _ => None,
        })
        .collect();

    // Ancestry pass: a path that resolved to a non-tree entry or a deletion
    // while live content survives below it is a file/dir structural
    // conflict at the ancestor, even though the ancestor decided cleanly.
    for (path, decision) in &decided {
        let contested = match decision {
            Decision::Take(entry) => entry.kind != EntryKind::Tree,
            Decision::Drop => true,
            Decision::Conflict(_) => false, // already reported per path
        };
        if !contested {
            continue;
        }
        let mut prefix = path.clone();
        prefix.push(b'/');
        let descendant_live = decided
            .range(prefix.clone()..)
            .take_while(|(p, _)| p.starts_with(&prefix))
            .any(|(_, d)| match d {
                Decision::Take(_) => true,
                Decision::Conflict(c) => c.ours.is_some() || c.theirs.is_some(),
                Decision::Drop => false,
            });
        if descendant_live {
            conflicts.push(MergeConflict {
                path: path.clone(),
                kind: MergeConflictKind::Structural,
                base: lookup_path(store, &base_root, path)?,
                ours: lookup_path(store, &ours_root, path)?,
                theirs: lookup_path(store, &theirs_root, path)?,
                resolution: None,
            });
        }
    }

    if !conflicts.is_empty() {
        conflicts.sort_by(|a, b| a.path.cmp(&b.path));
        return Ok(MergeTreeOutcome::Conflicts(conflicts));
    }

    let expand_subtrees: BTreeSet<Vec<u8>> = decided
        .iter()
        .filter_map(|(path, decision)| {
            let Decision::Take(entry) = decision else {
                return None;
            };
            if entry.kind != EntryKind::Tree || entry.hash == ZERO_HASH {
                return None;
            }
            let mut prefix = path.clone();
            prefix.push(b'/');
            decided
                .range(prefix.clone()..)
                .take_while(|(candidate, _)| candidate.starts_with(&prefix))
                .next()
                .is_none()
                .then(|| path.clone())
        })
        .collect();
    let merged = WorkingTree::new();
    for (path, decision) in decided {
        if let Decision::Take(entry) = decision {
            if expand_subtrees.contains(&path) {
                let mut entries = BTreeMap::new();
                flatten_entry(store, &path, Some(entry), &mut entries)?;
                for (path, entry) in entries {
                    merged.upsert(&path, entry);
                }
            } else {
                merged.upsert(&path, entry);
            }
        }
    }
    Ok(MergeTreeOutcome::Merged(merged))
}

/// Every commit reachable from `start` (inclusive), over all parent chains.
fn commit_ancestors(store: &ObjectStore, start: &Hash) -> Result<HashSet<Hash>> {
    let mut seen: HashSet<Hash> = HashSet::new();
    let mut queue: Vec<Hash> = vec![*start];
    while let Some(hash) = queue.pop() {
        if !seen.insert(hash) {
            continue;
        }
        let commit = store.read_commit(&hash)?;
        for parent in commit.parents {
            if !seen.contains(&parent) {
                queue.push(parent);
            }
        }
    }
    Ok(seen)
}

/// Flattens a tree DAG into path → entry (raw vpaths). Tombstones are kept
/// as keys (they normalize to absent in [`view`]); Tree entries are
/// descended except the ZERO_HASH empty-dir sentinel, which stays a leaf.
#[cfg(test)]
fn flatten_tree(store: &ObjectStore, root: &Hash) -> Result<BTreeMap<Vec<u8>, Entry>> {
    let mut out: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
    let mut stack: Vec<(Hash, Vec<u8>)> = vec![(*root, b"/".to_vec())];
    while let Some((hash, prefix)) = stack.pop() {
        let (_body, entries) = load_tree_entries(store, &hash)?;
        for (name, entry) in entries {
            let mut path = if prefix.as_slice() == b"/" {
                let mut p = b"/".to_vec();
                p.extend_from_slice(&name);
                p
            } else {
                let mut p = prefix.clone();
                p.push(b'/');
                p.extend_from_slice(&name);
                p
            };
            if entry.kind == EntryKind::Tree && entry.hash != ZERO_HASH {
                stack.push((entry.hash, path.clone()));
            }
            out.insert(std::mem::take(&mut path), entry);
        }
    }
    Ok(out)
}

fn entry_map(store: &ObjectStore, root: &Hash) -> Result<BTreeMap<Vec<u8>, Entry>> {
    let (_, entries) = load_tree_entries(store, root)?;
    Ok(entries.into_iter().collect())
}

fn lookup_path(store: &ObjectStore, root: &Hash, path: &[u8]) -> Result<Option<Entry>> {
    let names: Vec<&[u8]> = path
        .split(|byte| *byte == b'/')
        .filter(|name| !name.is_empty())
        .collect();
    let mut entries = entry_map(store, root)?;
    for (index, name) in names.iter().enumerate() {
        let Some(entry) = live_entry(entries.get(*name)) else {
            return Ok(None);
        };
        if index + 1 == names.len() {
            return Ok(Some(entry));
        }
        if entry.kind != EntryKind::Tree || entry.hash == ZERO_HASH {
            return Ok(None);
        }
        entries = entry_map(store, &entry.hash)?;
    }
    Ok(None)
}

fn child_path(parent: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = parent.to_vec();
    if parent != b"/" {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

fn live_entry(entry: Option<&Entry>) -> Option<Entry> {
    match entry {
        Some(entry) if entry.kind != EntryKind::Deleted => Some(*entry),
        _ => None,
    }
}

fn same_subtree(store: &ObjectStore, a: Option<Entry>, b: Option<Entry>) -> Result<bool> {
    if !sides_equal(store, a.as_ref(), b.as_ref())? {
        return Ok(false);
    }
    Ok(match (a, b) {
        (Some(a), Some(b)) if a.kind == EntryKind::Tree => a.hash == b.hash,
        _ => true,
    })
}

fn take_path(entry: Option<Entry>) -> Decision {
    match entry {
        Some(entry) => Decision::Take(entry),
        None => Decision::Drop,
    }
}

fn flatten_entry(
    store: &ObjectStore,
    path: &[u8],
    entry: Option<Entry>,
    out: &mut BTreeMap<Vec<u8>, Entry>,
) -> Result<()> {
    let Some(entry) = entry else {
        return Ok(());
    };
    out.insert(path.to_vec(), entry);
    if entry.kind == EntryKind::Tree && entry.hash != ZERO_HASH {
        for (name, child) in entry_map(store, &entry.hash)? {
            flatten_entry(store, &child_path(path, &name), Some(child), out)?;
        }
    }
    Ok(())
}

fn merge_decisions(
    store: &ObjectStore,
    base_root: &Hash,
    ours_root: &Hash,
    theirs_root: &Hash,
    commits: MergeCommits,
    decided: &mut BTreeMap<Vec<u8>, Decision>,
) -> Result<()> {
    merge_directories(
        store,
        b"/",
        &entry_map(store, base_root)?,
        &entry_map(store, ours_root)?,
        &entry_map(store, theirs_root)?,
        commits,
        decided,
    )
}

fn merge_directories(
    store: &ObjectStore,
    directory: &[u8],
    base: &BTreeMap<Vec<u8>, Entry>,
    ours: &BTreeMap<Vec<u8>, Entry>,
    theirs: &BTreeMap<Vec<u8>, Entry>,
    commits: MergeCommits,
    decided: &mut BTreeMap<Vec<u8>, Decision>,
) -> Result<()> {
    let names: BTreeSet<Vec<u8>> = base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .cloned()
        .collect();
    for name in names {
        let path = child_path(directory, &name);
        let base_entry = live_entry(base.get(&name));
        let ours_entry = live_entry(ours.get(&name));
        let theirs_entry = live_entry(theirs.get(&name));
        if same_subtree(store, ours_entry, theirs_entry)? {
            decided.insert(path, take_path(ours_entry));
            continue;
        }
        if same_subtree(store, ours_entry, base_entry)? {
            decided.insert(path, take_path(theirs_entry));
            continue;
        }
        if same_subtree(store, theirs_entry, base_entry)? {
            decided.insert(path, take_path(ours_entry));
            continue;
        }

        let merge_children = ours_entry.is_some_and(|entry| entry.kind == EntryKind::Tree)
            && theirs_entry.is_some_and(|entry| entry.kind == EntryKind::Tree)
            && base_entry.is_none_or(|entry| entry.kind == EntryKind::Tree);
        if merge_children {
            decided.insert(
                path.clone(),
                decide(store, &path, base_entry, ours_entry, theirs_entry, commits)?,
            );
            let children = |entry: Option<Entry>| -> Result<BTreeMap<Vec<u8>, Entry>> {
                match entry {
                    Some(entry) if entry.kind == EntryKind::Tree && entry.hash != ZERO_HASH => {
                        entry_map(store, &entry.hash)
                    }
                    _ => Ok(BTreeMap::new()),
                }
            };
            merge_directories(
                store,
                &path,
                &children(base_entry)?,
                &children(ours_entry)?,
                &children(theirs_entry)?,
                commits,
                decided,
            )?;
            continue;
        }

        let mut base_map = BTreeMap::new();
        let mut ours_map = BTreeMap::new();
        let mut theirs_map = BTreeMap::new();
        flatten_entry(store, &path, base_entry, &mut base_map)?;
        flatten_entry(store, &path, ours_entry, &mut ours_map)?;
        flatten_entry(store, &path, theirs_entry, &mut theirs_map)?;
        let paths: BTreeSet<Vec<u8>> = base_map
            .keys()
            .chain(ours_map.keys())
            .chain(theirs_map.keys())
            .cloned()
            .collect();
        for path in paths {
            decided.insert(
                path.clone(),
                decide(
                    store,
                    &path,
                    view(&base_map, &path),
                    view(&ours_map, &path),
                    view(&theirs_map, &path),
                    commits,
                )?,
            );
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct MergeCommits {
    base: Hash,
    ours: Hash,
    theirs: Hash,
}

/// One path's merged resolution.
enum Decision {
    /// This entry goes into the merged tree.
    Take(Entry),
    /// The path is absent from the merged tree (deleted / never existed).
    Drop,
    Conflict(Box<MergeConflict>),
}

/// A side's effective entry: Deleted tombstones read as absent.
fn view(map: &BTreeMap<Vec<u8>, Entry>, path: &[u8]) -> Option<Entry> {
    match map.get(path) {
        Some(entry) if entry.kind != EntryKind::Deleted => Some(*entry),
        _ => None,
    }
}

type SemanticAttrs = (Vec<(Vec<u8>, Vec<u8>)>, Option<Hash>, Option<(u32, u32)>);

/// Merge equality: Deleted ≡ absent; kind/mode/uid/gid always compared;
/// object hash compared for non-Tree kinds only. Internal `agentvfs.*`
/// attributes (including directory mtimes used for guest cache coherence)
/// are excluded, while hardlink group identity remains significant.
fn metadata_equal(store: &ObjectStore, a: &Entry, b: &Entry) -> Result<bool> {
    if a.kind != b.kind || a.mode != b.mode || a.uid != b.uid || a.gid != b.gid {
        return Ok(false);
    }
    if a.attrs == b.attrs {
        return Ok(true);
    }
    let semantic = |attrs| -> Result<SemanticAttrs> {
        let Some(hash) = attrs else {
            return Ok((Vec::new(), None, None));
        };
        let block = read_attrs_block(store, &hash)?;
        let shared = if attrs_shared(&block) {
            block.inode_id
        } else {
            None
        };
        let device = block.device;
        let xattrs = block
            .xattrs
            .into_iter()
            .filter(|(name, _)| !name.starts_with(b"agentvfs."))
            .collect::<Vec<_>>();
        Ok((xattrs, shared, device))
    };
    let (a_xattrs, a_shared, a_device) = semantic(a.attrs)?;
    let (b_xattrs, b_shared, b_device) = semantic(b.attrs)?;
    Ok(a_xattrs == b_xattrs && a_shared == b_shared && a_device == b_device)
}

fn entries_equal(store: &ObjectStore, a: &Entry, b: &Entry) -> Result<bool> {
    if a.kind != b.kind || (a.kind != EntryKind::Tree && a.hash != b.hash) {
        return Ok(false);
    }
    metadata_equal(store, a, b)
}

fn sides_equal(store: &ObjectStore, a: Option<&Entry>, b: Option<&Entry>) -> Result<bool> {
    match (a, b) {
        (None, None) => Ok(true),
        (Some(a), Some(b)) => entries_equal(store, a, b),
        _ => Ok(false),
    }
}

const MAX_TEXT_BLOB_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TEXT_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_TEXT_DIFF_DISTANCE: usize = 256;
const MAX_OPERATION_CHAIN_COMMITS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
struct TextChange<'a> {
    side: u8,
    start: usize,
    end: usize,
    replacement: Vec<&'a [u8]>,
}

fn split_text_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, byte) in data.iter().enumerate() {
        if *byte == b'\n' {
            lines.push(&data[start..=index]);
            start = index + 1;
        }
    }
    if start < data.len() {
        lines.push(&data[start..]);
    }
    lines
}

fn changes_from_matches<'a>(
    base: &[&'a [u8]],
    side: &[&'a [u8]],
    matches: Vec<(usize, usize)>,
    side_id: u8,
) -> Vec<TextChange<'a>> {
    let mut changes = Vec::new();
    let mut base_cursor = 0;
    let mut side_cursor = 0;
    for (base_match, side_match) in matches {
        if base_match > base_cursor || side_match > side_cursor {
            changes.push(TextChange {
                side: side_id,
                start: base_cursor,
                end: base_match,
                replacement: side[side_cursor..side_match].to_vec(),
            });
        }
        base_cursor = base_match + 1;
        side_cursor = side_match + 1;
    }
    if base_cursor < base.len() || side_cursor < side.len() {
        changes.push(TextChange {
            side: side_id,
            start: base_cursor,
            end: base.len(),
            replacement: side[side_cursor..].to_vec(),
        });
    }
    changes
}

fn backtrack_matches(
    base: &[&[u8]],
    side: &[&[u8]],
    trace: &[Vec<isize>],
    offset: usize,
) -> Option<Vec<(usize, usize)>> {
    let distance = trace.len() - 1;
    let mut x = base.len() as isize;
    let mut y = side.len() as isize;
    let mut matches = Vec::new();
    for d in (1..=distance).rev() {
        let previous = &trace[d - 1];
        let k = x - y;
        let d = d as isize;
        let previous_k = if k == -d
            || (k != d
                && previous[(offset as isize + k - 1) as usize]
                    < previous[(offset as isize + k + 1) as usize])
        {
            k + 1
        } else {
            k - 1
        };
        let previous_x = previous[(offset as isize + previous_k) as usize];
        let previous_y = previous_x - previous_k;
        let (snake_x, snake_y) = if k == previous_k + 1 {
            (previous_x, previous_y + 1)
        } else {
            (previous_x + 1, previous_y)
        };
        while x > snake_x && y > snake_y {
            matches.push(((x - 1) as usize, (y - 1) as usize));
            x -= 1;
            y -= 1;
        }
        x = previous_x;
        y = previous_y;
    }
    while x > 0 && y > 0 {
        matches.push(((x - 1) as usize, (y - 1) as usize));
        x -= 1;
        y -= 1;
    }
    if x != 0 || y != 0 {
        return None;
    }
    Some(matches)
}

fn myers_matches(
    base: &[&[u8]],
    side: &[&[u8]],
    max_distance: usize,
) -> Option<Vec<(usize, usize)>> {
    if base.is_empty() && side.is_empty() {
        return Some(Vec::new());
    }
    let max_distance = max_distance.min(base.len() + side.len());
    let offset = max_distance + 1;
    let mut v = vec![0isize; 2 * max_distance + 3];
    let mut trace = Vec::with_capacity(max_distance + 1);
    for distance in 0..=max_distance {
        let distance = distance as isize;
        let mut k = -distance;
        while k <= distance {
            let index = (offset as isize + k) as usize;
            let mut x = if k == -distance || (k != distance && v[index - 1] < v[index + 1]) {
                v[index + 1]
            } else {
                v[index - 1] + 1
            };
            let mut y = x - k;
            while x < base.len() as isize
                && y < side.len() as isize
                && base[x as usize] == side[y as usize]
            {
                x += 1;
                y += 1;
            }
            v[index] = x;
            if x == base.len() as isize && y == side.len() as isize {
                trace.push(v.clone());
                return backtrack_matches(base, side, &trace, offset);
            }
            k += 2;
        }
        trace.push(v.clone());
    }
    None
}

fn diff_text<'a>(base: &[&'a [u8]], side: &[&'a [u8]], side_id: u8) -> Option<Vec<TextChange<'a>>> {
    let mut prefix = 0;
    while prefix < base.len() && prefix < side.len() && base[prefix] == side[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < base.len() - prefix
        && suffix < side.len() - prefix
        && base[base.len() - 1 - suffix] == side[side.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let base_middle = &base[prefix..base.len() - suffix];
    let side_middle = &side[prefix..side.len() - suffix];
    let mut matches: Vec<(usize, usize)> = (0..prefix).map(|index| (index, index)).collect();
    matches.extend(
        myers_matches(base_middle, side_middle, MAX_TEXT_DIFF_DISTANCE)?
            .into_iter()
            .rev()
            .map(|(base, side)| (base + prefix, side + prefix)),
    );
    matches.extend(
        (0..suffix).map(|index| (base.len() - suffix + index, side.len() - suffix + index)),
    );
    Some(changes_from_matches(base, side, matches, side_id))
}

fn diff_bytes<'a>(base: &'a [u8], side: &'a [u8], side_id: u8) -> Option<Vec<TextChange<'a>>> {
    let base_parts: Vec<&[u8]> = base.iter().map(std::slice::from_ref).collect();
    let side_parts: Vec<&[u8]> = side.iter().map(std::slice::from_ref).collect();
    diff_text(&base_parts, &side_parts, side_id)
}

fn changes_conflict(a: &TextChange<'_>, b: &TextChange<'_>) -> bool {
    if a.side == b.side {
        return false;
    }
    if a.start == a.end && b.start == b.end {
        return a.start == b.start;
    }
    if a.start == a.end {
        return b.start <= a.start && a.start < b.end;
    }
    if b.start == b.end {
        return a.start <= b.start && b.start < a.end;
    }
    a.start < b.end && b.start < a.end
}

fn apply_text_changes(base: &[&[u8]], changes: &[TextChange<'_>]) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let mut cursor = 0;
    for change in changes {
        if change.start < cursor || change.end > base.len() {
            return None;
        }
        for line in &base[cursor..change.start] {
            output.extend_from_slice(line);
        }
        for line in &change.replacement {
            output.extend_from_slice(line);
        }
        if output.len() > MAX_TEXT_OUTPUT_BYTES {
            return None;
        }
        cursor = change.end;
    }
    for line in &base[cursor..] {
        output.extend_from_slice(line);
    }
    if output.len() > MAX_TEXT_OUTPUT_BYTES {
        return None;
    }
    Some(output)
}

fn coalesce_range_changes<'a>(mut changes: Vec<TextChange<'a>>) -> Option<Vec<TextChange<'a>>> {
    changes.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then(a.end.cmp(&b.end))
            .then(a.side.cmp(&b.side))
    });
    let mut merged: Vec<TextChange<'_>> = Vec::with_capacity(changes.len());
    for change in changes {
        if let Some(previous) = merged.last() {
            if previous.side != change.side
                && previous.start == change.start
                && previous.end == change.end
                && previous.replacement == change.replacement
            {
                continue;
            }
            if changes_conflict(previous, &change) {
                return None;
            }
        }
        merged.push(change);
    }
    Some(merged)
}

fn merge_range_changes<'a>(base: &[&'a [u8]], changes: Vec<TextChange<'a>>) -> Option<Vec<u8>> {
    apply_text_changes(base, &coalesce_range_changes(changes)?)
}

fn apply_byte_changes(base: &[u8], changes: &[TextChange<'_>]) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let mut cursor = 0;
    for change in changes {
        if change.start < cursor || change.end > base.len() {
            return None;
        }
        output.extend_from_slice(&base[cursor..change.start]);
        for replacement in &change.replacement {
            output.extend_from_slice(replacement);
        }
        if output.len() > MAX_TEXT_OUTPUT_BYTES {
            return None;
        }
        cursor = change.end;
    }
    output.extend_from_slice(&base[cursor..]);
    if output.len() > MAX_TEXT_OUTPUT_BYTES {
        return None;
    }
    Some(output)
}

fn merge_byte_changes(base: &[u8], changes: Vec<TextChange<'_>>) -> Option<Vec<u8>> {
    apply_byte_changes(base, &coalesce_range_changes(changes)?)
}

fn merge_text_content(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    let base_lines = split_text_lines(base);
    let ours_lines = split_text_lines(ours);
    let theirs_lines = split_text_lines(theirs);
    let mut changes = diff_text(&base_lines, &ours_lines, 0)?;
    changes.extend(diff_text(&base_lines, &theirs_lines, 1)?);
    merge_range_changes(&base_lines, changes)
}

fn merged_blob_metadata(
    store: &ObjectStore,
    base: &Entry,
    ours: &Entry,
    theirs: &Entry,
) -> Result<Option<Entry>> {
    if metadata_equal(store, ours, theirs)? {
        return Ok(Some(*ours));
    }
    if metadata_equal(store, ours, base)? {
        return Ok(Some(*theirs));
    }
    if metadata_equal(store, theirs, base)? {
        return Ok(Some(*ours));
    }
    Ok(None)
}

fn open_merge_blob(
    store: &ObjectStore,
    hash: &Hash,
) -> Result<Option<crate::object_store::BlobHandle>> {
    match store.open_blob(hash) {
        Ok(handle) => Ok(Some(handle)),
        Err(crate::error::CasError::Missing(_)) => Ok(None),
        Err(crate::error::CasError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn read_bounded_blob(store: &ObjectStore, entry: &Entry) -> Result<Option<Vec<u8>>> {
    if entry.kind != EntryKind::Blob {
        return Ok(None);
    }
    let Some(view) = open_merge_blob(store, &entry.hash)? else {
        return Ok(None);
    };
    if view.payload_size > MAX_TEXT_BLOB_BYTES {
        return Ok(None);
    }
    Ok(Some(store.read_blob(&entry.hash)?))
}

fn operation_changes<'a>(
    commit: &'a crate::commit::Commit,
    path: &[u8],
    side: u8,
) -> Option<Vec<TextChange<'a>>> {
    let mut changes = commit
        .edit_ops
        .iter()
        .filter(|op| op.path == path)
        .map(|op| {
            Some(TextChange {
                side,
                start: usize::try_from(op.start).ok()?,
                end: usize::try_from(op.end).ok()?,
                replacement: vec![op.replacement.as_slice()],
            })
        })
        .collect::<Option<Vec<_>>>()?;
    if changes.is_empty() {
        return None;
    }
    changes.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));
    Some(changes)
}

fn operation_chain_changes<'a>(
    store: &ObjectStore,
    commits: MergeCommits,
    path: &[u8],
    base_bytes: &'a [u8],
    head_bytes: &'a [u8],
    head_commit: &'a crate::commit::Commit,
    side: u8,
) -> Result<Option<Vec<TextChange<'a>>>> {
    let head = if side == 0 { commits.ours } else { commits.theirs };
    let mut current = head;
    let mut chain_len = 0usize;
    while current != commits.base {
        chain_len += 1;
        if chain_len > MAX_OPERATION_CHAIN_COMMITS {
            return Ok(None);
        }
        let commit = store.read_commit(&current)?;
        if commit.parents.len() != 1 {
            return Ok(None);
        }
        let parent = commit.parents[0];
        let current_root = store.tree_root_for_ref(&current)?;
        let Some(current_entry) = lookup_path(store, &current_root, path)? else {
            return Ok(None);
        };
        let parent_root = store.tree_root_for_ref(&parent)?;
        let Some(parent_entry) = lookup_path(store, &parent_root, path)? else {
            return Ok(None);
        };
        if current_entry.kind != parent_entry.kind {
            return Ok(None);
        }
        if current_entry.hash != parent_entry.hash {
            let Some(current_bytes) = read_bounded_blob(store, &current_entry)? else {
                return Ok(None);
            };
            let Some(parent_bytes) = read_bounded_blob(store, &parent_entry)? else {
                return Ok(None);
            };
            let Some(changes) = operation_changes(&commit, path, side) else {
                return Ok(None);
            };
            if apply_byte_changes(&parent_bytes, &changes).as_ref() != Some(&current_bytes) {
                return Ok(None);
            }
        }
        current = parent;
    }
    if chain_len == 1 {
        return Ok(operation_changes(head_commit, path, side));
    }
    let Some(changes) = diff_bytes(base_bytes, head_bytes, side) else {
        return Ok(None);
    };
    if apply_byte_changes(base_bytes, &changes).as_deref() != Some(head_bytes) {
        return Ok(None);
    }
    Ok(Some(changes))
}

fn try_merge_operations(
    store: &ObjectStore,
    commits: MergeCommits,
    path: &[u8],
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
) -> Result<Option<Entry>> {
    let (Some(base), Some(ours), Some(theirs)) = (base, ours, theirs) else {
        return Ok(None);
    };
    if base.kind != EntryKind::Blob
        || ours.kind != EntryKind::Blob
        || theirs.kind != EntryKind::Blob
    {
        return Ok(None);
    }
    let Some(mut merged) = merged_blob_metadata(store, &base, &ours, &theirs)? else {
        return Ok(None);
    };
    let ours_commit = store.read_commit(&commits.ours)?;
    let theirs_commit = store.read_commit(&commits.theirs)?;
    let Some(base_view) = open_merge_blob(store, &base.hash)? else {
        return Ok(None);
    };
    let Some(ours_view) = open_merge_blob(store, &ours.hash)? else {
        return Ok(None);
    };
    let Some(theirs_view) = open_merge_blob(store, &theirs.hash)? else {
        return Ok(None);
    };
    if [&base_view, &ours_view, &theirs_view]
        .iter()
        .any(|view| view.payload_size > MAX_TEXT_BLOB_BYTES)
    {
        return Ok(None);
    }
    let base_bytes = store.read_blob(&base.hash)?;
    let ours_bytes = store.read_blob(&ours.hash)?;
    let theirs_bytes = store.read_blob(&theirs.hash)?;
    let Some(mut ours_changes) = operation_chain_changes(
        store,
        commits,
        path,
        &base_bytes,
        &ours_bytes,
        &ours_commit,
        0,
    )? else {
        return Ok(None);
    };
    let Some(theirs_changes) = operation_chain_changes(
        store,
        commits,
        path,
        &base_bytes,
        &theirs_bytes,
        &theirs_commit,
        1,
    )? else {
        return Ok(None);
    };
    ours_changes.extend(theirs_changes);
    let Some(content) = merge_byte_changes(&base_bytes, ours_changes) else {
        return Ok(None);
    };
    merged.hash = store.write_blob(&content)?;
    Ok(Some(merged))
}

fn try_merge_chunks(
    store: &ObjectStore,
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
) -> Result<Option<Entry>> {
    let (Some(base), Some(ours), Some(theirs)) = (base, ours, theirs) else {
        return Ok(None);
    };
    if base.kind != EntryKind::Blob
        || ours.kind != EntryKind::Blob
        || theirs.kind != EntryKind::Blob
        || !store.identity_v4()
    {
        return Ok(None);
    }
    let Some(mut merged) = merged_blob_metadata(store, &base, &ours, &theirs)? else {
        return Ok(None);
    };
    let Some(base_view) = open_merge_blob(store, &base.hash)? else {
        return Ok(None);
    };
    let Some(ours_view) = open_merge_blob(store, &ours.hash)? else {
        return Ok(None);
    };
    let Some(theirs_view) = open_merge_blob(store, &theirs.hash)? else {
        return Ok(None);
    };
    if base_view.payload_size != ours_view.payload_size
        || base_view.payload_size != theirs_view.payload_size
    {
        return Ok(None);
    }
    let (Some(base_chunks), Some(ours_chunks), Some(theirs_chunks)) =
        (&base_view.chunks, &ours_view.chunks, &theirs_view.chunks)
    else {
        return Ok(None);
    };
    if base_chunks.len() != ours_chunks.len() || base_chunks.len() != theirs_chunks.len() {
        return Ok(None);
    }
    let mut merged_chunks = Vec::with_capacity(base_chunks.len());
    for (index, ((base, ours), theirs)) in base_chunks
        .iter()
        .zip(ours_chunks)
        .zip(theirs_chunks)
        .enumerate()
    {
        let selected = if ours == theirs {
            ours
        } else if ours == base {
            theirs
        } else if theirs == base {
            ours
        } else {
            return Ok(None);
        };
        let expected = crate::object_store::chunk_len_at(base_view.payload_size, index as u64);
        if store.chunk_len(selected)? != expected {
            return Ok(None);
        }
        merged_chunks.push(*selected);
    }
    if merged_chunks.as_slice() == base_chunks.as_slice() {
        merged.hash = base.hash;
    } else if merged_chunks.as_slice() == ours_chunks.as_slice() {
        merged.hash = ours.hash;
    } else if merged_chunks.as_slice() == theirs_chunks.as_slice() {
        merged.hash = theirs.hash;
    } else {
        merged.hash = store.manifest_identity(base_view.payload_size, &merged_chunks, ZERO_HASH);
        store.write_manifest(base_view.payload_size, &merged_chunks, &merged.hash)?;
    }
    Ok(Some(merged))
}

fn try_merge_text(
    store: &ObjectStore,
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
) -> Result<Option<Entry>> {
    let (Some(base), Some(ours), Some(theirs)) = (base, ours, theirs) else {
        return Ok(None);
    };
    if base.kind != EntryKind::Blob
        || ours.kind != EntryKind::Blob
        || theirs.kind != EntryKind::Blob
    {
        return Ok(None);
    }
    let Some(mut merged) = merged_blob_metadata(store, &base, &ours, &theirs)? else {
        return Ok(None);
    };
    let Some(base_view) = open_merge_blob(store, &base.hash)? else {
        return Ok(None);
    };
    let Some(ours_view) = open_merge_blob(store, &ours.hash)? else {
        return Ok(None);
    };
    let Some(theirs_view) = open_merge_blob(store, &theirs.hash)? else {
        return Ok(None);
    };
    if [&base_view, &ours_view, &theirs_view]
        .iter()
        .any(|view| view.payload_size > MAX_TEXT_BLOB_BYTES)
    {
        return Ok(None);
    }
    let base_bytes = store.read_blob(&base.hash)?;
    let ours_bytes = store.read_blob(&ours.hash)?;
    let theirs_bytes = store.read_blob(&theirs.hash)?;
    if [&base_bytes, &ours_bytes, &theirs_bytes]
        .iter()
        .any(|bytes| bytes.contains(&0) || std::str::from_utf8(bytes).is_err())
    {
        return Ok(None);
    }
    let Some(content) = merge_text_content(&base_bytes, &ours_bytes, &theirs_bytes) else {
        return Ok(None);
    };
    merged.hash = store.write_blob(&content)?;
    Ok(Some(merged))
}

/// Standard three-way decision per path, then bounded content merges and
/// conflict classification. Every automatic merge falls back to this path's
/// original snapshots when its inputs or budget are not provably compatible.
fn decide(
    store: &ObjectStore,
    path: &[u8],
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
    commits: MergeCommits,
) -> Result<Decision> {
    if sides_equal(store, ours.as_ref(), theirs.as_ref())? {
        return Ok(match ours {
            Some(entry) => Decision::Take(entry),
            None => Decision::Drop,
        });
    }
    if sides_equal(store, ours.as_ref(), base.as_ref())? {
        return Ok(match theirs {
            Some(entry) => Decision::Take(entry),
            None => Decision::Drop,
        });
    }
    if sides_equal(store, theirs.as_ref(), base.as_ref())? {
        return Ok(match ours {
            Some(entry) => Decision::Take(entry),
            None => Decision::Drop,
        });
    }
    if let Some(merged) = try_merge_operations(store, commits, path, base, ours, theirs)? {
        return Ok(Decision::Take(merged));
    }
    if let Some(merged) = try_merge_chunks(store, base, ours, theirs)? {
        return Ok(Decision::Take(merged));
    }
    let structured_metadata = match (&base, &ours, &theirs) {
        (Some(base), Some(ours), Some(theirs)) => {
            merged_blob_metadata(store, base, ours, theirs)?
        }
        _ => None,
    };
    if let Some(merged) = crate::structured_merge::try_merge_json(
        store,
        path,
        base,
        ours,
        theirs,
        structured_metadata,
    )? {
        return Ok(Decision::Take(merged));
    }
    if let Some(merged) = try_merge_text(store, base, ours, theirs)? {
        return Ok(Decision::Take(merged));
    }
    Ok(Decision::Conflict(Box::new(MergeConflict {
        path: path.to_vec(),
        kind: classify_conflict(&base, &ours, &theirs),
        base,
        ours,
        theirs,
        resolution: None,
    })))
}

/// Classifies a conflict whose three sides are pairwise unequal. Reached
/// shapes: both sides added (base absent), both edited, or exactly one side
/// deleted. The final arm is unreachable through `decide` (any all-equal
/// triple returned earlier) and picks the least surprising kind rather than
/// panicking.
fn classify_conflict(
    base: &Option<Entry>,
    ours: &Option<Entry>,
    theirs: &Option<Entry>,
) -> MergeConflictKind {
    let kind = |e: &Option<Entry>| e.as_ref().map(|e| e.kind);
    match (kind(base), kind(ours), kind(theirs)) {
        (None, Some(ko), Some(kt)) => {
            if ko == kt {
                MergeConflictKind::AddAdd
            } else {
                MergeConflictKind::Structural
            }
        }
        (Some(_), None, Some(_)) | (Some(_), Some(_), None) => MergeConflictKind::DeleteEdit,
        (Some(_), Some(ko), Some(kt)) => {
            if ko == kt {
                MergeConflictKind::BothModified
            } else {
                MergeConflictKind::Structural
            }
        }
        _ => MergeConflictKind::BothModified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attrs::{write_attrs_block, AttrsBlock};
    use crate::commit::Commit;
    use crate::hash::object_hash;
    use crate::tree_serialize::{rebuild_working_tree, serialize_working_tree_v2};

    fn tmp_store() -> (tempfile::TempDir, ObjectStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ObjectStore::new(dir.path());
        store.init_layout().expect("init_layout");
        (dir, store)
    }

    fn f(content: &[u8]) -> Entry {
        Entry {
            kind: EntryKind::Blob,
            hash: object_hash(b"blob", content),
            mode: 0o100644,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }

    fn blob(store: &ObjectStore, content: &[u8]) -> Entry {
        let mut entry = f(content);
        entry.hash = store.write_blob(content).expect("write blob");
        entry
    }

    fn d() -> Entry {
        Entry {
            kind: EntryKind::Tree,
            hash: ZERO_HASH,
            mode: 0o40755,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }

    fn with_uid(mut e: Entry, uid: u32) -> Entry {
        e.uid = uid;
        e
    }

    fn with_gid(mut e: Entry, gid: u32) -> Entry {
        e.gid = gid;
        e
    }

    fn with_attrs(mut e: Entry, attrs: Option<Hash>) -> Entry {
        e.attrs = attrs;
        e
    }

    /// Build a v2 tree from `entries` and commit it over `parents`.
    fn commit_entries(store: &ObjectStore, entries: &[(&str, Entry)], parents: Vec<Hash>) -> Hash {
        let wt = WorkingTree::new();
        for (path, entry) in entries {
            wt.upsert(path.as_bytes(), *entry);
        }
        let mut written = Vec::new();
        let root = serialize_working_tree_v2(&wt, store, &mut written, None).expect("serialize v2");
        store
            .write_commit(&Commit::new(root, parents, 0))
            .expect("write commit")
    }

    fn commit_entries_with_ops(
        store: &ObjectStore,
        entries: &[(&str, Entry)],
        parents: Vec<Hash>,
        edit_ops: Vec<crate::commit::EditOp>,
    ) -> Hash {
        let wt = WorkingTree::new();
        for (path, entry) in entries {
            wt.upsert(path.as_bytes(), *entry);
        }
        let mut written = Vec::new();
        let root = serialize_working_tree_v2(&wt, store, &mut written, None).expect("serialize v2");
        let mut commit = Commit::new(root, parents, 0);
        commit.edit_ops = edit_ops;
        store.write_commit(&commit).expect("write commit")
    }

    fn expect_merged(outcome: MergeTreeOutcome) -> WorkingTree {
        match outcome {
            MergeTreeOutcome::Merged(wt) => wt,
            MergeTreeOutcome::Conflicts(c) => panic!("unexpected conflicts: {c:?}"),
        }
    }

    fn expect_conflicts(outcome: MergeTreeOutcome) -> Vec<MergeConflict> {
        match outcome {
            MergeTreeOutcome::Conflicts(c) => c,
            MergeTreeOutcome::Merged(_) => panic!("expected conflicts, got a clean merge"),
        }
    }

    #[test]
    fn merge_base_common_ancestor_and_ff_up_to_date_semantics() {
        let (_dir, s) = tmp_store();
        let r = commit_entries(&s, &[("/a", f(b"r"))], vec![]);
        let a = commit_entries(&s, &[("/a", f(b"a"))], vec![r]);
        let b = commit_entries(&s, &[("/a", f(b"r")), ("/b", f(b"b"))], vec![r]);
        let c = commit_entries(&s, &[("/a", f(b"a")), ("/b", f(b"b"))], vec![a.clone()]);

        // single common ancestor
        assert_eq!(merge_base(&s, &a, &b).unwrap(), Some(r));
        // self and strict-ancestor bases (fast-forward / up-to-date inputs)
        assert_eq!(merge_base(&s, &a, &a).unwrap(), Some(a));
        assert_eq!(merge_base(&s, &a, &c).unwrap(), Some(a));
        assert_eq!(merge_base(&s, &b, &c).unwrap(), Some(r));
        assert!(is_ancestor(&s, &r, &c).unwrap());
        assert!(is_ancestor(&s, &a, &c).unwrap());
        assert!(!is_ancestor(&s, &b, &c).unwrap());
        assert!(is_ancestor(&s, &c, &c).unwrap());
        assert!(!is_ancestor(&s, &c, &b).unwrap());

        // unrelated histories
        let other_root = commit_entries(&s, &[("/x", f(b"x"))], vec![]);
        assert_eq!(merge_base(&s, &a, &other_root).unwrap(), None);
        assert!(!is_ancestor(&s, &a, &other_root).unwrap());
    }

    #[test]
    fn merge_base_multi_parent_traversal_and_lexicographic_tie() {
        let (_dir, s) = tmp_store();
        let r = commit_entries(&s, &[("/a", f(b"r"))], vec![]);
        let x = commit_entries(&s, &[("/a", f(b"x"))], vec![r]);
        let y = commit_entries(&s, &[("/a", f(b"r")), ("/y", f(b"y"))], vec![r]);
        // Two merge commits over the same parents: common ancestors are
        // {r, x, y}; r is dominated by both, x and y tie.
        let m1 = commit_entries(
            &s,
            &[("/a", f(b"x")), ("/y", f(b"y"))],
            vec![x.clone(), y.clone()],
        );
        let m2 = commit_entries(
            &s,
            &[("/a", f(b"x")), ("/y", f(b"y"))],
            vec![y.clone(), x.clone()],
        );
        let expect = x.min(y);
        assert_eq!(merge_base(&s, &m1, &m2).unwrap(), Some(expect));

        // Multi-parent traversal: c descends from x only; m1 reaches it
        // through its first parent.
        let c = commit_entries(&s, &[("/a", f(b"x")), ("/c", f(b"c"))], vec![x.clone()]);
        assert_eq!(merge_base(&s, &m1, &c).unwrap(), Some(x));
    }

    #[test]
    fn disjoint_changes_merge_clean_and_tree_hash_is_ignored() {
        let (_dir, s) = tmp_store();
        let base = commit_entries(
            &s,
            &[("/d", d()), ("/d/a", f(b"base-a")), ("/d/b", f(b"base-b"))],
            vec![],
        );
        let ours = commit_entries(
            &s,
            &[("/d", d()), ("/d/a", f(b"ours-a")), ("/d/b", f(b"base-b"))],
            vec![base],
        );
        let theirs = commit_entries(
            &s,
            &[
                ("/d", d()),
                ("/d/a", f(b"base-a")),
                ("/d/b", f(b"theirs-b")),
            ],
            vec![base],
        );

        // Premise: the two sides' directory entries really do differ in tree
        // hash — the merge must not compare it.
        let ours_map = flatten_tree(&s, &s.tree_root_for_ref(&ours).unwrap()).unwrap();
        let theirs_map = flatten_tree(&s, &s.tree_root_for_ref(&theirs).unwrap()).unwrap();
        assert_ne!(
            ours_map.get(b"/d".as_slice()).unwrap().hash,
            theirs_map.get(b"/d".as_slice()).unwrap().hash
        );

        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(wt.lookup(b"/d/a").unwrap().hash, f(b"ours-a").hash);
        assert_eq!(wt.lookup(b"/d/b").unwrap().hash, f(b"theirs-b").hash);
        assert_eq!(wt.lookup(b"/d").unwrap().kind, EntryKind::Tree);

        // The merged tree serializes back into a real v2 tree and rebuilds.
        let mut written = Vec::new();
        let root = serialize_working_tree_v2(&wt, &s, &mut written, None).expect("serialize");
        let rebuilt = WorkingTree::new();
        rebuild_working_tree(&root, &s, &rebuilt).expect("rebuild");
        assert_eq!(rebuilt.lookup(b"/d/a").unwrap().hash, f(b"ours-a").hash);
        assert_eq!(rebuilt.lookup(b"/d/b").unwrap().hash, f(b"theirs-b").hash);
    }

    #[test]
    fn unchanged_subtrees_are_not_expanded() {
        let (_dir, s) = tmp_store();
        let base = commit_entries(
            &s,
            &[
                ("/u", d()),
                ("/u/a", f(b"a")),
                ("/u/b", f(b"b")),
                ("/d", d()),
                ("/d/x", f(b"base")),
            ],
            vec![],
        );
        let ours = commit_entries(
            &s,
            &[
                ("/u", d()),
                ("/u/a", f(b"a")),
                ("/u/b", f(b"b")),
                ("/d", d()),
                ("/d/x", f(b"ours")),
            ],
            vec![base],
        );
        let theirs = commit_entries(
            &s,
            &[
                ("/u", d()),
                ("/u/a", f(b"a")),
                ("/u/b", f(b"b")),
                ("/d", d()),
                ("/d/x", f(b"base")),
                ("/d/y", f(b"theirs")),
            ],
            vec![base],
        );
        let mut decided = BTreeMap::new();
        merge_decisions(
            &s,
            &s.tree_root_for_ref(&base).unwrap(),
            &s.tree_root_for_ref(&ours).unwrap(),
            &s.tree_root_for_ref(&theirs).unwrap(),
            MergeCommits { base, ours, theirs },
            &mut decided,
        )
        .unwrap();
        assert!(matches!(
            decided.get(b"/u".as_slice()),
            Some(Decision::Take(_))
        ));
        assert!(!decided.contains_key(b"/u/a".as_slice()));
        assert!(!decided.contains_key(b"/u/b".as_slice()));
        assert!(decided.contains_key(b"/d/x".as_slice()));
        assert!(decided.contains_key(b"/d/y".as_slice()));
    }

    #[test]
    fn myers_scripts_rebuild_every_small_input() {
        let alphabet = [b"a".as_slice(), b"b".as_slice()];
        let mut sequences = vec![Vec::new()];
        for len in 1..=4 {
            for bits in 0..(1usize << len) {
                sequences.push(
                    (0..len)
                        .map(|index| alphabet[(bits >> index) & 1])
                        .collect(),
                );
            }
        }
        for base in &sequences {
            for side in &sequences {
                let changes = diff_text(base, side, 0).expect("small diff within budget");
                let rebuilt = apply_text_changes(base, &changes).expect("apply edit script");
                assert_eq!(rebuilt, side.concat(), "base={base:?} side={side:?}");
                if base == side {
                    assert!(changes.is_empty(), "identical input produced {changes:?}");
                }
            }
        }
        let base = [b"a".as_slice(), b"a", b"a"];
        let side = [b"a".as_slice(), b"b", b"a"];
        let changes = diff_text(&base, &side, 0).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!((changes[0].start, changes[0].end), (1, 2));
        assert_eq!(changes[0].replacement, vec![b"b".as_slice()]);
    }

    #[test]
    fn text_merge_handles_disjoint_adjacent_and_deleted_lines() {
        let (_dir, s) = tmp_store();
        let base_bytes = b"a\nb\nc\nd\n";
        let ours_bytes = b"a\nours\nc\nd\n";
        let theirs_bytes = b"a\nb\ntheirs\nd\n";
        let base = commit_entries(&s, &[("/f", blob(&s, base_bytes))], vec![]);
        let ours = commit_entries(&s, &[("/f", blob(&s, ours_bytes))], vec![base]);
        let theirs = commit_entries(&s, &[("/f", blob(&s, theirs_bytes))], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        let expected = s.write_blob(b"a\nours\ntheirs\nd\n").unwrap();
        assert_eq!(wt.lookup(b"/f").unwrap().hash, expected);

        let theirs_delete = commit_entries(&s, &[("/f", blob(&s, b"a\nb\nd\n"))], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs_delete).unwrap());
        let expected = s.write_blob(b"a\nours\nd\n").unwrap();
        assert_eq!(wt.lookup(b"/f").unwrap().hash, expected);

        let crlf = merge_text_content(b"a\r\nb\r\n", b"x\r\nb\r\n", b"a\r\ny\r\n").unwrap();
        assert_eq!(crlf, b"x\r\ny\r\n");
    }

    #[test]
    fn insertions_at_distinct_positions_merge_cleanly() {
        assert_eq!(
            merge_text_content(b"a\nb\n", b"ours\na\nb\n", b"a\nb\ntheirs\n"),
            Some(b"ours\na\nb\ntheirs\n".to_vec())
        );
        assert_eq!(
            merge_text_content(b"a\n", b"ours\na\n", b"theirs\na\n"),
            None
        );
    }

    #[test]
    fn json_object_merge_handles_same_line_field_changes() {
        let (_dir, s) = tmp_store();
        let base = commit_entries(&s, &[("/config.json", blob(&s, br#"{"a":1,"b":2}"#))], vec![]);
        let ours = commit_entries(&s, &[("/config.json", blob(&s, br#"{"a":3,"b":2}"#))], vec![base]);
        let theirs = commit_entries(&s, &[("/config.json", blob(&s, br#"{"a":1,"b":4}"#))], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        let bytes = s.read_blob(&wt.lookup(b"/config.json").unwrap().hash).unwrap();
        let merged = crate::structured_merge::parse_json(&bytes).unwrap();
        assert_eq!(merged["a"], 3);
        assert_eq!(merged["b"], 4);
    }

    #[test]
    fn text_merge_combines_independent_metadata_and_content() {
        let (_dir, s) = tmp_store();
        let base_entry = blob(&s, b"a\nb\n");
        let ours_entry = with_uid(base_entry, 1001);
        let theirs_entry = blob(&s, b"a\ntheirs\n");
        let base = commit_entries(&s, &[("/f", base_entry)], vec![]);
        let ours = commit_entries(&s, &[("/f", ours_entry)], vec![base]);
        let theirs = commit_entries(&s, &[("/f", theirs_entry)], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        let merged = wt.lookup(b"/f").unwrap();
        assert_eq!(merged.uid, 1001);
        assert_eq!(merged.hash, theirs_entry.hash);
    }

    #[test]
    fn text_merge_falls_back_for_overlap_binary_and_budget() {
        let (_dir, s) = tmp_store();
        assert_eq!(
            merge_text_content(b"a\nb\n", b"a\nours\n", b"a\ntheirs\n"),
            None
        );
        assert_eq!(
            merge_text_content(b"a\n", b"ours\na\n", b"theirs\na\n"),
            None
        );

        let base = commit_entries(&s, &[("/f", blob(&s, b"a\0b\n"))], vec![]);
        let ours = commit_entries(&s, &[("/f", blob(&s, b"ours\0b\n"))], vec![base]);
        let theirs = commit_entries(&s, &[("/f", blob(&s, b"a\0theirs\n"))], vec![base]);
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);

        let base: Vec<u8> = (0..300)
            .map(|_| b"base\n".as_slice())
            .flatten()
            .copied()
            .collect();
        let ours: Vec<u8> = (0..300)
            .map(|_| b"ours\n".as_slice())
            .flatten()
            .copied()
            .collect();
        let theirs = [base.as_slice(), b"theirs\n".as_slice()].concat();
        assert!(merge_text_content(&base, &ours, &theirs).is_none());
    }

    #[test]
    fn verified_edit_operations_merge_without_line_diff() {
        let (_dir, s) = tmp_store();
        let op = |start, end, replacement: &[u8]| crate::commit::EditOp {
            path: b"/f".to_vec(),
            start,
            end,
            replacement: replacement.to_vec(),
        };
        let base = commit_entries(&s, &[("/f", blob(&s, b"abcdefgh"))], vec![]);
        let ours = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aOOdefgh"))],
            vec![base],
            vec![op(1, 3, b"OO")],
        );
        let theirs = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abcdeTgh"))],
            vec![base],
            vec![op(5, 6, b"T")],
        );
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(
            s.read_blob(&wt.lookup(b"/f").unwrap().hash).unwrap(),
            b"aOOdeTgh"
        );

        let tampered = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aXXdefgh"))],
            vec![base],
            vec![op(1, 3, b"OO")],
        );
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &tampered, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1, "a tampered log must not be trusted");

        let overlapping = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abcdXXXh"))],
            vec![base],
            vec![op(4, 7, b"XXX")],
        );
        let conflicts =
            expect_conflicts(three_way_merge(&s, &base, &overlapping, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);

        let ours_insert = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abOOcdefgh"))],
            vec![base],
            vec![op(2, 2, b"OO")],
        );
        let theirs_insert = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abcdeTfgh"))],
            vec![base],
            vec![op(5, 5, b"T")],
        );
        let wt = expect_merged(three_way_merge(&s, &base, &ours_insert, &theirs_insert).unwrap());
        assert_eq!(
            s.read_blob(&wt.lookup(b"/f").unwrap().hash).unwrap(),
            b"abOOcdeTfgh"
        );
    }

    #[test]
    fn multi_commit_operation_chains_fold_and_merge() {
        let (_dir, s) = tmp_store();
        let op = |start, end, replacement: &[u8]| crate::commit::EditOp {
            path: b"/f".to_vec(),
            start,
            end,
            replacement: replacement.to_vec(),
        };
        let base = commit_entries(&s, &[("/f", blob(&s, b"abcdefgh"))], vec![]);
        let ours_1 = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aOOdefgh"))],
            vec![base],
            vec![op(1, 3, b"OO")],
        );
        let ours_neutral = commit_entries(
            &s,
            &[("/f", blob(&s, b"aOOdefgh")), ("/other", f(b"neutral"))],
            vec![ours_1],
        );
        let ours_2 = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aOOdefZh"))],
            vec![ours_neutral],
            vec![op(6, 7, b"Z")],
        );
        let theirs = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abcdeTgh"))],
            vec![base],
            vec![op(5, 6, b"T")],
        );
        let wt = expect_merged(three_way_merge(&s, &base, &ours_2, &theirs).unwrap());
        assert_eq!(s.read_blob(&wt.lookup(b"/f").unwrap().hash).unwrap(), b"aOOdeTZh");
        assert_eq!(s.read_commit(&ours_2).unwrap().parents, vec![ours_neutral]);
    }

    #[test]
    fn multi_commit_folding_normalizes_insertions_and_deletions() {
        let (_dir, s) = tmp_store();
        let op = |start, end, replacement: &[u8]| crate::commit::EditOp {
            path: b"/f".to_vec(),
            start,
            end,
            replacement: replacement.to_vec(),
        };
        let base = commit_entries(&s, &[("/f", blob(&s, b"abcdef"))], vec![]);
        let ours_1 = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abXXcdef"))],
            vec![base],
            vec![op(2, 2, b"XX")],
        );
        let ours_2 = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abXXef"))],
            vec![ours_1],
            vec![op(4, 6, b"")],
        );
        let theirs = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"Tbcdef"))],
            vec![base],
            vec![op(0, 1, b"T")],
        );
        let wt = expect_merged(three_way_merge(&s, &base, &ours_2, &theirs).unwrap());
        assert_eq!(s.read_blob(&wt.lookup(b"/f").unwrap().hash).unwrap(), b"TbXXef");
    }

    #[test]
    fn operation_chain_depth_is_bounded() {
        let (_dir, s) = tmp_store();
        let op = |start, end, replacement: &[u8]| crate::commit::EditOp {
            path: b"/f".to_vec(),
            start,
            end,
            replacement: replacement.to_vec(),
        };
        let base = commit_entries(&s, &[("/f", blob(&s, b"abcdefgh"))], vec![]);
        let mut head = base;
        for index in 0..=MAX_OPERATION_CHAIN_COMMITS {
            let content = if index % 2 == 0 { b"Xbcdefgh" } else { b"abcdefgh" };
            let replacement = if index % 2 == 0 { b"X" } else { b"a" };
            head = commit_entries_with_ops(
                &s,
                &[("/f", blob(&s, content))],
                vec![head],
                vec![op(0, 1, replacement)],
            );
        }
        let theirs = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abcdeTgh"))],
            vec![base],
            vec![op(5, 6, b"T")],
        );
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &head, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);
    }

    #[test]
    fn multi_commit_operation_chains_fail_closed_on_bad_links() {
        let (_dir, s) = tmp_store();
        let op = |start, end, replacement: &[u8]| crate::commit::EditOp {
            path: b"/f".to_vec(),
            start,
            end,
            replacement: replacement.to_vec(),
        };
        let base = commit_entries(&s, &[("/f", blob(&s, b"abcdefgh"))], vec![]);
        let ours_1 = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aOOdefgh"))],
            vec![base],
            vec![op(1, 3, b"OO")],
        );
        let theirs = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"abcdeTgh"))],
            vec![base],
            vec![op(5, 6, b"T")],
        );
        let missing_ops = commit_entries(&s, &[("/f", blob(&s, b"aOOdefZh"))], vec![ours_1]);
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &missing_ops, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);

        let tampered = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aXXdefgh"))],
            vec![ours_1],
            vec![op(6, 7, b"Z")],
        );
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &tampered, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);

        let merge_link = commit_entries_with_ops(
            &s,
            &[("/f", blob(&s, b"aOOdefZh"))],
            vec![ours_1, base],
            vec![op(6, 7, b"Z")],
        );
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &merge_link, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);
    }

    #[test]
    fn disjoint_chunk_changes_reuse_existing_manifest_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("version"), b"4\n").unwrap();
        let s = ObjectStore::new_pack(&root);
        s.init_layout().unwrap();
        assert!(s.identity_v4());
        let mut base_bytes = vec![b'a'; crate::object_store::CHUNK_SIZE];
        base_bytes.extend(vec![b'b'; crate::object_store::CHUNK_SIZE]);
        let mut ours_bytes = base_bytes.clone();
        ours_bytes[17] = b'x';
        let mut theirs_bytes = base_bytes.clone();
        theirs_bytes[crate::object_store::CHUNK_SIZE + 23] = b'y';
        let base_entry = blob(&s, &base_bytes);
        let ours_entry = blob(&s, &ours_bytes);
        let theirs_entry = blob(&s, &theirs_bytes);
        let base = commit_entries(&s, &[("/f", base_entry)], vec![]);
        let ours = commit_entries(&s, &[("/f", ours_entry)], vec![base]);
        let theirs = commit_entries(&s, &[("/f", theirs_entry)], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        let merged = wt.lookup(b"/f").unwrap();
        let expected = [
            &ours_bytes[..crate::object_store::CHUNK_SIZE],
            &theirs_bytes[crate::object_store::CHUNK_SIZE..],
        ]
        .concat();
        assert_eq!(s.read_blob(&merged.hash).unwrap(), expected);
        let merged_chunks = s.open_blob(&merged.hash).unwrap().chunks.unwrap();
        let ours_chunks = s.open_blob(&ours_entry.hash).unwrap().chunks.unwrap();
        let theirs_chunks = s.open_blob(&theirs_entry.hash).unwrap().chunks.unwrap();
        assert_eq!(merged_chunks[0], ours_chunks[0]);
        assert_eq!(merged_chunks[1], theirs_chunks[1]);

        let mut ours_same = base_bytes.clone();
        ours_same[11] = b'o';
        let mut theirs_same = base_bytes.clone();
        theirs_same[13] = b't';
        let ours = commit_entries(&s, &[("/f", blob(&s, &ours_same))], vec![base]);
        let theirs = commit_entries(&s, &[("/f", blob(&s, &theirs_same))], vec![base]);
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);
    }

    #[test]
    fn same_file_conflict_is_both_modified() {
        let (_dir, s) = tmp_store();
        let base = commit_entries(&s, &[("/f", f(b"base")), ("/keep", f(b"k"))], vec![]);
        let ours = commit_entries(&s, &[("/f", f(b"ours")), ("/keep", f(b"k"))], vec![base]);
        let theirs = commit_entries(&s, &[("/f", f(b"theirs")), ("/keep", f(b"k"))], vec![base]);

        let conflicts = expect_conflicts(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(conflicts.len(), 1);
        let c = &conflicts[0];
        assert_eq!(c.path, b"/f".to_vec());
        assert_eq!(c.kind, MergeConflictKind::BothModified);
        assert_eq!(c.base, Some(f(b"base")));
        assert_eq!(c.ours, Some(f(b"ours")));
        assert_eq!(c.theirs, Some(f(b"theirs")));
        assert_eq!(c.resolution, None);
    }

    #[test]
    fn delete_edit_conflicts_in_both_directions_and_both_delete_is_clean() {
        let (_dir, s) = tmp_store();
        let base = commit_entries(&s, &[("/f", f(b"base")), ("/keep", f(b"k"))], vec![]);
        // ours deletes /f, theirs edits it
        let ours_del = commit_entries(&s, &[("/keep", f(b"k"))], vec![base]);
        let theirs_edit =
            commit_entries(&s, &[("/f", f(b"theirs")), ("/keep", f(b"k"))], vec![base]);
        let conflicts =
            expect_conflicts(three_way_merge(&s, &base, &ours_del, &theirs_edit).unwrap());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, b"/f".to_vec());
        assert_eq!(conflicts[0].kind, MergeConflictKind::DeleteEdit);
        assert_eq!(conflicts[0].base, Some(f(b"base")));
        assert_eq!(conflicts[0].ours, None);
        assert_eq!(conflicts[0].theirs, Some(f(b"theirs")));

        // reverse: ours edits, theirs deletes
        let ours_edit = commit_entries(&s, &[("/f", f(b"ours")), ("/keep", f(b"k"))], vec![base]);
        let theirs_del = commit_entries(&s, &[("/keep", f(b"k"))], vec![base]);
        let conflicts =
            expect_conflicts(three_way_merge(&s, &base, &ours_edit, &theirs_del).unwrap());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, MergeConflictKind::DeleteEdit);
        assert_eq!(conflicts[0].ours, Some(f(b"ours")));
        assert_eq!(conflicts[0].theirs, None);

        // both delete → clean, path absent from the merged tree
        let wt = expect_merged(three_way_merge(&s, &base, &ours_del, &theirs_del).unwrap());
        assert!(wt.lookup(b"/f").is_none());
        assert_eq!(wt.lookup(b"/keep").unwrap().hash, f(b"k").hash);
    }

    #[test]
    fn file_dir_conflicts_are_structural() {
        let (_dir, s) = tmp_store();

        // (a) same-path kind swap: base file, ours turns it into a dir,
        // theirs edits the file.
        let base_a = commit_entries(&s, &[("/q", f(b"base-q"))], vec![]);
        let ours_a = commit_entries(&s, &[("/q", d()), ("/q/x", f(b"new"))], vec![base_a]);
        let theirs_a = commit_entries(&s, &[("/q", f(b"theirs-q"))], vec![base_a]);
        let conflicts = expect_conflicts(three_way_merge(&s, &base_a, &ours_a, &theirs_a).unwrap());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, b"/q".to_vec());
        assert_eq!(conflicts[0].kind, MergeConflictKind::Structural);
        assert_eq!(conflicts[0].base, Some(f(b"base-q")));
        assert!(entries_equal(&s, &conflicts[0].ours.unwrap(), &d()).unwrap());
        assert_eq!(conflicts[0].theirs, Some(f(b"theirs-q")));

        // (b) ancestry: ours replaces the dir /p with a file while theirs
        // keeps the dir and edits /p/x → Structural at /p plus DeleteEdit
        // at /p/x.
        let base_b = commit_entries(&s, &[("/p", d()), ("/p/x", f(b"base-x"))], vec![]);
        let ours_b = commit_entries(&s, &[("/p", f(b"file"))], vec![base_b]);
        let theirs_b = commit_entries(&s, &[("/p", d()), ("/p/x", f(b"theirs-x"))], vec![base_b]);
        let conflicts = expect_conflicts(three_way_merge(&s, &base_b, &ours_b, &theirs_b).unwrap());
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0].path, b"/p".to_vec());
        assert_eq!(conflicts[0].kind, MergeConflictKind::Structural);
        assert!(entries_equal(&s, &conflicts[0].base.unwrap(), &d()).unwrap());
        assert_eq!(conflicts[0].ours, Some(f(b"file")));
        assert!(entries_equal(&s, &conflicts[0].theirs.unwrap(), &d()).unwrap());
        assert_eq!(conflicts[1].path, b"/p/x".to_vec());
        assert_eq!(conflicts[1].kind, MergeConflictKind::DeleteEdit);
        assert_eq!(conflicts[1].base, Some(f(b"base-x")));
        assert_eq!(conflicts[1].ours, None);
        assert_eq!(conflicts[1].theirs, Some(f(b"theirs-x")));
    }

    #[test]
    fn metadata_only_changes_are_compared() {
        let (_dir, s) = tmp_store();
        let same = f(b"same");
        let attrs_a = write_attrs_block(
            &s,
            &AttrsBlock {
                xattrs: vec![(b"user.p".to_vec(), b"a".to_vec())],
                device: None,
                inode_id: None,
            },
        )
        .unwrap();

        // (a) one-sided metadata change merges clean.
        let base = commit_entries(&s, &[("/m", same)], vec![]);
        let ours = commit_entries(&s, &[("/m", with_uid(same, 1001))], vec![base]);
        let theirs = commit_entries(&s, &[("/m", same)], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(wt.lookup(b"/m").unwrap().uid, 1001);
        assert_eq!(wt.lookup(b"/m").unwrap().hash, same.hash);

        // (b) both sides change metadata differently (same content hash on
        // all three sides) → BothModified: metadata is not ignored.
        let ours_b = commit_entries(&s, &[("/m", with_uid(same, 1001))], vec![base]);
        let theirs_b = commit_entries(&s, &[("/m", with_attrs(same, Some(attrs_a)))], vec![base]);
        let conflicts = expect_conflicts(three_way_merge(&s, &base, &ours_b, &theirs_b).unwrap());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, b"/m".to_vec());
        assert_eq!(conflicts[0].kind, MergeConflictKind::BothModified);
        assert_eq!(conflicts[0].base, Some(same));
        assert_eq!(conflicts[0].ours, Some(with_uid(same, 1001)));
        assert_eq!(conflicts[0].theirs, Some(with_attrs(same, Some(attrs_a))));

        // (c) identical metadata change on both sides → clean.
        let both = with_uid(with_gid(same, 1002), 1001);
        let ours_c = commit_entries(&s, &[("/m", both)], vec![base]);
        let theirs_c = commit_entries(&s, &[("/m", both)], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours_c, &theirs_c).unwrap());
        assert_eq!(wt.lookup(b"/m").unwrap(), both);
    }

    #[test]
    fn device_numbers_are_compared_and_merged() {
        let (_dir, s) = tmp_store();
        let attrs = |major, minor| {
            write_attrs_block(
                &s,
                &AttrsBlock {
                    xattrs: Vec::new(),
                    device: Some((major, minor)),
                    inode_id: None,
                },
            )
            .unwrap()
        };
        let entry = |attrs| Entry {
            kind: EntryKind::Device,
            hash: ZERO_HASH,
            mode: 0o60644,
            uid: 0,
            gid: 0,
            attrs: Some(attrs),
        };

        let base = commit_entries(&s, &[("/dev", entry(attrs(1, 0)))], vec![]);
        let ours = commit_entries(&s, &[("/dev", entry(attrs(2, 0)))], vec![base]);
        let theirs = commit_entries(&s, &[("/dev", entry(attrs(1, 0)))], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert_eq!(wt.lookup(b"/dev").unwrap().attrs, Some(attrs(2, 0)));

        let theirs_conflict = commit_entries(&s, &[("/dev", entry(attrs(3, 0)))], vec![base]);
        let conflicts =
            expect_conflicts(three_way_merge(&s, &base, &ours, &theirs_conflict).unwrap());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, MergeConflictKind::BothModified);
    }

    #[test]
    fn rename_rename_without_detection_keeps_both_destinations() {
        let (_dir, s) = tmp_store();
        let moved = f(b"moved");

        // Divergent rename/rename (no rename detection: each rename is
        // delete+add, so both destinations survive).
        let base = commit_entries(&s, &[("/old", moved)], vec![]);
        let ours = commit_entries(&s, &[("/na", moved)], vec![base]);
        let theirs = commit_entries(&s, &[("/nb", moved)], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours, &theirs).unwrap());
        assert!(wt.lookup(b"/old").is_none());
        assert_eq!(wt.lookup(b"/na").unwrap(), moved);
        assert_eq!(wt.lookup(b"/nb").unwrap(), moved);

        // Convergent rename/rename to the same target and content → clean.
        let ours_c = commit_entries(&s, &[("/n", moved)], vec![base]);
        let theirs_c = commit_entries(&s, &[("/n", moved)], vec![base]);
        let wt = expect_merged(three_way_merge(&s, &base, &ours_c, &theirs_c).unwrap());
        assert!(wt.lookup(b"/old").is_none());
        assert_eq!(wt.lookup(b"/n").unwrap(), moved);
    }
}
