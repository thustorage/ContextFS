//! Rename-aware three-way merge (P-rename task part A): the rename matrix,
//! copy/ambiguity fail-closed behavior, resolution/replan consistency, and
//! decision-report determinism. The legacy `three_way_merge` signature must
//! keep the historical no-detection behavior byte-for-byte.

use std::collections::BTreeMap;

use agentvfs::attrs::{derive_inode_id, read_inode_id, write_attrs_block, AttrsBlock};
use agentvfs::hash::{hash_to_hex, Hash, ZERO_HASH};
use agentvfs::merge::{
    MergeConflictKind, MergeContext, MergeEngineKind, MergeOptions, MergeReportEvent,
    MergeStage, PathOutcome, StageOutcome, three_way_merge, three_way_merge_ctx,
};
use agentvfs::object_store::ObjectStore;
use agentvfs::rename_detect::{RenameMethod, RenameOptions, RenameSide};
use agentvfs::tree_serialize::{rebuild_working_tree, serialize_working_tree_v2};
use agentvfs::working_tree::{Entry, EntryKind, WorkingTree};
use agentvfs::{commit::Commit, merge::MergeRun};

fn tmp_store() -> (tempfile::TempDir, ObjectStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = ObjectStore::new(dir.path());
    store.init_layout().expect("init_layout");
    (dir, store)
}

fn blob(store: &ObjectStore, content: &[u8]) -> Entry {
    Entry {
        kind: EntryKind::Blob,
        hash: store.write_blob(content).expect("write blob"),
        mode: 0o100644,
        uid: 0,
        gid: 0,
        attrs: None,
    }
}

fn with_named_inode(store: &ObjectStore, entry: Entry, path: &[u8]) -> Entry {
    let inode = derive_inode_id(&entry.hash, path);
    let mut entry = entry;
    entry.attrs = Some(
        write_attrs_block(
            store,
            &AttrsBlock {
                xattrs: Vec::new(),
                device: None,
                inode_id: Some(inode),
            },
        )
        .expect("write attrs"),
    );
    entry
}

fn with_shared_inode(store: &ObjectStore, entry: Entry, path: &[u8]) -> Entry {
    let inode = derive_inode_id(&entry.hash, path);
    let mut entry = entry;
    entry.attrs = Some(
        write_attrs_block(
            store,
            &AttrsBlock {
                xattrs: vec![(agentvfs::attrs::XATTR_SHARED.to_vec(), b"1".to_vec())],
                device: None,
                inode_id: Some(inode),
            },
        )
        .expect("write attrs"),
    );
    entry
}

fn commit_entries(store: &ObjectStore, entries: &[(&str, Entry)], parents: Vec<Hash>) -> Hash {
    let wt = WorkingTree::new();
    for (path, entry) in entries {
        wt.upsert(path.as_bytes(), *entry);
    }
    let mut written = Vec::new();
    let root =
        serialize_working_tree_v2(&wt, store, &mut written, None).expect("serialize v2");
    store
        .write_commit(&Commit::new(root, parents, 0))
        .expect("write commit")
}

fn rename_enabled() -> MergeOptions {
    MergeOptions {
        rename: RenameOptions {
            enabled: true,
            ..RenameOptions::default()
        },
        ..MergeOptions::default()
    }
}

fn run_merge(
    store: &ObjectStore,
    base: &Hash,
    ours: &Hash,
    theirs: &Hash,
    options: &MergeOptions,
) -> MergeRun {
    let registry = agentvfs::merge_plugins::PluginRegistry::new();
    let ctx = MergeContext::new(options.clone(), &registry).expect("context validates");
    three_way_merge_ctx(store, base, ours, theirs, &ctx).expect("merge runs")
}

fn expect_merged(run: &MergeRun) -> WorkingTree {
    match &run.outcome {
        agentvfs::merge::MergeTreeOutcome::Merged(tree) => tree.clone(),
        agentvfs::merge::MergeTreeOutcome::Conflicts(conflicts) => {
            let paths: Vec<String> = conflicts
                .iter()
                .map(|conflict| String::from_utf8_lossy(&conflict.path).to_string())
                .collect();
            panic!("unexpected conflicts at {paths:?}")
        }
    }
}

