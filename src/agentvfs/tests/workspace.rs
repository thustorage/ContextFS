use std::sync::Arc;

use agentvfs::attrs::{read_attrs_block, write_attrs_block, AttrsBlock};
use agentvfs::repository::{CommitProvenance, Repository};
use agentvfs::tree_delta::DeltaOp;
use agentvfs::workspace::{Deployment, Workspace};
use agentvfs::{Hash, ObjectStore};

fn repo(path: &std::path::Path) -> Arc<Repository> {
    let store = ObjectStore::new_pack(path);
    store.init_layout().unwrap();
    Arc::new(Repository::new(store))
}

fn op_paths(ops: &[DeltaOp]) -> Vec<String> {
    let mut paths: Vec<String> = ops
        .iter()
        .map(|op| match op {
            DeltaOp::Mkdir { path, .. }
            | DeltaOp::File { path, .. }
            | DeltaOp::Symlink { path, .. }
            | DeltaOp::Delete { path } => path.clone(),
        })
        .collect();
    paths.sort();
    paths
}

fn checkpoint(workspace: &Workspace) {
    let pending: Vec<_> = workspace.store().drain_pending().into_iter().collect();
    workspace.store().fsync_pending(&pending).unwrap();
}

fn fork(parent: &Workspace, path: &std::path::Path, branch: &str) -> Workspace {
    let repo = repo(path);
    repo.fetch_ref(parent.store(), parent.branch(), "remotes/base/main", None)
        .unwrap();
    let base = parent.head().unwrap().unwrap();
    let child = repo
        .workspace_create(branch, Some(base), Deployment::Host)
        .unwrap();
    repo.store().delete_ref("remotes/base/main").unwrap();
    child
}

#[test]
fn workspace_identity_provenance_and_inspection() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let ws = repo
        .workspace_create("workspaces/alice/main", None, Deployment::Host)
        .unwrap();
    assert_eq!(ws.branch(), "workspaces/alice/main");
    assert_eq!(ws.deployment(), Deployment::Host);
    assert_eq!(ws.head().unwrap(), None);
    assert!(ws.log(10).unwrap().is_empty());

    ws.write_blob(b"/shared.txt", b"base").unwrap();
    let pending = ws.store().pending_snapshot().len();
    let status = ws.status().unwrap();
    assert_eq!(status.status.head, None);
    assert_eq!(op_paths(&status.status.dirty), vec!["/shared.txt"]);
    assert_eq!(ws.store().pending_snapshot().len(), pending);
    let provenance = CommitProvenance::turn_tool("alice", "task-1", 7, "call-42");
    let base = ws.commit(&provenance).unwrap();
    let commit = ws.store().read_commit(&base.commit).unwrap();
    assert_eq!(commit.agent_id, "alice");
    assert_eq!(commit.task_id, "task-1");
    assert_eq!(commit.session_id, 7);
    assert_eq!(commit.label, "turn=7 tool_call=call-42");
    assert!(ws.status().unwrap().status.dirty.is_empty());

    let shown = ws.show(&base.commit).unwrap();
    assert_eq!(
        shown.summary,
        agentvfs::inspection::CommitSummary {
            id: base.commit,
            commit
        }
    );
    assert!(shown.entries.contains_key(b"/shared.txt".as_slice()));
    assert_eq!(op_paths(&shown.diff), vec!["/shared.txt"]);
    assert!(ws
        .committed_diff(&base.commit, &base.commit)
        .unwrap()
        .is_empty());
    assert_eq!(ws.log(10).unwrap(), vec![shown.summary]);

    ws.remove(b"/shared.txt");
    assert_eq!(op_paths(&ws.live_diff().unwrap()), vec!["/shared.txt"]);
    let removed = ws.commit(&CommitProvenance::default()).unwrap();
    assert!(
        matches!(ws.show(&removed.commit).unwrap().diff.as_slice(), [DeltaOp::Delete { path }] if path == "/shared.txt")
    );
    ws.write_blob(b"/shared.txt", b"recreated").unwrap();
    ws.commit(&CommitProvenance::default()).unwrap();
    ws.write_blob(b"/discard.txt", b"discard").unwrap();
    let attached = repo
        .workspace_attach("workspaces/alice/main", Deployment::Host)
        .unwrap();
    assert_eq!(attached.read(b"/shared.txt").unwrap(), b"recreated");
    assert!(attached.read(b"/discard.txt").is_err());
    assert!(repo
        .workspace_create("workspaces/alice/main", None, Deployment::Host)
        .is_err());

    let other = repo
        .workspace_create("workspaces/bob/main", None, Deployment::Host)
        .unwrap();
    other.write_blob(b"/bob.txt", b"bob").unwrap();
    other.commit(&CommitProvenance::default()).unwrap();
    assert_ne!(other.head().unwrap(), attached.head().unwrap());
    assert!(attached.read(b"/bob.txt").is_err());
    assert_eq!(other.read(b"/bob.txt").unwrap(), b"bob");

    assert!(ws.log(0).unwrap().is_empty());
    let root = ws.store().read_commit(&removed.commit).unwrap().tree;
    ws.store().write_ref("legacy", &root).unwrap();
    let legacy = repo.workspace_attach("legacy", Deployment::Host).unwrap();
    let pending = ws.store().pending_snapshot().len();
    let legacy_log = legacy.log(10).unwrap();
    assert_eq!(legacy_log[0].id, removed.commit);
    assert_eq!(ws.store().pending_snapshot().len(), pending);
    let legacy_show = legacy.show(&root).unwrap();
    assert_eq!(legacy_show.summary.commit.tree, root);
    legacy.write_blob(b"/legacy.txt", b"legacy").unwrap();
    let migrated = legacy.commit(&CommitProvenance::default()).unwrap();
    assert!(legacy.store().read_commit(&migrated.commit).is_ok());
}

