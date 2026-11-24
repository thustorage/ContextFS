use std::sync::Arc;

use agentvfs::repository::{CommitProvenance, Repository};
use agentvfs::tree_delta::DeltaOp;
use agentvfs::workspace::{Deployment, Workspace};
use agentvfs::{Hash, ObjectStore};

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

#[test]
fn restore_files_dirs_and_deletions_into_a_dirty_overlay() {
    let tmp = tempfile::tempdir().unwrap();
    let repository = repo(&tmp.path().join("store"));
    let ws = workspace(&repository, "workspaces/restore/main");

    // An empty root commit: a source state that provides nothing.
    let c0 = ws.commit(&CommitProvenance::default()).unwrap();

    ws.write_blob(b"/keep.txt", b"keep").unwrap();
    ws.write_blob(b"/src/a.txt", b"a-v1").unwrap();
    ws.write_blob(b"/src/b.txt", b"b-v1").unwrap();
    ws.write_blob(b"/gone.txt", b"gone-v1").unwrap();
    let c1 = ws.commit(&CommitProvenance::default()).unwrap();

    ws.write_blob(b"/src/a.txt", b"a-v2").unwrap();
    ws.remove(b"/src/b.txt");
    ws.write_blob(b"/src/sub/deep.txt", b"deep").unwrap();
    let c2 = ws.commit(&CommitProvenance::default()).unwrap();
    assert!(ws.live_diff().unwrap().is_empty());

    // Unrelated local state that every restore below must preserve.
    ws.write_blob(b"/src/a.txt", b"local-a").unwrap();
    ws.write_blob(b"/unrelated.txt", b"local").unwrap();

    // A single file from a LEGACY tree (the commit's root) overwrites the
    // local edit at exactly that path.
    let restored = ws.restore_paths(&c1.root, &[b"/src/a.txt"]).unwrap();
    assert_eq!(ws.read(b"/src/a.txt").unwrap(), b"a-v1");
    assert_eq!(op_paths(&restored), vec!["/src/a.txt", "/unrelated.txt"]);

    // Local paths under a restored directory are removed with it.
    ws.write_blob(b"/src/extra.txt", b"extra").unwrap();

    // A directory restore is recursive: the subtree matches the source
    // exactly — source content comes back, the source's tombstoned
    // /src/b.txt stays hidden, and the local /src/extra.txt is removed.
    let restored = ws.restore_paths(&c2.commit, &[b"/src"]).unwrap();
    assert_eq!(ws.read(b"/src/a.txt").unwrap(), b"a-v2");
    assert_eq!(ws.read(b"/src/sub/deep.txt").unwrap(), b"deep");
    assert!(ws.read(b"/src/extra.txt").is_err());
    assert!(ws.read(b"/src/b.txt").is_err());
    assert_eq!(op_paths(&restored), vec!["/unrelated.txt"]);
    assert_eq!(ws.read(b"/unrelated.txt").unwrap(), b"local");
    assert_eq!(ws.read(b"/keep.txt").unwrap(), b"keep");

    // Restoring a path to its head state is a no-op restore.
    let restored = ws.restore_paths(&c2.commit, &[b"/gone.txt"]).unwrap();
    assert_eq!(op_paths(&restored), vec!["/unrelated.txt"]);
    assert_eq!(ws.read(b"/gone.txt").unwrap(), b"gone-v1");

    // The empty root commit lacks /gone.txt: restoring it from there
    // tombstones the live file.
    let restored = ws.restore_paths(&c0.commit, &[b"/gone.txt"]).unwrap();
    assert_eq!(op_paths(&restored), vec!["/gone.txt", "/unrelated.txt"]);
    assert!(ws.read(b"/gone.txt").is_err());
    assert!(ws.tree().lookup(b"/gone.txt").is_none());

    // Committing the restored overlay publishes exactly the changes left
    // standing: the replayed deletion and the unrelated file.
    let published = ws.commit(&CommitProvenance::default()).unwrap();
    let details = ws.show(&published.commit).unwrap();
    assert_eq!(op_paths(&details.diff), vec!["/gone.txt", "/unrelated.txt"]);
    assert_eq!(ws.read(b"/src/a.txt").unwrap(), b"a-v2");
}

