use std::sync::Arc;

use agentvfs::commit::Commit;
use agentvfs::repository::{CommitProvenance, Repository};
use agentvfs::workspace::{Deployment, Workspace};
use agentvfs::ObjectStore;

fn repo(path: &std::path::Path) -> Arc<Repository> {
    let store = ObjectStore::new_pack(path);
    store.init_layout().unwrap();
    Arc::new(Repository::new(store))
}

fn workspace(repo: &Arc<Repository>, branch: &str) -> Workspace {
    repo.workspace_create(branch, None, Deployment::Host)
        .unwrap()
}

fn checkpoint(workspace: &Workspace) {
    let pending: Vec<_> = workspace.store().drain_pending().into_iter().collect();
    workspace.store().fsync_pending(&pending).unwrap();
}

#[test]
fn reset_retains_abandoned_heads_until_explicit_forget() {
    let tmp = tempfile::tempdir().unwrap();
    let store_path = tmp.path().join("store");
    let repository = repo(&store_path);
    let ws = workspace(&repository, "workspaces/reset/main");
    ws.write_blob(b"/value", b"a").unwrap();
    let a = ws.commit(&CommitProvenance::default()).unwrap();
    ws.write_blob(b"/value", b"b").unwrap();
    let b = ws.commit(&CommitProvenance::default()).unwrap();
    ws.write_blob(b"/value", b"c").unwrap();
    let c = ws.commit(&CommitProvenance::default()).unwrap();
    let root_a = ws.store().read_commit(&a.commit).unwrap().tree;

    assert_eq!(ws.reset_to_tree(root_a).unwrap(), a.commit);
    assert_eq!(ws.read(b"/value").unwrap(), b"a");
    checkpoint(&ws);
    ws.gc().unwrap();
    assert!(ws.store().read_commit(&b.commit).is_ok());
    assert!(ws.store().read_commit(&c.commit).is_ok());
    assert_eq!(
        ws.store()
            .read_ref(&agentvfs::retention::retention_ref(
                "workspaces/reset/main",
                &c.commit
            ))
            .unwrap(),
        Some(c.commit)
    );

    drop(ws);
    drop(repository);
    let reopened_repo = repo(&store_path);
    let attached = reopened_repo
        .workspace_attach("workspaces/reset/main", Deployment::Host)
        .unwrap();
    assert!(attached.store().read_commit(&b.commit).is_ok());
    assert!(attached.store().read_commit(&c.commit).is_ok());
    assert_eq!(
        agentvfs::retention::forget_branch_history(attached.store(), "workspaces/reset/main")
            .unwrap(),
        1
    );
    checkpoint(&attached);
    attached.gc().unwrap();
    assert!(attached.store().read_commit(&b.commit).is_err());
    assert!(attached.store().read_commit(&c.commit).is_err());
    assert!(attached.store().read_commit(&a.commit).is_ok());
}

#[test]
fn revert_creates_forward_history_and_same_tree_noop() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(&repo(&tmp.path().join("store")), "workspaces/revert/main");
    ws.write_blob(b"/value", b"a").unwrap();
    let a = ws.commit(&CommitProvenance::default()).unwrap();
    ws.write_blob(b"/value", b"b").unwrap();
    let b = ws.commit(&CommitProvenance::default()).unwrap();

    let provenance = CommitProvenance::turn_tool("agent", "task", 11, "revert-a");
    let reverted = ws.revert(&a.commit, &provenance).unwrap();
    let commit = ws.store().read_commit(&reverted.commit).unwrap();
    assert_eq!(commit.tree, a.root);
    assert_eq!(commit.parents, vec![b.commit]);
    assert_ne!(reverted.commit, a.commit);
    assert!(commit.label.starts_with("revert "));
    assert!(commit.label.ends_with("turn=11 tool_call=revert-a"));
    assert_eq!(ws.read(b"/value").unwrap(), b"a");

    let noop = ws.revert(&a.commit, &CommitProvenance::default()).unwrap();
    assert_eq!(noop.commit, reverted.commit);
    assert_eq!(ws.head().unwrap(), Some(reverted.commit));
    ws.write_blob(b"/value", b"before legacy revert").unwrap();
    let before_legacy = ws.commit(&CommitProvenance::default()).unwrap();
    let legacy = ws.revert(&a.root, &CommitProvenance::default()).unwrap();
    assert_eq!(legacy.root, a.root);
    assert_eq!(
        ws.store().read_commit(&legacy.commit).unwrap().parents,
        vec![before_legacy.commit]
    );
    checkpoint(&ws);
    ws.gc().unwrap();
    assert!(ws.store().read_commit(&a.commit).is_ok());
    assert!(ws.store().read_commit(&b.commit).is_ok());
    assert!(ws.store().read_commit(&reverted.commit).is_ok());
    assert!(ws.store().read_commit(&before_legacy.commit).is_ok());
    assert!(ws.store().read_commit(&legacy.commit).is_ok());

    let empty = workspace(&repo(&tmp.path().join("empty")), "workspaces/empty/main");
    empty
        .repository()
        .fetch_ref(
            ws.store(),
            "workspaces/revert/main",
            "remotes/base/main",
            None,
        )
        .unwrap();
    let root = empty
        .revert(&reverted.commit, &CommitProvenance::default())
        .unwrap();
    let root_commit = empty.store().read_commit(&root.commit).unwrap();
    assert!(root_commit.parents.is_empty());
    assert_eq!(root_commit.tree, a.root);
}