#[test]
fn workspace_merge_log_show_and_gc() {
    let tmp = tempfile::tempdir().unwrap();
    let parent_repo = repo(&tmp.path().join("parent"));
    let parent = parent_repo
        .workspace_create("workspaces/parent/main", None, Deployment::Host)
        .unwrap();
    parent.write_blob(b"/shared.txt", b"base").unwrap();
    let base = parent.commit(&CommitProvenance::default()).unwrap();
    let child1 = fork(
        &parent,
        &tmp.path().join("child1"),
        "workspaces/child1/main",
    );
    let child2 = fork(
        &parent,
        &tmp.path().join("child2"),
        "workspaces/child2/main",
    );

    child1.write_blob(b"/shared.txt", b"child-one").unwrap();
    child1.write_blob(b"/child1.txt", b"one").unwrap();
    child1.commit(&CommitProvenance::default()).unwrap();
    let child1_head = child1.head().unwrap().unwrap();
    child2.write_blob(b"/child2.txt", b"two").unwrap();
    child2.commit(&CommitProvenance::default()).unwrap();
    let child2_head = child2.head().unwrap().unwrap();
    parent.write_blob(b"/shared.txt", b"parent").unwrap();
    parent.write_blob(b"/parent-later.txt", b"later").unwrap();
    parent.commit(&CommitProvenance::default()).unwrap();
    let parent_head = parent.head().unwrap().unwrap();

    parent_repo
        .fetch_ref(child1.store(), child1.branch(), "remotes/child1/main", None)
        .unwrap();
    let plan = parent.merge_plan("remotes/child1/main").unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    assert!(parent.merge_abort(&plan.id).unwrap());
    assert_eq!(parent.head().unwrap(), Some(parent_head));
    let plan = parent.merge_plan("remotes/child1/main").unwrap();
    let ready = parent
        .merge_resolve(
            &plan.id,
            b"/shared.txt",
            agentvfs::merge_state::MergeResolution::Theirs,
        )
        .unwrap();
    let merged1 = parent
        .merge_commit(
            &ready.id,
            &CommitProvenance::turn_tool("parent", "integration", 8, "merge-1"),
        )
        .unwrap();
    assert_eq!(
        parent.store().read_commit(&merged1.commit).unwrap().parents,
        vec![parent_head, child1_head]
    );
    parent_repo
        .fetch_ref(child2.store(), child2.branch(), "remotes/child2/main", None)
        .unwrap();
    let plan = parent.merge_plan("remotes/child2/main").unwrap();
    assert!(plan.conflicts.is_empty());
    let merged2 = parent
        .merge_commit(
            &plan.id,
            &CommitProvenance::turn_tool("parent", "integration", 9, "merge-2"),
        )
        .unwrap();
    assert_eq!(
        parent.store().read_commit(&merged2.commit).unwrap().parents,
        vec![merged1.commit, child2_head]
    );
    assert_eq!(parent.read(b"/shared.txt").unwrap(), b"child-one");
    assert_eq!(parent.read(b"/child1.txt").unwrap(), b"one");
    assert_eq!(parent.read(b"/child2.txt").unwrap(), b"two");
    assert_eq!(parent.read(b"/parent-later.txt").unwrap(), b"later");

    let log1 = parent.log(20).unwrap();
    let log2 = parent.log(20).unwrap();
    assert_eq!(log1, log2);
    let mut ids: Vec<Hash> = log1.iter().map(|entry| entry.id).collect();
    let unique = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), unique);
    assert!(log1.iter().any(|entry| entry.id == merged1.commit));
    assert!(log1.iter().any(|entry| entry.id == merged2.commit));
    assert!(log1.windows(2).all(|pair| {
        pair[0].commit.timestamp_ns > pair[1].commit.timestamp_ns
            || (pair[0].commit.timestamp_ns == pair[1].commit.timestamp_ns
                && pair[0].id < pair[1].id)
    }));
    let shown = parent.show(&merged2.commit).unwrap();
    assert_eq!(
        shown.summary.commit.parents,
        vec![merged1.commit, child2_head]
    );
    assert!(shown.summary.commit.label.starts_with("merge "));
    assert!(shown
        .summary
        .commit
        .label
        .ends_with("turn=9 tool_call=merge-2"));
    assert_eq!(shown.summary.commit.session_id, 9);
    assert!(op_paths(&shown.diff).contains(&"/child2.txt".to_string()));
    assert_eq!(
        parent
            .committed_diff(&base.commit, &merged2.commit)
            .unwrap()
            .len(),
        4
    );

    drop(child1);
    drop(child2);
    parent.store().delete_ref("remotes/child1/main").unwrap();
    parent.store().delete_ref("remotes/child2/main").unwrap();
    checkpoint(&parent);
    parent.gc().unwrap();
    assert!(parent.store().read_commit(&child1_head).is_ok());
    assert!(parent.store().read_commit(&child2_head).is_ok());
    assert_eq!(parent.log(20).unwrap(), log1);
    assert_eq!(parent.read(b"/child2.txt").unwrap(), b"two");
}

