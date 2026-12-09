//! Regression: a cold reopen that immediately merges the on-disk index
//! table must leave every pre-existing object queryable AND dedup-able.
//!
//! The handoff path copies a store directory, so every adopted cache is
//! invalidated by the new inodes and the open falls back to the cold full
//! scan. That scan path then consults pack_idx_merge_due itself, and for a
//! small index it merges at once: base = the fresh table, delta = empty. If
//! the merged table cannot answer lookups for objects that predate it, reads
//! and CAS dedup both miss and every later write re-appends bytes the store
//! already holds.

use agentvfs::hash::Hash;
use agentvfs::object_store::ObjectStore;

fn copy_dir(src: &std::path::Path, dst: &std::path::Path) {
    std::fs::create_dir_all(dst).expect("mkdir dst");
    for entry in std::fs::read_dir(src).expect("read src") {
        let entry = entry.expect("dir entry");
        let dst_path = dst.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_dir(&entry.path(), &dst_path);
        } else {
            std::fs::copy(entry.path(), dst_path).expect("copy file");
        }
    }
}

#[test]
fn cold_reopen_merge_keeps_objects_readable_and_dedupable() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("store");
    let store = ObjectStore::new_pack(&root);
    store.init_layout().expect("init layout");

    let bodies: Vec<Vec<u8>> = (0..64u32)
        .map(|i| format!("attrs-body-{i}").into_bytes())
        .collect();
    let hashes: Vec<Hash> = bodies
        .iter()
        .map(|body| store.write_blob(body).expect("write blob"))
        .collect();
    // A ref update appends a Head envelope and runs the merge cadence.
    store
        .compare_and_swap_ref("main", None, &hashes[0])
        .expect("create ref");
    drop(store);

    // Handoff-style copy: new inodes invalidate every adopted cache, so the
    // open takes the cold full scan and (small index) merges immediately.
    let copy = tmp.path().join("copy");
    copy_dir(&root, &copy);
    let store = ObjectStore::new_pack(&copy);
    store.init_layout().expect("open the copied store");

    for (hash, body) in hashes.iter().zip(&bodies) {
        assert_eq!(
            store.read_blob(hash).expect("read blob after reopen merge"),
            *body,
            "an object that predates the merged table must stay readable"
        );
    }

    // Dedup: re-writing an identical object must not append a record.
    let pack = copy.join("data.pack");
    let before = std::fs::metadata(&pack).expect("stat pack").len();
    let again = store.write_blob(&bodies[0]).expect("re-write blob");
    assert_eq!(again, hashes[0], "content addressing must be stable");
    let after = std::fs::metadata(&pack).expect("stat pack").len();
    assert_eq!(
        before, after,
        "re-writing an object the store already holds must dedup, not append"
    );
}