fn expect_conflicts(run: &MergeRun) -> Vec<agentvfs::merge::MergeConflict> {
    match &run.outcome {
        agentvfs::merge::MergeTreeOutcome::Conflicts(conflicts) => conflicts.clone(),
        agentvfs::merge::MergeTreeOutcome::Merged(_) => {
            panic!("expected conflicts, got a clean merge")
        }
    }
}

fn flat_map(store: &ObjectStore, commit: &Hash) -> BTreeMap<Vec<u8>, Entry> {
    let commit = store.read_commit(commit).expect("read commit");
    let wt = WorkingTree::new();
    rebuild_working_tree(&commit.tree, store, &wt).expect("rebuild");
    let mut out = BTreeMap::new();
    wt.for_each(&mut |path, entry| {
        out.insert(path.to_vec(), *entry);
    });
    out
}

fn resolved_merge(
    store: &ObjectStore,
    base: &Hash,
    ours: &Hash,
    theirs: &Hash,
    conflicts: &[agentvfs::merge::MergeConflict],
    options: &MergeOptions,
) -> MergeRun {
    let mut base_tree = agentvfs::merge_state::load_commit_tree(store, base).expect("load base");
    let mut ours_tree = agentvfs::merge_state::load_commit_tree(store, ours).expect("load ours");
    let mut theirs_tree =
        agentvfs::merge_state::load_commit_tree(store, theirs).expect("load theirs");
    agentvfs::merge_state::apply_merge_resolutions(store, &mut base_tree, &mut ours_tree, &mut theirs_tree, conflicts)
        .expect("apply resolutions");
    let base = agentvfs::merge_state::commit_merge_tree(&base_tree, store).expect("commit base");
    let ours = agentvfs::merge_state::commit_merge_tree(&ours_tree, store).expect("commit ours");
    let theirs =
        agentvfs::merge_state::commit_merge_tree(&theirs_tree, store).expect("commit theirs");
    run_merge(store, &base, &ours, &theirs, options)
}

// ---------------------------------------------------------------------------
// Legacy compatibility
// ---------------------------------------------------------------------------

#[test]
fn legacy_signature_keeps_no_detection_behavior() {
    let (_dir, s) = tmp_store();
    let moved = blob(&s, b"moved");
    let base = commit_entries(&s, &[("/old", moved)], vec![]);
    let ours = commit_entries(&s, &[("/new", moved)], vec![base]);
    let theirs = commit_entries(&s, &[("/other", moved)], vec![base]);

    // Bare signature: no detection is even attempted, both destinations
    // survive exactly as the historical engine produced.
    let outcome = three_way_merge(&s, &base, &ours, &theirs).expect("merge");
    let tree = match outcome {
        agentvfs::merge::MergeTreeOutcome::Merged(tree) => tree,
        agentvfs::merge::MergeTreeOutcome::Conflicts(conflicts) => {
            panic!("expected clean legacy merge, got {} conflicts", conflicts.len())
        }
    };
    assert!(tree.lookup(b"/old").is_none());
    assert!(tree.lookup(b"/new").is_some());
    assert!(tree.lookup(b"/other").is_some());
}

#[test]
fn detection_disabled_report_records_it_and_matches_legacy() {
    let (_dir, s) = tmp_store();
    let moved = blob(&s, b"moved");
    let base = commit_entries(&s, &[("/old", moved)], vec![]);
    let ours = commit_entries(&s, &[("/new", moved)], vec![base]);
    let theirs = commit_entries(&s, &[("/other", moved)], vec![base]);

    let run = run_merge(&s, &base, &ours, &theirs, &MergeOptions::default());
    assert_eq!(run.report.engine, MergeEngineKind::Legacy);
    assert!(run.report.events.iter().any(|event| matches!(
        event,
        MergeReportEvent::RenameDetectionDisabled { .. }
    )));
    assert!(run.report.renames.is_empty());
    // Same clean outcome as the bare signature.
    let tree = expect_merged(&run);
    assert!(tree.lookup(b"/new").is_some());
    assert!(tree.lookup(b"/other").is_some());
}