#[test]
fn branch_delete_retains_history_until_forget() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(&repo(&tmp.path().join("store")), "workspaces/delete/main");
    ws.write_blob(b"/value", b"deleted").unwrap();
    let deleted = ws.commit(&CommitProvenance::default()).unwrap();
    assert!(ws.branch_delete().unwrap());
    assert_eq!(ws.head().unwrap(), None);
    checkpoint(&ws);
    ws.gc().unwrap();
    assert!(ws.store().read_commit(&deleted.commit).is_ok());

    assert_eq!(
        agentvfs::retention::forget_branch_history(ws.store(), "workspaces/delete/main").unwrap(),
        1
    );
    ws.gc().unwrap();
    assert!(ws.store().read_commit(&deleted.commit).is_err());
}

#[test]
fn reset_preserves_merge_commit_and_both_parents() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let ws = workspace(&repo, "workspaces/merge/main");
    ws.write_blob(b"/value", b"a").unwrap();
    let a = ws.commit(&CommitProvenance::default()).unwrap();
    ws.write_blob(b"/value", b"b").unwrap();
    let b = ws.commit(&CommitProvenance::default()).unwrap();
    let merged = ws
        .store()
        .write_commit(&Commit::new(b.root, vec![a.commit, b.commit], 99))
        .unwrap();
    repo.reset_to_target("workspaces/merge/main", b.root, Some(merged))
        .unwrap();

    let root_a = ws.store().read_commit(&a.commit).unwrap().tree;
    assert_eq!(ws.reset_to_tree(root_a).unwrap(), a.commit);
    checkpoint(&ws);
    ws.gc().unwrap();
    let retained = ws.store().read_commit(&merged).unwrap();
    assert_eq!(retained.parents, vec![a.commit, b.commit]);
    assert!(ws.store().read_commit(&b.commit).is_ok());
}

#[test]
fn repository_prune_redundant_history_removes_only_provably_reachable_roots() {
    let tmp = tempfile::tempdir().unwrap();
    let repository = repo(&tmp.path().join("store"));
    let ws = workspace(&repository, "workspaces/prune/main");
    ws.write_blob(b"/value", b"a").unwrap();
    let a = ws.commit(&CommitProvenance::default()).unwrap();
    ws.write_blob(b"/value", b"b").unwrap();
    let b = ws.commit(&CommitProvenance::default()).unwrap();
    ws.write_blob(b"/value", b"c").unwrap();
    let c = ws.commit(&CommitProvenance::default()).unwrap();

    // reset to the root retains c; resetting onward to the first commit
    // retains a. The two retention roots sit at opposite ends of
    // reachability from the new head.
    assert_eq!(ws.reset_to_tree(a.root).unwrap(), a.commit);
    assert_eq!(ws.reset_to_tree(b.root).unwrap(), b.commit);
    checkpoint(&ws);

    // a is b's parent (provably redundant); c is unreachable from b and the
    // prune must keep it.
    assert_eq!(
        repository
            .prune_redundant_history("workspaces/prune/main")
            .unwrap(),
        1
    );
    assert_eq!(
        ws.store()
            .read_ref(&agentvfs::retention::retention_ref(
                "workspaces/prune/main",
                &a.commit
            ))
            .unwrap(),
        None
    );
    assert_eq!(
        ws.store()
            .read_ref(&agentvfs::retention::retention_ref(
                "workspaces/prune/main",
                &c.commit
            ))
            .unwrap(),
        Some(c.commit)
    );

    // GC honors the split: the pruned head survives through the parent
    // chain, the retained one through its ref, and b through being c's
    // parent.
    ws.gc().unwrap();
    assert!(ws.store().read_commit(&a.commit).is_ok());
    assert!(ws.store().read_commit(&b.commit).is_ok());
    assert!(ws.store().read_commit(&c.commit).is_ok());

    // Forgetting the retained root finally lets GC reclaim b and c.
    assert_eq!(
        agentvfs::retention::forget_branch_history(ws.store(), "workspaces/prune/main").unwrap(),
        1
    );
    checkpoint(&ws);
    ws.gc().unwrap();
    assert!(ws.store().read_commit(&c.commit).is_err());
    assert!(ws.store().read_commit(&b.commit).is_ok());
    assert!(ws.store().read_commit(&a.commit).is_ok());
}

#[test]
fn prune_on_an_unborn_branch_keeps_every_retention_root() {
    let tmp = tempfile::tempdir().unwrap();
    let repository = repo(&tmp.path().join("store"));
    let ws = workspace(&repository, "workspaces/unborn/main");
    ws.write_blob(b"/value", b"deleted").unwrap();
    let deleted = ws.commit(&CommitProvenance::default()).unwrap();
    assert!(ws.branch_delete().unwrap());
    checkpoint(&ws);

    assert_eq!(
        repository
            .prune_redundant_history("workspaces/unborn/main")
            .unwrap(),
        0
    );
    ws.gc().unwrap();
    assert!(ws.store().read_commit(&deleted.commit).is_ok());
    assert_eq!(
        agentvfs::retention::forget_branch_history(ws.store(), "workspaces/unborn/main").unwrap(),
        1
    );
    checkpoint(&ws);
    ws.gc().unwrap();
    assert!(ws.store().read_commit(&deleted.commit).is_err());
}
