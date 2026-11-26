use std::path::Path;

use agentvfs::commit::Commit;
use agentvfs::hash::Hash;
use agentvfs::merge_state::MergeResolution;
use agentvfs::object_store::ObjectStore;
use agentvfs::rebase::RebaseOutcome;
use agentvfs::repository::Repository;
use agentvfs::tree_serialize::{rebuild_working_tree, serialize_working_tree_v2};
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};

fn blob(store: &ObjectStore, content: &[u8]) -> Entry {
    Entry {
        kind: EntryKind::Blob,
        hash: store.write_blob(content).unwrap(),
        mode: 0o100644,
        uid: 0,
        gid: 0,
        attrs: None,
    }
}

fn commit(store: &ObjectStore, files: &[(&str, &[u8])], parents: Vec<Hash>) -> Hash {
    let tree = WorkingTree::new();
    for (path, content) in files {
        tree.upsert(path.as_bytes(), blob(store, content));
    }
    let mut written = Vec::new();
    let root = serialize_working_tree_v2(&tree, store, &mut written, None).unwrap();
    store.write_commit(&Commit::new(root, parents, 1)).unwrap()
}

fn read_file(store: &ObjectStore, commit: &Hash, path: &str) -> Vec<u8> {
    let commit = store.read_commit(commit).unwrap();
    let tree = WorkingTree::new();
    rebuild_working_tree(&commit.tree, store, &tree).unwrap();
    store.read_blob(&tree.lookup(path.as_bytes()).unwrap().hash).unwrap()
}

fn checkpoint(store: &ObjectStore) {
    let pending: Vec<_> = store.drain_pending().into_iter().collect();
    store.fsync_pending(&pending).unwrap();
}

fn open(root: &Path) -> ObjectStore {
    let store = ObjectStore::new_pack(root);
    store.init_layout().unwrap();
    store
}

fn setup(root: &Path) -> (Hash, Hash, Hash) {
    let store = open(root);
    let base = commit(&store, &[("/file", b"base\n")], vec![]);
    let first = commit(&store, &[("/file", b"feature\n"), ("/feature-1", b"one")], vec![base]);
    let second = commit(
        &store,
        &[("/file", b"feature\n"), ("/feature-1", b"one"), ("/feature-2", b"two")],
        vec![first],
    );
    store.write_ref("feature", &second).unwrap();
    let main = commit(&store, &[("/file", b"main\n"), ("/main", b"main")], vec![base]);
    store.write_ref("main", &main).unwrap();
    checkpoint(&store);
    (base, second, main)
}

fn complete(repo: &Repository, mut outcome: RebaseOutcome) -> Hash {
    loop {
        match outcome {
            RebaseOutcome::Completed(completion) => return completion.head,
            RebaseOutcome::Planned(plan) => {
                outcome = repo.rebase_continue(&plan.id).unwrap();
            }
        }
    }
}