// ---------------------------------------------------------------------------
// Core rename matrix
// ---------------------------------------------------------------------------

#[test]
fn simple_rename_moves_content_and_drops_old_path() {
    let (_dir, s) = tmp_store();
    let entry = with_named_inode(&s, blob(&s, b"payload"), b"/old");
    let base = commit_entries(&s, &[("/old", entry), ("/keep", blob(&s, b"k"))], vec![]);
    let ours = commit_entries(&s, &[("/new", entry), ("/keep", blob(&s, b"k"))], vec![base]);
    let theirs = commit_entries(&s, &[("/old", entry), ("/keep", blob(&s, b"k"))], vec![base]);

    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    assert_eq!(run.report.engine, MergeEngineKind::RenameAware);
    let tree = expect_merged(&run);
    assert!(tree.lookup(b"/old").is_none(), "no ghost old path");
    assert_eq!(tree.lookup(b"/new").unwrap().hash, entry.hash);
    assert_eq!(tree.lookup(b"/keep").unwrap().hash, blob(&s, b"k").hash);

    // Report records the rename with identity and method.
    assert_eq!(run.report.renames.len(), 1);
    let record = &run.report.renames[0];
    assert_eq!(record.old_path, b"/old".to_vec());
    assert_eq!(record.new_path, b"/new".to_vec());
    assert_eq!(record.side, RenameSide::Ours);
    assert_eq!(record.method, RenameMethod::ExactIdentity);
    assert_eq!(record.inode_id, read_inode_id(&s, &entry).unwrap());
    let trace = run
        .report
        .paths
        .iter()
        .find(|trace| trace.path == b"/new".to_vec())
        .expect("new path traced");
    assert!(trace.rename.is_some());
    assert!(matches!(
        trace.outcome,
        PathOutcome::Taken { .. }
    ));
}

#[test]
fn rename_vs_edit_follows_to_the_new_path() {
    let (_dir, s) = tmp_store();
    let entry = blob(&s, b"line one\nline two\n");
    let base = commit_entries(&s, &[("/old", entry)], vec![]);
    let ours = commit_entries(&s, &[("/new", entry)], vec![base]);
    let theirs = commit_entries(
        &s,
        &[("/old", blob(&s, b"line one\nline two edited\n"))],
        vec![base],
    );

    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    let tree = expect_merged(&run);
    assert!(tree.lookup(b"/old").is_none());
    let merged = tree.lookup(b"/new").unwrap();
    let bytes = s.read_blob(&merged.hash).unwrap();
    assert_eq!(bytes, b"line one\nline two edited\n");
}

#[test]
fn rename_vs_conflicting_edit_conflicts_at_new_path() {
    let (_dir, s) = tmp_store();
    let entry = blob(&s, b"shared line\n");
    let base = commit_entries(&s, &[("/old", entry)], vec![]);
    // Ours renames with a content change — only bounded similarity can
    // detect that shape (score 500‰ with these contents).
    let ours_entry = blob(&s, b"ours line\n");
    let ours = commit_entries(&s, &[("/new", ours_entry)], vec![base]);
    let theirs = commit_entries(&s, &[("/old", blob(&s, b"theirs line\n"))], vec![base]);

    let options = MergeOptions {
        rename: RenameOptions {
            enabled: true,
            similarity: true,
            min_similarity_permille: 400,
            ..RenameOptions::default()
        },
        ..MergeOptions::default()
    };
    let run = run_merge(&s, &base, &ours, &theirs, &options);
    let conflicts = expect_conflicts(&run);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path, b"/new".to_vec());
    assert_eq!(conflicts[0].kind, MergeConflictKind::BothModified);
    assert_eq!(conflicts[0].base, Some(entry));
    assert_eq!(conflicts[0].ours, Some(ours_entry));
    assert_eq!(conflicts[0].theirs, Some(blob(&s, b"theirs line\n")));
    assert!(run
        .report
        .renames
        .iter()
        .any(|record| record.method == RenameMethod::BoundedSimilarity));
}