#[test]
fn workspace_refresh_recovers_stale_view_and_discards_delta() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(&tmp.path().join("store"));
    let first = repo
        .workspace_create("workspaces/shared/main", None, Deployment::Host)
        .unwrap();
    first.write_blob(b"/shared.txt", b"base").unwrap();
    first.commit(&CommitProvenance::default()).unwrap();
    let second = repo
        .workspace_attach("workspaces/shared/main", Deployment::Host)
        .unwrap();

    first.write_blob(b"/shared.txt", b"first").unwrap();
    let first_head = first.commit(&CommitProvenance::default()).unwrap();
    second.write_blob(b"/shared.txt", b"second").unwrap();
    let err = second.commit(&CommitProvenance::default()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(second.head().unwrap(), Some(first_head.commit));

    second.refresh().unwrap();
    assert_eq!(second.read(b"/shared.txt").unwrap(), b"first");
    second.write_blob(b"/after-refresh.txt", b"after").unwrap();
    second.commit(&CommitProvenance::default()).unwrap();
    assert_eq!(second.read(b"/shared.txt").unwrap(), b"first");
    assert_eq!(second.read(b"/after-refresh.txt").unwrap(), b"after");
}

#[test]
fn workspace_gc_rejects_uncommitted_objects_without_losing_them() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = repo(&tmp.path().join("store"))
        .workspace_create("workspaces/gc/main", None, Deployment::Host)
        .unwrap();
    ws.write_blob(b"/uncommitted.txt", b"still needed").unwrap();
    assert!(ws.gc().is_err());
    assert_eq!(ws.read(b"/uncommitted.txt").unwrap(), b"still needed");
    ws.commit(&CommitProvenance::default()).unwrap();
    checkpoint(&ws);
    ws.gc().unwrap();
    assert_eq!(ws.read(b"/uncommitted.txt").unwrap(), b"still needed");
}

#[test]
fn workspace_dirty_metadata_and_internal_attrs() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = repo(&tmp.path().join("store"))
        .workspace_create("workspaces/metadata/main", None, Deployment::Host)
        .unwrap();
    ws.write_blob(b"/file", b"content").unwrap();
    ws.commit(&CommitProvenance::default()).unwrap();
    let original = ws.tree().lookup(b"/file").unwrap();
    let inode_id = read_attrs_block(ws.store(), &original.attrs.unwrap())
        .unwrap()
        .inode_id;

    ws.tree().upsert(
        b"/file",
        agentvfs::Entry {
            mode: 0o100600,
            ..original
        },
    );
    assert!(matches!(
        ws.live_diff().unwrap().as_slice(),
        [DeltaOp::File { mode, .. }] if *mode == 0o600
    ));

    let user_attrs = write_attrs_block(
        ws.store(),
        &AttrsBlock {
            xattrs: vec![(b"user.x".to_vec(), b"1".to_vec())],
            device: None,
            inode_id,
        },
    )
    .unwrap();
    ws.tree().upsert(
        b"/file",
        agentvfs::Entry {
            attrs: Some(user_attrs),
            ..original
        },
    );
    assert!(matches!(
        ws.live_diff().unwrap().as_slice(),
        [DeltaOp::File { xattrs, .. }]
            if xattrs.contains(&("user.x".to_string(), "31".to_string()))
    ));

    let internal_attrs = write_attrs_block(
        ws.store(),
        &AttrsBlock {
            xattrs: vec![(b"agentvfs.mtime".to_vec(), b"1".to_vec())],
            device: None,
            inode_id,
        },
    )
    .unwrap();
    ws.tree().upsert(
        b"/file",
        agentvfs::Entry {
            attrs: Some(internal_attrs),
            ..original
        },
    );
    assert!(ws.live_diff().unwrap().is_empty());
}