#[test]
fn restore_rejects_structural_conflicts_without_touching_the_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let repository = repo(&tmp.path().join("store"));
    let dir_ws = workspace(&repository, "workspaces/dirs/main");
    dir_ws.write_blob(b"/d/f.txt", b"in-dir").unwrap();
    dir_ws.write_blob(b"/x/y.txt", b"y").unwrap();
    let c_dir = dir_ws.commit(&CommitProvenance::default()).unwrap();

    let file_ws = workspace(&repository, "workspaces/files/main");
    file_ws.write_blob(b"/d", b"flat-file").unwrap();
    file_ws.write_blob(b"/x", b"flat-x").unwrap();
    let c_file = file_ws.commit(&CommitProvenance::default()).unwrap();
    checkpoint(&dir_ws);
    checkpoint(&file_ws);

    // dir over live file, file over live dir, and a restore under a live
    // file ancestor: all refused loudly, nothing applied.
    let err = file_ws.restore_paths(&c_dir.commit, &[b"/d"]).unwrap_err();
    assert!(err.to_string().contains("structural conflict"), "{err}");
    let err = dir_ws.restore_paths(&c_file.commit, &[b"/d"]).unwrap_err();
    assert!(err.to_string().contains("structural conflict"), "{err}");
    let err = file_ws
        .restore_paths(&c_dir.commit, &[b"/x/y.txt"])
        .unwrap_err();
    assert!(err.to_string().contains("structural conflict"), "{err}");

    // Both workspaces are exactly as they were: same live diff, same
    // content, and a commit reproduces the unchanged tree.
    assert!(dir_ws.live_diff().unwrap().is_empty());
    assert!(file_ws.live_diff().unwrap().is_empty());
    assert_eq!(dir_ws.read(b"/d/f.txt").unwrap(), b"in-dir");
    assert_eq!(file_ws.read(b"/d").unwrap(), b"flat-file");
    let republished = file_ws.commit(&CommitProvenance::default()).unwrap();
    assert_eq!(republished.commit, c_file.commit);
    assert_eq!(republished.root, c_file.root);
}

#[test]
fn restore_path_rules_reject_traversal_and_overlaps() {
    let tmp = tempfile::tempdir().unwrap();
    let repository = repo(&tmp.path().join("store"));
    let ws = workspace(&repository, "workspaces/rules/main");
    ws.write_blob(b"/a/keep.txt", b"a").unwrap();
    ws.write_blob(b"/a/b", b"b").unwrap();
    let published = ws.commit(&CommitProvenance::default()).unwrap();

    for bad in [
        &b""[..],
        b"relative",
        b"/",
        b"/trailing/",
        b"//double",
        b"/a/../escape",
        b"/a/./here",
        b"/..",
    ] {
        let err = ws.restore_paths(&published.commit, &[bad]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
    }
    assert!(ws.live_diff().unwrap().is_empty());

    for bad in [
        vec![b"/a".as_slice(), b"/a"],
        vec![b"/a".as_slice(), b"/a/b"],
    ] {
        let err = ws.restore_paths(&published.commit, &bad).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
    }
    let err = ws.restore_paths(&published.commit, &[]).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(ws.live_diff().unwrap().is_empty());

    // The illegal file-over-dir shape is refused by the collaboration API
    // itself — restore never has to cope with it through a hand-built tree.
    // The refusal leaves exactly the legal /flat write in the delta.
    ws.write_blob(b"/flat", b"f").unwrap();
    let err = ws.write_blob(b"/flat/child", b"c").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotADirectory, "{err}");
    assert!(ws.tree().lookup(b"/flat/child").is_none());
    assert_eq!(op_paths(&ws.live_diff().unwrap()), vec!["/flat"]);

    // A non-ref hash names no commit and no tree.
    let missing = Hash([0xEE; 32]);
    let err = ws.restore_paths(&missing, &[b"/a"]).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
}

#[test]
fn restore_survives_restart_with_a_pin_protected_source_across_gc() {
    let tmp = tempfile::tempdir().unwrap();
    let store_path = tmp.path().join("store");
    let repository = repo(&store_path);
    let main = workspace(&repository, "workspaces/main");
    main.write_blob(b"/base.txt", b"base").unwrap();
    main.commit(&CommitProvenance::default()).unwrap();

    // An independent root history whose ref is then deleted: its commit is
    // reachable from nothing but the stale pin written below.
    let src = workspace(&repository, "workspaces/src");
    src.write_blob(b"/keep.txt", b"source").unwrap();
    let src_head = src.commit(&CommitProvenance::default()).unwrap();
    checkpoint(&src);
    assert!(repository.store().delete_ref("workspaces/src").unwrap());

    let pins = store_path.join("pins");
    std::fs::create_dir_all(&pins).unwrap();
    std::fs::write(pins.join("pins.lock"), b"").unwrap();
    std::fs::write(pins.join("stale-restore-test"), src_head.commit.0).unwrap();
    checkpoint(&main);
    repository.gc().unwrap();

    // Restart on the same store and restore from the pin-protected source.
    drop(main);
    drop(src);
    drop(repository);
    let reopened = repo(&store_path);
    let attached = reopened
        .workspace_attach("workspaces/main", Deployment::Host)
        .unwrap();
    let restored = attached
        .restore_paths(&src_head.commit, &[b"/keep.txt"])
        .unwrap();
    assert_eq!(op_paths(&restored), vec!["/keep.txt"]);
    assert_eq!(attached.read(b"/keep.txt").unwrap(), b"source");
    assert_eq!(attached.read(b"/base.txt").unwrap(), b"base");

    // The restored overlay is an uncommitted delta: the registry gate keeps
    // GC away until the restore is committed.
    assert!(reopened.gc().is_err());

    // The pin dies with the test file; after the commit the restored blobs
    // are reachable from the branch head while the source-only objects are
    // reclaimed.
    std::fs::remove_file(pins.join("stale-restore-test")).unwrap();
    attached.commit(&CommitProvenance::default()).unwrap();
    checkpoint(&attached);
    reopened.gc().unwrap();
    assert_eq!(attached.read(b"/keep.txt").unwrap(), b"source");
    assert!(reopened.store().read_commit(&src_head.commit).is_err());
}