#[test]
fn convergent_rename_to_same_target_is_clean() {
    let (_dir, s) = tmp_store();
    let entry = blob(&s, b"moved");
    let base = commit_entries(&s, &[("/old", entry)], vec![]);
    let ours = commit_entries(&s, &[("/new", entry)], vec![base]);
    let theirs = commit_entries(&s, &[("/new", entry)], vec![base]);

    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    let tree = expect_merged(&run);
    assert!(tree.lookup(b"/old").is_none());
    assert_eq!(tree.lookup(b"/new").unwrap().hash, entry.hash);
    assert_eq!(run.report.renames.len(), 2); // one edge per side
}

#[test]
fn divergent_rename_rename_conflicts_at_both_destinations_and_resolves() {
    let (_dir, s) = tmp_store();
    let entry = blob(&s, b"moved");
    let base = commit_entries(&s, &[("/old", entry)], vec![]);
    let ours = commit_entries(&s, &[("/na", entry)], vec![base]);
    let theirs = commit_entries(&s, &[("/nb", entry)], vec![base]);

    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    let conflicts = expect_conflicts(&run);
    assert_eq!(conflicts.len(), 2);
    assert!(conflicts.iter().all(|conflict| conflict.kind == MergeConflictKind::AddAdd));
    assert!(run.report.events.iter().any(|event| matches!(
        event,
        MergeReportEvent::DivergentRename { .. }
    )));

    // Resolution "ours keeps /na, deletes /nb": clean merge with no ghost.
    let mut resolved = conflicts.clone();
    resolved[0].resolution = Some(agentvfs::merge_state::MergeResolution::Ours);
    resolved[1].resolution = Some(agentvfs::merge_state::MergeResolution::Delete);
    let run = resolved_merge(&s, &base, &ours, &theirs, &resolved, &rename_enabled());
    let tree = expect_merged(&run);
    assert!(tree.lookup(b"/old").is_none(), "old path is a ghost");
    assert!(tree.lookup(b"/na").is_some());
    assert!(tree.lookup(b"/nb").is_none());

    // Resolution "keep both" reproduces the legacy both-destinations shape.
    let mut resolved = conflicts.clone();
    resolved[0].resolution = Some(agentvfs::merge_state::MergeResolution::Ours);
    resolved[1].resolution = Some(agentvfs::merge_state::MergeResolution::Theirs);
    let run = resolved_merge(&s, &base, &ours, &theirs, &resolved, &rename_enabled());
    let tree = expect_merged(&run);
    assert!(tree.lookup(b"/na").is_some());
    assert!(tree.lookup(b"/nb").is_some());

    // Resolution "delete both" leaves nothing behind.
    let mut resolved = conflicts.clone();
    resolved[0].resolution = Some(agentvfs::merge_state::MergeResolution::Delete);
    resolved[1].resolution = Some(agentvfs::merge_state::MergeResolution::Delete);
    let run = resolved_merge(&s, &base, &ours, &theirs, &resolved, &rename_enabled());
    let tree = expect_merged(&run);
    assert!(tree.lookup(b"/old").is_none());
    assert!(tree.lookup(b"/na").is_none());
    assert!(tree.lookup(b"/nb").is_none());
}

#[test]
fn divergent_rename_with_target_add_keeps_both_inputs_visible() {
    let (_dir, s) = tmp_store();
    let moved = blob(&s, b"moved");
    let independent = blob(&s, b"independent");
    let base = commit_entries(&s, &[("/old", moved)], vec![]);
    let ours = commit_entries(&s, &[("/na", moved)], vec![base]);
    let theirs = commit_entries(&s, &[("/nb", moved), ("/na", independent)], vec![base]);

    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    let conflicts = expect_conflicts(&run);
    let target = conflicts
        .iter()
        .find(|conflict| conflict.path == b"/na".as_slice())
        .unwrap();
    assert_eq!(target.ours, Some(moved));
    assert_eq!(target.theirs, Some(independent));
    assert!(conflicts
        .iter()
        .find(|conflict| conflict.path == b"/nb".as_slice())
        .is_some());
}