#[test]
fn workspace_gc_refuses_drained_delta_until_commit_refresh_or_drop() {
    let tmp = tempfile::tempdir().unwrap();
    let repository = repo(&tmp.path().join("store"));
    let ws = repository
        .workspace_create("workspaces/gate/main", None, Deployment::Host)
        .unwrap();
    ws.write_blob(b"/dirty.txt", b"uncommitted").unwrap();
    // Drained and fsynced: the objects are durable but reachable from no
    // ref, so both GC entries must still refuse — and name the workspace.
    checkpoint(&ws);
    for gc_result in [repository.gc().unwrap_err(), ws.gc().unwrap_err()] {
        assert!(
            gc_result.to_string().contains("workspaces/gate/main"),
            "{gc_result}"
        );
        assert!(
            gc_result.to_string().contains("uncommitted delta"),
            "{gc_result}"
        );
    }
    assert_eq!(ws.read(b"/dirty.txt").unwrap(), b"uncommitted");

    // Commit clears the delta: clean workspaces never block GC.
    ws.commit(&CommitProvenance::default()).unwrap();
    checkpoint(&ws);
    repository.gc().unwrap();
    ws.gc().unwrap();

    // A tombstone is uncommitted state too: removing a committed path must
    // gate GC again until the deletion is committed.
    ws.remove(b"/dirty.txt");
    checkpoint(&ws);
    assert!(ws.gc().is_err());
    ws.commit(&CommitProvenance::default()).unwrap();
    checkpoint(&ws);
    ws.gc().unwrap();

    // refresh folds the overlay back to the head: same unblocking contract.
    ws.write_blob(b"/again.txt", b"dirty").unwrap();
    assert!(repository.gc().is_err());
    ws.refresh().unwrap();
    checkpoint(&ws);
    repository.gc().unwrap();
}

#[test]
fn workspace_gc_registry_isolates_workspaces_and_clears_on_drop() {
    let tmp = tempfile::tempdir().unwrap();
    let repository = repo(&tmp.path().join("store"));
    let first = repository
        .workspace_create("workspaces/first/main", None, Deployment::Host)
        .unwrap();
    let second = repository
        .workspace_create("workspaces/second/main", None, Deployment::Host)
        .unwrap();
    first.commit(&CommitProvenance::default()).unwrap();
    checkpoint(&first);

    // A clean live workspace (second, empty delta) never blocks GC.
    checkpoint(&second);
    repository.gc().unwrap();

    // Only the dirty workspace is named; the clean one stays a non-issue.
    first.write_blob(b"/first.txt", b"one").unwrap();
    let err = repository.gc().unwrap_err();
    assert!(err.to_string().contains("workspaces/first/main"), "{err}");
    assert!(!err.to_string().contains("workspaces/second/main"), "{err}");

    // Committing the first unblocks while the second stays clean.
    first.commit(&CommitProvenance::default()).unwrap();
    checkpoint(&first);
    repository.gc().unwrap();

    // The second workspace goes dirty, then is dropped: the registry entry
    // dies with it and GC is allowed again without any commit. (Its objects
    // are checkpointed first — an un-drained pending set gates GC at the
    // store level, independent of the registry.)
    second.write_blob(b"/second.txt", b"two").unwrap();
    assert!(repository.gc().is_err());
    checkpoint(&second);
    drop(second);
    repository.gc().unwrap();

    // Isolation across restart: a fresh repository instance on the same
    // store starts with an empty registry; the surviving first workspace's
    // state stays intact.
    let (head, content) = (
        first.head().unwrap().unwrap(),
        first.read(b"/first.txt").unwrap(),
    );
    drop(first);
    drop(repository);
    let reopened = repo(&tmp.path().join("store"));
    let attached = reopened
        .workspace_attach("workspaces/first/main", Deployment::Host)
        .unwrap();
    assert_eq!(attached.head().unwrap(), Some(head));
    assert_eq!(attached.read(b"/first.txt").unwrap(), content);
    assert!(attached.read(b"/second.txt").is_err());
    checkpoint(&attached);
    reopened.gc().unwrap();
}

