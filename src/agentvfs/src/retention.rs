//! Retention refs: an equivalent of reflog roots for moved/deleted refs.
//! Retention is created before the corresponding ref mutation, so every crash
//! either loses no history or leaves an extra, harmless retention root.

use crate::error::{CasError, Result};
use crate::hash::{hash_to_hex, Hash};
use crate::object_store::ObjectStore;

pub const HISTORY_PREFIX: &str = "history/";

pub fn is_history_ref(name: &str) -> bool {
    name.starts_with(HISTORY_PREFIX)
}

fn branch_prefix(branch: &str) -> String {
    let branch = blake3::hash(branch.as_bytes());
    format!("{HISTORY_PREFIX}{}/", &branch.to_hex().as_str()[..32])
}

pub fn retention_ref(branch: &str, head: &Hash) -> String {
    format!("{}{}", branch_prefix(branch), hash_to_hex(head))
}

pub fn list_history_refs(store: &ObjectStore, branch: &str) -> Result<Vec<(String, Hash)>> {
    let prefix = branch_prefix(branch);
    let mut refs: Vec<_> = store
        .list_refs()?
        .into_iter()
        .filter(|(name, _)| name.starts_with(&prefix))
        .collect();
    refs.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(refs)
}

pub fn forget_branch_history(store: &ObjectStore, branch: &str) -> Result<usize> {
    let refs = list_history_refs(store, branch)?;
    let mut removed = 0;
    for (name, _) in refs {
        if store.delete_ref(&name)? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Preserve `expected_old` with an idempotent retention ref. The target may be
/// a commit or a legacy tree root. The caller runs this before its own
/// CAS/delete; no history object is written on a no-op.
pub fn retain_ref_history(
    store: &ObjectStore,
    branch: &str,
    expected_old: Option<Hash>,
) -> Result<()> {
    let Some(head) = expected_old else {
        return Ok(());
    };
    let name = retention_ref(branch, &head);
    match store.read_ref(&name)? {
        Some(current) if current == head => return Ok(()),
        Some(current) => {
            return Err(CasError::Corrupt(format!(
                "retention ref '{name}' points to {current}, expected {head}"
            )));
        }
        None => {}
    }
    if store.compare_and_swap_ref(&name, None, &head)? {
        return Ok(());
    }
    if store.read_ref(&name)? == Some(head) {
        return Ok(());
    }
    Err(CasError::InvalidInput(format!(
        "retention ref '{name}' changed during creation"
    )))
}

/// Explicitly forget one retained head. No retention root is removed implicitly.
pub fn forget_ref_history(store: &ObjectStore, branch: &str, head: &Hash) -> Result<bool> {
    store.delete_ref(&retention_ref(branch, head))
}

/// Delete every retention ref of `branch` whose target is PROVABLY contained
/// in the branch's current head closure, so GC may reclaim nothing that any
/// ref could still reach:
///
/// * a retention ref naming a commit is prunable iff that commit is the head
///   or reachable from it through commit parents (merge parents included);
/// * a retention ref naming a legacy tree is prunable only on explicit
///   equivalence evidence: its hash equals the head's tree hash (identical
///   content identity, hence an identical closure);
/// * an unborn branch keeps everything — nothing is provable. A commit
///   target under a legacy-tree head has no provable ancestry and stays.
///
/// Order is never guessed from timestamps or hash bytes; only the structural
/// rules above decide. Targets are never dereferenced, so dangling retention
/// refs are kept silently instead of failing the whole job. The reachability
/// walk completes before the first deletion, deletions are per-ref atomic,
/// and a crash mid-prune leaves the remaining refs as harmless extra history
/// a re-run finishes. Returns the number of refs removed.
pub fn prune_redundant_history(store: &ObjectStore, branch: &str) -> Result<usize> {
    let Some(head) = store.read_ref(branch)? else {
        return Ok(0);
    };
    let head_tree = store.tree_root_for_ref(&head)?;
    let mut redundant: std::collections::BTreeSet<Hash> = std::collections::BTreeSet::new();
    if store.object_tag(&head)?.as_slice() == crate::commit::COMMIT_TAG {
        let mut stack = vec![head];
        while let Some(hash) = stack.pop() {
            if !redundant.insert(hash) {
                continue;
            }
            let commit = store.read_commit(&hash)?;
            stack.extend(commit.parents);
        }
    }
    let mut pruned = 0;
    for (name, target) in list_history_refs(store, branch)? {
        if (redundant.contains(&target) || target == head_tree) && store.delete_ref(&name)? {
            pruned += 1;
        }
    }
    Ok(pruned)
}

#[cfg(test)]
mod prune_tests {
    use super::*;
    use crate::commit::Commit;
    use crate::hash::ZERO_HASH;

    fn store() -> (tempfile::TempDir, ObjectStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ObjectStore::new_pack(&dir.path().join("store"));
        store.init_layout().unwrap();
        (dir, store)
    }

    fn chain(store: &ObjectStore, names: &[&[u8]]) -> Vec<Hash> {
        let mut commits = Vec::new();
        for (i, content) in names.iter().enumerate() {
            let blob = store.write_blob(content).unwrap();
            let mut wt = crate::working_tree::WorkingTree::new();
            wt.upsert(
                b"/f",
                crate::working_tree::Entry {
                    kind: crate::working_tree::EntryKind::Blob,
                    hash: blob,
                    mode: 0o100644,
                    uid: 0,
                    gid: 0,
                    attrs: None,
                },
            );
            let root =
                crate::tree_serialize::serialize_working_tree_v2(&wt, store, &mut Vec::new(), None)
                    .unwrap();
            let parents = commits.last().map(|last| vec![*last]).unwrap_or_default();
            commits.push(
                store
                    .write_commit(&Commit::new(root, parents, i as u64))
                    .unwrap(),
            );
        }
        commits
    }

    fn retain(store: &ObjectStore, branch: &str, head: &Hash) {
        store.write_ref(&retention_ref(branch, head), head).unwrap();
    }

    fn retained(store: &ObjectStore, branch: &str, head: &Hash) -> bool {
        store
            .read_ref(&retention_ref(branch, head))
            .unwrap()
            .is_some()
    }

    #[test]
    fn prunes_only_commits_reachable_from_head_via_parents() {
        let (_dir, store) = store();
        let branch = "workspaces/prune/main";
        let commits = chain(&store, &[b"a", b"b", b"c"]);
        store.write_ref(branch, &commits[2]).unwrap();
        for commit in &commits {
            retain(&store, branch, commit);
        }
        // Every retained head equals the live head or its ancestors.
        assert_eq!(prune_redundant_history(&store, branch).unwrap(), 3);
        for commit in &commits {
            assert!(!retained(&store, branch, commit));
        }

        // Move the head back to the root, re-retain the descendants: only a
        // commit reachable from the head via parents is prunable, so the
        // abandoned descendants stay retained.
        store.write_ref(branch, &commits[0]).unwrap();
        for commit in &commits[1..] {
            retain(&store, branch, commit);
        }
        assert_eq!(prune_redundant_history(&store, branch).unwrap(), 0);
        assert!(retained(&store, branch, &commits[1]));
        assert!(retained(&store, branch, &commits[2]));
    }

    #[test]
    fn merge_parents_count_as_reachable() {
        let (_dir, store) = store();
        let branch = "workspaces/merge-prune/main";
        let commits = chain(&store, &[b"a", b"b", b"c"]);
        let merged = store
            .write_commit(&Commit::new(commits[2], vec![commits[1], commits[2]], 99))
            .unwrap();
        store.write_ref(branch, &merged).unwrap();
        retain(&store, branch, &commits[1]);
        retain(&store, branch, &commits[2]);
        assert_eq!(prune_redundant_history(&store, branch).unwrap(), 2);
        assert!(!retained(&store, branch, &commits[1]));
        assert!(!retained(&store, branch, &commits[2]));
    }

    #[test]
    fn unborn_branch_keeps_everything() {
        let (_dir, store) = store();
        let branch = "workspaces/gone/main";
        let commits = chain(&store, &[b"a"]);
        retain(&store, branch, &commits[0]);
        assert_eq!(prune_redundant_history(&store, branch).unwrap(), 0);
        assert!(retained(&store, branch, &commits[0]));
    }

    #[test]
    fn legacy_tree_pruned_only_on_explicit_tree_equality() {
        let (_dir, store) = store();
        let branch = "workspaces/legacy/main";
        let commits = chain(&store, &[b"a", b"b"]);
        let head_tree = store.read_commit(&commits[1]).unwrap().tree;
        // A legacy head naming a tree directly: a retained tree equal to the
        // head's tree is provably redundant, a different tree is not.
        store.write_ref(branch, &head_tree).unwrap();
        retain(&store, branch, &head_tree);
        retain(&store, branch, &ZERO_HASH);
        assert_eq!(prune_redundant_history(&store, branch).unwrap(), 1);
        assert!(!retained(&store, branch, &head_tree));
        assert!(retained(&store, branch, &ZERO_HASH));

        // A commit head proves nothing about a tree other than its own: the
        // root commit's tree is retained and kept.
        store.write_ref(branch, &commits[1]).unwrap();
        let other_tree = store.read_commit(&commits[0]).unwrap().tree;
        retain(&store, branch, &other_tree);
        assert_eq!(prune_redundant_history(&store, branch).unwrap(), 0);
        assert!(retained(&store, branch, &other_tree));

        // But the same equivalence rule holds under a commit head: a retained
        // tree equal to the head's own tree is provably redundant.
        retain(&store, branch, &head_tree);
        assert_eq!(prune_redundant_history(&store, branch).unwrap(), 1);
        assert!(!retained(&store, branch, &head_tree));
        assert!(retained(&store, branch, &other_tree));
    }

    #[test]
    fn partial_delete_is_completed_by_a_rerun() {
        let (_dir, store) = store();
        let branch = "workspaces/partial/main";
        let commits = chain(&store, &[b"a", b"b"]);
        store.write_ref(branch, &commits[1]).unwrap();
        for commit in &commits {
            retain(&store, branch, commit);
        }
        // A crash after deleting one ref leaves the other; the re-run sees a
        // consistent, smaller job and finishes it.
        assert!(store
            .delete_ref(&retention_ref(branch, &commits[0]))
            .unwrap());
        assert_eq!(prune_redundant_history(&store, branch).unwrap(), 1);
        assert!(!retained(&store, branch, &commits[1]));
        assert_eq!(prune_redundant_history(&store, branch).unwrap(), 0);
    }

    #[test]
    fn other_branches_history_refs_are_untouched() {
        let (_dir, store) = store();
        let commits = chain(&store, &[b"a", b"b"]);
        store.write_ref("workspaces/one/main", &commits[1]).unwrap();
        store.write_ref("workspaces/two/main", &commits[1]).unwrap();
        retain(&store, "workspaces/one/main", &commits[0]);
        retain(&store, "workspaces/two/main", &commits[0]);
        assert_eq!(
            prune_redundant_history(&store, "workspaces/one/main").unwrap(),
            1
        );
        assert!(!retained(&store, "workspaces/one/main", &commits[0]));
        assert!(retained(&store, "workspaces/two/main", &commits[0]));
    }
}
