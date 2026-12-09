//! Regression: an mtime-only drift must not mint a new attrs object.
//!
//! The attrs block is content-addressed and carries the reserved
//! `agentvfs.mtime` record, so folding the host file's stat mtime into it on
//! every harvest turns any mtime wobble — a touch, a concurrent write, an NFS
//! timestamp difference — into a fresh object for content the store already
//! holds. Materializing one tree into N workspaces then costs N attrs blocks
//! per file.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use agentvfs::host_workspace::HostWorkspace;
use agentvfs::object_store::ObjectStore;
use agentvfs::repository::Repository;

fn attrs_objects(store: &ObjectStore) -> usize {
    store
        .list_index_entries()
        .expect("list index entries")
        .iter()
        .filter(|(hash, _, _)| {
            store
                .object_tag(hash)
                .map(|tag| tag.as_slice() == b"attrs")
                .unwrap_or(false)
        })
        .count()
}

#[test]
fn mtime_only_drift_does_not_mint_an_attrs_object() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = ObjectStore::new_pack(&tmp.path().join("store"));
    store.init_layout().expect("init layout");
    let repo = Arc::new(Repository::from_arc(Arc::new(store)));
    let root = tmp.path().join("ws");
    let mut ws = HostWorkspace::create(repo.clone(), "main", &root, None).expect("create workspace");

    let file = root.join("a.txt");
    std::fs::write(&file, b"hello").expect("write file");
    ws.harvest().expect("first harvest");
    let before = attrs_objects(repo.store());

    // Touch: same bytes, different mtime.
    let handle = std::fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .expect("open for touch");
    handle
        .set_modified(SystemTime::now() + Duration::from_secs(3600))
        .expect("set mtime");
    drop(handle);

    ws.harvest().expect("second harvest");
    let after = attrs_objects(repo.store());
    assert_eq!(
        before, after,
        "an mtime-only drift must not mint a new attrs object"
    );

    // A real content change still records the new mtime.
    std::fs::write(&file, b"hello again").expect("rewrite file");
    ws.harvest().expect("third harvest");
    assert!(
        attrs_objects(repo.store()) > after,
        "a content change must still mint a new attrs object"
    );
}