#[test]
fn write_blob_ensures_nested_ancestors_and_refuses_structural_conflicts() {
    let tmp = tempfile::tempdir().unwrap();
    let repository = repo(&tmp.path().join("store"));
    let ws = repository
        .workspace_create("workspaces/nested/main", None, Deployment::Host)
        .unwrap();

    // A nested write atomically mints ancestor directories with
    // deterministic inode identity.
    ws.write_blob(b"/n/deep/file.txt", b"deep").unwrap();
    assert_eq!(ws.read(b"/n/deep/file.txt").unwrap(), b"deep");
    let dir_entry = ws.tree().lookup(b"/n/deep").unwrap();
    assert_eq!(dir_entry.kind, agentvfs::EntryKind::Tree);
    let block = read_attrs_block(ws.store(), &dir_entry.attrs.unwrap()).unwrap();
    assert_eq!(
        block.inode_id,
        Some(agentvfs::attrs::derive_dir_inode_id(b"/n/deep"))
    );

    // An existing directory keeps its metadata on the next nested write.
    let before = ws.tree().lookup(b"/n/deep").unwrap();
    ws.write_blob(b"/n/deep/other.txt", b"o").unwrap();
    assert_eq!(ws.tree().lookup(b"/n/deep").unwrap(), before);

    // The committed tree carries the whole chain, so nothing serializes as
    // an unreachable subtree.
    let published = ws.commit(&CommitProvenance::default()).unwrap();
    let shown = ws.show(&published.commit).unwrap();
    for path in [
        "/n".as_bytes(),
        "/n/deep".as_bytes(),
        "/n/deep/file.txt".as_bytes(),
        "/n/deep/other.txt".as_bytes(),
    ] {
        assert!(
            shown.entries.contains_key(path),
            "{:?} missing from the committed tree",
            String::from_utf8_lossy(path)
        );
    }

    // A file ancestor refuses the nested write loudly and atomically.
    ws.write_blob(b"/flat", b"f").unwrap();
    let err = ws.write_blob(b"/flat/child", b"c").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotADirectory, "{err}");
    assert_eq!(ws.read(b"/flat").unwrap(), b"f");
    assert!(ws.tree().lookup(b"/flat/child").is_none());

    // A live directory refuses a file at the same path.
    let err = ws.write_blob(b"/n", b"x").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::IsADirectory, "{err}");
    assert_eq!(
        ws.tree().lookup(b"/n").unwrap().kind,
        agentvfs::EntryKind::Tree
    );

    // Neither refusal left a trace in the committed tree.
    let republished = ws.commit(&CommitProvenance::default()).unwrap();
    assert!(
        !ws.show(&republished.commit)
            .unwrap()
            .entries
            .contains_key(b"/flat/child".as_slice()),
        "a refused write must not serialize a child under a file"
    );

    // A tombstoned ancestor is filled by the next nested write; earlier
    // base content under it resurfaces with the revived directory.
    ws.remove(b"/n/deep");
    ws.write_blob(b"/n/deep/again.txt", b"a").unwrap();
    assert_eq!(ws.read(b"/n/deep/again.txt").unwrap(), b"a");
    assert_eq!(
        ws.tree().lookup(b"/n/deep").unwrap().kind,
        agentvfs::EntryKind::Tree
    );
    let final_published = ws.commit(&CommitProvenance::default()).unwrap();
    let final_shown = ws.show(&final_published.commit).unwrap();
    assert!(final_shown
        .entries
        .contains_key(b"/n/deep/again.txt".as_slice()));
    assert!(final_shown
        .entries
        .contains_key(b"/n/deep/file.txt".as_slice()));

    // Restart: the nested tree reads back from a fresh store handle.
    drop(ws);
    drop(repository);
    let reopened = repo(&tmp.path().join("store"));
    let attached = reopened
        .workspace_attach("workspaces/nested/main", Deployment::Host)
        .unwrap();
    assert_eq!(attached.read(b"/n/deep/file.txt").unwrap(), b"deep");
    assert_eq!(attached.read(b"/n/deep/again.txt").unwrap(), b"a");
    assert_eq!(attached.read(b"/n/deep/other.txt").unwrap(), b"o");
    assert_eq!(attached.read(b"/flat").unwrap(), b"f");
}