#[test]
fn rename_delete_conflicts_and_resolves_without_ghosts() {
    let (_dir, s) = tmp_store();
    let entry = blob(&s, b"moved");
    let base = commit_entries(&s, &[("/old", entry)], vec![]);
    let ours = commit_entries(&s, &[("/new", entry)], vec![base]);
    let theirs = commit_entries(&s, &[], vec![base]); // theirs deleted /old

    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    let conflicts = expect_conflicts(&run);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path, b"/new".to_vec());
    assert_eq!(conflicts[0].kind, MergeConflictKind::DeleteEdit);
    assert_eq!(conflicts[0].base, Some(entry));
    assert_eq!(conflicts[0].ours, Some(entry));
    assert_eq!(conflicts[0].theirs, None);

    // Accept the deletion: both paths gone.
    let mut resolved = conflicts.clone();
    resolved[0].resolution = Some(agentvfs::merge_state::MergeResolution::Delete);
    let run = resolved_merge(&s, &base, &ours, &theirs, &resolved, &rename_enabled());
    let tree = expect_merged(&run);
    assert!(tree.lookup(b"/old").is_none());
    assert!(tree.lookup(b"/new").is_none());

    // Keep the rename: the file lives at the new path only.
    let mut resolved = conflicts.clone();
    resolved[0].resolution = Some(agentvfs::merge_state::MergeResolution::Ours);
    let run = resolved_merge(&s, &base, &ours, &theirs, &resolved, &rename_enabled());
    let tree = expect_merged(&run);
    assert!(tree.lookup(b"/old").is_none());
    assert_eq!(tree.lookup(b"/new").unwrap().hash, entry.hash);
}

#[test]
fn rename_vs_independent_add_at_target_is_addadd() {
    let (_dir, s) = tmp_store();
    let entry = blob(&s, b"moved");
    let fresh = blob(&s, b"fresh");
    let base = commit_entries(&s, &[("/old", entry)], vec![]);
    let ours = commit_entries(&s, &[("/new", entry)], vec![base]);
    let theirs = commit_entries(&s, &[("/old", entry), ("/new", fresh)], vec![base]);

    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    let conflicts = expect_conflicts(&run);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path, b"/new".to_vec());
    assert_eq!(conflicts[0].kind, MergeConflictKind::AddAdd);
    // The old path dropped cleanly: no /old ghost either way.
    let mut resolved = conflicts.clone();
    resolved[0].resolution = Some(agentvfs::merge_state::MergeResolution::Theirs);
    let run = resolved_merge(&s, &base, &ours, &theirs, &resolved, &rename_enabled());
    let tree = expect_merged(&run);
    assert!(tree.lookup(b"/old").is_none());
    assert_eq!(tree.lookup(b"/new").unwrap().hash, fresh.hash);
}

#[test]
fn directory_rename_relocates_descendants_and_follows_edits() {
    let (_dir, s) = tmp_store();
    let x = blob(&s, b"line one\nline two\n");
    let y = blob(&s, b"why");
    // WorkingTree directories are implicit: build the subtree hash by
    // serializing the children at root level (exactly what the serializer
    // synthesizes for /d).
    let child_wt = WorkingTree::new();
    child_wt.upsert(b"/x", x);
    child_wt.upsert(b"/y", y);
    let mut child_written = Vec::new();
    let dir_hash =
        serialize_working_tree_v2(&child_wt, &s, &mut child_written, None).expect("serialize");
    let dir_entry = Entry {
        kind: EntryKind::Tree,
        hash: dir_hash,
        mode: 0o40755,
        uid: 0,
        gid: 0,
        attrs: None,
    };
    let base = commit_entries(
        &s,
        &[("/d", dir_entry), ("/d/x", x), ("/d/y", y)],
        vec![],
    );
    assert_eq!(
        flat_map(&s, &base).get(b"/d".as_slice()).copied().unwrap(),
        dir_entry
    );

    // Ours renames the directory wholesale (subtree unchanged → same tree
    // hash on /e).
    let ours = commit_entries(&s, &[("/e", dir_entry), ("/e/x", x), ("/e/y", y)], vec![base]);
    // Theirs edits one file inside the original directory; the /d dir
    // entry must be explicit and consistent with its (edited) children.
    let theirs_child_wt = WorkingTree::new();
    let theirs_x = blob(&s, b"line one\nline TWO\n");
    theirs_child_wt.upsert(b"/x", theirs_x);
    theirs_child_wt.upsert(b"/y", y);
    let mut theirs_written = Vec::new();
    let theirs_dir_hash = serialize_working_tree_v2(&theirs_child_wt, &s, &mut theirs_written, None)
        .expect("serialize theirs dir");
    let theirs_dir_entry = Entry {
        kind: EntryKind::Tree,
        hash: theirs_dir_hash,
        mode: 0o40755,
        uid: 0,
        gid: 0,
        attrs: None,
    };
    let theirs = commit_entries(
        &s,
        &[("/d", theirs_dir_entry), ("/d/x", theirs_x), ("/d/y", y)],
        vec![base],
    );

    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    let tree = expect_merged(&run);
    assert!(tree.lookup(b"/d").is_none());
    assert!(tree.lookup(b"/d/x").is_none());
    assert_eq!(tree.lookup(b"/e/y").unwrap().hash, y.hash);
    let merged = tree.lookup(b"/e/x").unwrap();
    assert_eq!(
        s.read_blob(&merged.hash).unwrap(),
        b"line one\nline TWO\n"
    );
    // Report traces relocations for node and descendants.
    let moved = run
        .report
        .paths
        .iter()
        .filter(|trace| trace.rename.is_some())
        .count();
    assert!(moved >= 3, "dir node and descendants traced, got {moved}");
}

