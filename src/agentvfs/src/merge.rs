//! P132: pure merge core — merge-base discovery and three-way tree merge
//! over the CAS. Strictly read-only over the [`ObjectStore`]: no refs, no
//! CAS writes, no merge-plan persistence (that is `merge_state` and the ctl
//! layer). The outcome is a fresh in-memory [`WorkingTree`] ready for
//! `serialize_working_tree_v2`, or the conflict list.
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
//! `theirs == base` → take ours; otherwise conflict, classified per
//! [`MergeConflictKind`].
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
/// resolved via [`ObjectStore::tree_root_for_ref`]. Pure: reads the store,
/// returns either the merged in-memory [`WorkingTree`] or the conflicts
/// sorted by raw path bytes.
pub fn three_way_merge(
    store: &ObjectStore,
    base: &Hash,
    ours: &Hash,
    theirs: &Hash,
) -> Result<MergeTreeOutcome> {
    let base_root = store.tree_root_for_ref(base)?;
    let ours_root = store.tree_root_for_ref(ours)?;
    let theirs_root = store.tree_root_for_ref(theirs)?;
    let base_map = flatten_tree(store, &base_root)?;
    let ours_map = flatten_tree(store, &ours_root)?;
    let theirs_map = flatten_tree(store, &theirs_root)?;

    let mut paths: BTreeSet<Vec<u8>> = BTreeSet::new();
    for key in base_map
        .keys()
        .chain(ours_map.keys())
        .chain(theirs_map.keys())
    {
        paths.insert(key.clone());
    }
    let mut decided: BTreeMap<Vec<u8>, Decision> = BTreeMap::new();
    for path in &paths {
        let decision = decide(
            store,
            path,
            view(&base_map, path),
            view(&ours_map, path),
            view(&theirs_map, path),
        )?;
        decided.insert(path.clone(), decision);
    }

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
                base: view(&base_map, path),
                ours: view(&ours_map, path),
                theirs: view(&theirs_map, path),
                resolution: None,
            });
        }
    }

    if !conflicts.is_empty() {
        conflicts.sort_by(|a, b| a.path.cmp(&b.path));
        return Ok(MergeTreeOutcome::Conflicts(conflicts));
    }

    let merged = WorkingTree::new();
    for (path, decision) in decided {
        if let Decision::Take(entry) = decision {
            merged.upsert(&path, entry);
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
fn entries_equal(store: &ObjectStore, a: &Entry, b: &Entry) -> Result<bool> {
    if a.kind != b.kind {
        return Ok(false);
    }
    if a.mode != b.mode || a.uid != b.uid || a.gid != b.gid {
        return Ok(false);
    }
    if a.kind != EntryKind::Tree && a.hash != b.hash {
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

fn sides_equal(store: &ObjectStore, a: Option<&Entry>, b: Option<&Entry>) -> Result<bool> {
    match (a, b) {
        (None, None) => Ok(true),
        (Some(a), Some(b)) => entries_equal(store, a, b),
        _ => Ok(false),
    }
}

/// Standard three-way decision per path, then conflict classification.
fn decide(
    store: &ObjectStore,
    path: &[u8],
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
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