#[test]
fn conflicted_rebase_resumes_with_linear_history_after_gc_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let (_base, original_head, onto) = setup(&root);
    let store = open(&root);
    let repo = Repository::new(store);

    let outcome = repo.rebase_start("feature", onto, original_head).unwrap();
    let RebaseOutcome::Planned(plan) = outcome else {
        panic!("first feature commit must conflict");
    };
    assert!(plan.unresolved());
    assert_eq!(repo.store().read_ref("feature").unwrap(), Some(original_head));
    let custom = blob(repo.store(), b"combined\n");
    let plan = repo.merge_resolve(&plan.id, b"/file", MergeResolution::Entry(custom)).unwrap();
    assert!(!plan.unresolved());
    assert_eq!(repo.store().read_ref("feature").unwrap(), Some(original_head));

    checkpoint(repo.store());
    repo.gc().unwrap();
    drop(repo);
    let reopened = open(&root);
    let repo = Repository::new(reopened);
    let first = repo.rebase_continue(&plan.id).unwrap();
    let second_head = complete(&repo, first);
    assert_eq!(repo.store().read_ref("feature").unwrap(), Some(second_head));

    let second = repo.store().read_commit(&second_head).unwrap();
    assert_eq!(second.parents.len(), 1);
    assert!(second.edit_ops.is_empty());
    let first_head = second.parents[0];
    let first = repo.store().read_commit(&first_head).unwrap();
    assert_eq!(first.parents, vec![onto]);
    assert_eq!(read_file(repo.store(), &second_head, "/file"), b"combined\n");
    assert_eq!(read_file(repo.store(), &second_head, "/main"), b"main");
    assert_eq!(read_file(repo.store(), &second_head, "/feature-1"), b"one");
    assert_eq!(read_file(repo.store(), &second_head, "/feature-2"), b"two");
    assert!(repo.store().read_commit(&original_head).is_ok());

    checkpoint(repo.store());
    drop(repo);
    let reopened = open(&root);
    assert_eq!(read_file(&reopened, &second_head, "/file"), b"combined\n");
    assert!(reopened.read_commit(&original_head).is_ok());
}

#[test]
fn rebase_cas_failure_preserves_the_new_external_head_and_allows_abort() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let (_base, original_head, onto) = setup(&root);
    let store = open(&root);
    let repo = Repository::new(store);
    let RebaseOutcome::Planned(plan) = repo.rebase_start("feature", onto, original_head).unwrap() else {
        panic!("expected conflict");
    };
    let plan = repo
        .merge_resolve(&plan.id, b"/file", MergeResolution::Ours)
        .unwrap();

    let external = commit(repo.store(), &[("/external", b"external")], vec![original_head]);
    repo.store().write_ref("feature", &external).unwrap();
    let next = match repo.rebase_continue(&plan.id).unwrap() {
        RebaseOutcome::Planned(next) => next,
        RebaseOutcome::Completed(_) => panic!("second rebase step must precede final CAS"),
    };
    let error = repo.rebase_continue(&next.id).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(repo.store().read_ref("feature").unwrap(), Some(external));
    assert!(repo.rebase_abort(&next.id).unwrap());
    assert_eq!(repo.store().read_ref("feature").unwrap(), Some(external));
}

#[test]
fn rebase_rejects_merge_commit_chains() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let store = open(&root);
    let base = commit(&store, &[("/base", b"base")], vec![]);
    let left = commit(&store, &[("/left", b"left")], vec![base]);
    let right = commit(&store, &[("/right", b"right")], vec![base]);
    let merged = commit(
        &store,
        &[("/base", b"base"), ("/left", b"left"), ("/right", b"right")],
        vec![left, right],
    );
    let onto = commit(&store, &[("/onto", b"onto")], vec![base]);
    store.write_ref("feature", &merged).unwrap();
    let repo = Repository::new(store);
    let error = repo.rebase_start("feature", onto, merged).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("single-parent"));
    assert_eq!(repo.store().read_ref("feature").unwrap(), Some(merged));
}

#[test]
fn clean_rebase_fast_forward_and_up_to_date_have_explicit_results() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let store = open(&root);
    let base = commit(&store, &[("/file", b"base\n")], vec![]);
    let feature = commit(&store, &[("/file", b"feature\n")], vec![base]);
    store.write_ref("main", &base).unwrap();
    let repo = Repository::new(store);
    let RebaseOutcome::Completed(completion) = repo.rebase_start("main", feature, base).unwrap() else {
        panic!("main must fast-forward to feature");
    };
    assert_eq!(completion.head, feature);
    assert_eq!(completion.replayed, 0);
    let RebaseOutcome::Completed(completion) = repo.rebase_start("main", base, feature).unwrap() else {
        panic!("feature is already contained in main");
    };
    assert_eq!(completion.head, feature);
    assert_eq!(completion.replayed, 0);
}