#[test]
fn exact_swap_renames_merge_cleanly() {
    let (_dir, s) = tmp_store();
    let a = blob(&s, b"content-a");
    let b = blob(&s, b"content-b");
    let base = commit_entries(&s, &[("/a", a), ("/b", b)], vec![]);
    // ours: /a -> /b (b now holds a's content), /a deleted.
    let ours = commit_entries(&s, &[("/b", a)], vec![base]);
    // theirs: /b -> /a (a now holds b's content), /b deleted.
    let theirs = commit_entries(&s, &[("/a", b)], vec![base]);

    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    let tree = expect_merged(&run);
    assert_eq!(tree.lookup(b"/a").unwrap().hash, b.hash);
    assert_eq!(tree.lookup(b"/b").unwrap().hash, a.hash);
    assert!(run
        .report
        .events
        .iter()
        .any(|event| matches!(event, MergeReportEvent::SwapHonored { .. })));
}

// ---------------------------------------------------------------------------
// Fail-closed shapes
// ---------------------------------------------------------------------------

#[test]
fn copies_are_never_misdetected_and_ambiguity_fails_closed() {
    let (_dir, s) = tmp_store();
    let entry = blob(&s, b"twin");
    // Copy: source stays live, duplicate appears → no rename.
    let base = commit_entries(&s, &[("/src", entry)], vec![]);
    let ours = commit_entries(&s, &[("/src", entry), ("/dup", entry)], vec![base]);
    let theirs = commit_entries(&s, &[("/src", entry)], vec![base]);
    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    let tree = expect_merged(&run);
    assert!(run.report.renames.is_empty(), "copy must not be a rename");
    assert!(tree.lookup(b"/dup").is_some());

    // One delete + two same-identity adds → ambiguous, no edges, both adds
    // land as plain adds and the delete stands.
    let base = commit_entries(&s, &[("/src", entry)], vec![]);
    let ours = commit_entries(&s, &[("/d1", entry), ("/d2", entry)], vec![base]);
    let theirs = commit_entries(&s, &[("/src", entry)], vec![base]);
    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    assert!(run.report.renames.is_empty());
    assert!(run.report.events.iter().any(|event| matches!(
        event,
        MergeReportEvent::Detection(agentvfs::rename_detect::RenameEvent::IdentityAmbiguous { .. })
    )));
    let tree = expect_merged(&run);
    assert!(tree.lookup(b"/d1").is_some());
    assert!(tree.lookup(b"/d2").is_some());
    assert!(tree.lookup(b"/src").is_none());
}

#[test]
fn hardlink_groups_are_skipped_by_detection() {
    let (_dir, s) = tmp_store();
    let entry = with_shared_inode(&s, blob(&s, b"linked"), b"/h1");
    let base = commit_entries(&s, &[("/h1", entry)], vec![]);
    let ours = commit_entries(&s, &[("/h2", entry)], vec![base]);
    let theirs = commit_entries(&s, &[("/h1", entry)], vec![base]);

    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    let tree = expect_merged(&run);
    assert!(run.report.renames.is_empty());
    assert!(run.report.events.iter().any(|event| matches!(
        event,
        MergeReportEvent::Detection(agentvfs::rename_detect::RenameEvent::SharedHardlinkSkipped { path })
            if path.as_slice() == b"/h1"
    )));
    // Delete+add semantics preserved: both paths exist after the merge.
    assert!(tree.lookup(b"/h2").is_some());
    assert!(tree.lookup(b"/h1").is_none());
}

#[test]
fn colliding_targets_and_chains_fail_closed() {
    let (_dir, s) = tmp_store();
    let p = blob(&s, b"p");
    let q = blob(&s, b"q");
    let base = commit_entries(&s, &[("/p", p), ("/q", q)], vec![]);
    // Both sides rename DIFFERENT sources onto the same fresh target.
    let ours = commit_entries(&s, &[("/shared", p)], vec![base]);
    let theirs = commit_entries(&s, &[("/shared", q)], vec![base]);
    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    assert!(run.report.renames.is_empty(), "collisions fail closed");
    assert!(run.report.events.iter().any(|event| matches!(
        event,
        MergeReportEvent::RenameTargetCollision { .. }
    )));
    // Fail-closed legacy semantics: the shared target is an AddAdd between
    // the two moved contents; each source path stays deleted.
    let conflicts = expect_conflicts(&run);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path, b"/shared".to_vec());
    assert_eq!(conflicts[0].kind, MergeConflictKind::AddAdd);
}

// ---------------------------------------------------------------------------
// Decision report + extras persistence
// ---------------------------------------------------------------------------

#[test]
fn decision_report_is_deterministic() {
    let (_dir, s) = tmp_store();
    let entry = blob(&s, b"body\n");
    let base = commit_entries(&s, &[("/old", entry), ("/cfg.json", blob(&s, br#"{"a":1}"#))], vec![]);
    let ours = commit_entries(&s, &[("/new", entry), ("/cfg.json", blob(&s, br#"{"a":2}"#))], vec![base]);
    let theirs = commit_entries(&s, &[("/old", entry), ("/cfg.json", blob(&s, br#"{"a":1}"#))], vec![base]);

    let run_a = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    let run_b = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    assert_eq!(run_a.report, run_b.report);
    let bytes_a = serde_json::to_vec(&run_a.report).unwrap();
    let bytes_b = serde_json::to_vec(&run_b.report).unwrap();
    assert_eq!(bytes_a, bytes_b, "canonical serialization is byte-stable");
    // Paths sorted.
    let paths: Vec<&Vec<u8>> = run_a.report.paths.iter().map(|trace| &trace.path).collect();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths, sorted);
}

#[test]
fn report_stages_record_json_and_text_fallbacks() {
    let (_dir, s) = tmp_store();
    // A strict policy routes JSON conflicts through the policy walker so
    // the stage records pointer-precise details.
    let options = MergeOptions {
        rename: RenameOptions {
            enabled: true,
            ..RenameOptions::default()
        },
        json_policy: Some(agentvfs::merge_policy::JsonMergePolicy::strict()),
        ..MergeOptions::default()
    };
    let base = commit_entries(&s, &[("/c.json", blob(&s, br#"{"k":[1,2]}"#))], vec![]);
    // Arrays conflict under strict JSON; the report must say why.
    let ours = commit_entries(&s, &[("/c.json", blob(&s, br#"{"k":[1,3]}"#))], vec![base]);
    let theirs = commit_entries(&s, &[("/c.json", blob(&s, br#"{"k":[1,4]}"#))], vec![base]);
    let run = run_merge(&s, &base, &ours, &theirs, &options);
    let conflicts = expect_conflicts(&run);
    assert_eq!(conflicts.len(), 1);
    let trace = run
        .report
        .paths
        .iter()
        .find(|trace| trace.path == b"/c.json".to_vec())
        .expect("json path traced");
    let json_stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::Json))
        .expect("json stage present");
    match &json_stage.outcome {
        StageOutcome::Conflict { reason } => assert!(reason.contains("/k"), "{reason}"),
        other => panic!("expected conflict stage, got {other:?}"),
    }
    let text_stage = trace
        .stages
        .iter()
        .find(|stage| matches!(stage.stage, MergeStage::Text))
        .expect("text stage present");
    assert!(matches!(text_stage.outcome, StageOutcome::Rejected { .. }));
}

#[test]
fn plan_extras_roundtrip_and_old_plan_readable_without_extras() {
    let (_dir, s) = tmp_store();
    let entry = blob(&s, b"body");
    let base = commit_entries(&s, &[("/old", entry)], vec![]);
    let ours = commit_entries(&s, &[("/new", entry)], vec![base]);
    let theirs = commit_entries(&s, &[("/old", entry)], vec![base]);
    let run = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    let tree = expect_merged(&run);
    // Clean: ours renamed, theirs unchanged.
    assert!(tree.lookup(b"/old").is_none());

    // Build and persist a plan the OLD way (no extras anywhere).
    let mut plan = agentvfs::merge_state::MergePlan {
        id: ZERO_HASH,
        target_branch: "workspaces/t/main".to_string(),
        base,
        ours,
        theirs,
        kind: agentvfs::merge::MergeKind::Merge,
        tree: None,
        prepared_commit: None,
        status: agentvfs::merge_state::MergePlanStatus::Open,
        conflicts: Vec::new(),
    };
    plan.id = agentvfs::merge_state::merge_plan_id(&plan).unwrap();
    s.write_merge_plan(&plan).unwrap();
    let stored = s.read_merge_plan(&plan.id).unwrap();
    assert_eq!(stored.plan.id, plan.id);
    assert_eq!(stored.plan.target_branch, plan.target_branch);
    assert_eq!(stored.plan.base, plan.base);
    assert!(s.read_merge_plan_extras(&plan.id).unwrap().is_none());

    // Extras roundtrip.
    let extras = agentvfs::merge_state::MergePlanExtras::new(plan.id, run.report.clone());
    s.write_merge_plan_extras(&plan.id, &extras).unwrap();
    let read = s.read_merge_plan_extras(&plan.id).unwrap().unwrap();
    assert_eq!(read, extras);
    // The plan body still reads with extras present.
    assert_eq!(s.read_merge_plan(&plan.id).unwrap().plan.id, plan.id);
    // list_merge_plans must not mistake the sidecar for a plan.
    assert_eq!(s.list_merge_plans().unwrap().len(), 1);

    // Commit/abort lifecycle removes pointer AND sidecar.
    assert!(s.delete_merge_plan(&plan.id).unwrap());
    assert!(s.read_merge_plan_extras(&plan.id).unwrap().is_none());
    assert!(s.read_merge_plan(&plan.id).is_err());

    // A corrupt sidecar fails closed.
    s.write_merge_plan(&plan).unwrap();
    let extras = agentvfs::merge_state::MergePlanExtras::new(plan.id, run.report);
    s.write_merge_plan_extras(&plan.id, &extras).unwrap();
    let path = s
        .root()
        .join("merges")
        .join(format!("{}.extras", hash_to_hex(&plan.id)));
    std::fs::write(&path, b"garbage").unwrap();
    assert!(s.read_merge_plan_extras(&plan.id).is_err());
}

#[test]
fn options_digest_binds_the_report_to_its_configuration() {
    let (_dir, s) = tmp_store();
    let entry = blob(&s, b"x");
    let base = commit_entries(&s, &[("/old", entry)], vec![]);
    let ours = commit_entries(&s, &[("/new", entry)], vec![base]);
    let theirs = commit_entries(&s, &[("/old", entry)], vec![base]);
    let run_off = run_merge(&s, &base, &ours, &theirs, &MergeOptions::default());
    let run_on = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    assert_ne!(run_off.report.options_digest, run_on.report.options_digest);
    // Same options twice → same digest.
    let run_on2 = run_merge(&s, &base, &ours, &theirs, &rename_enabled());
    assert_eq!(run_on.report.options_digest, run_on2.report.options_digest);
}
